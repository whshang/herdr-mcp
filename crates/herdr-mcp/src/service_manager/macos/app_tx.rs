//! Transactional update, cutover, and rollback for the stable macOS
//! `~/Applications/Herdr MCP.app` host bundle (`single_host_app_v1`).

pub(super) mod first_grant;
#[allow(dead_code)] // Isolated projection only; no lifecycle admission until proof exists.
pub(in crate::service_manager) mod lifecycle_intent;
use super::*;
use crate::local_signing_identity::app_bundle::{
    APP_BUNDLE_IDENTIFIER, APP_BUNDLE_NAME, APP_EXECUTABLE_NAME, VerifiedAppBundle,
    build_app_bundle, bundle_manifest_sha256, copy_app_bundle_dir, verify_app_bundle,
};
use crate::local_signing_identity::{IdentityContinuity, SignedIdentity, compare_requirements};
use crate::migration_journal::{AppBundleJournalState, AppBundleRenameStage};
use crate::state_store::{GenerationTransitionRecord, ServiceRollbackRecord, StateStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

const APP_BUNDLE_META_FILE: &str = "app-bundle-meta.json";
const APP_LAYOUT_MARKER_FILE: &str = "app-layout.json";
const PRE_APP_BARE_RESTORE_FILE: &str = "pre-app-bare-restore.json";
const APP_TRANSACTIONS_DIR: &str = "app-transactions";
const ACTIVE_APP_TX_FILE: &str = "active.json";
const APP_METADATA_SCHEMA_VERSION: u32 = 1;
const MAX_APP_JSON_BYTES: usize = 64 * 1024;
const MAX_LEDGER_FILE_BYTES: usize = 256 * 1024 * 1024;
const STATE_LEDGER_FILES: [&str; 4] = [
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "state.db-journal",
];
const RECOVERY_FAILED_NEXT_STEP: &str = "inspect 'herdr-mcp service status', verify ~/Applications/Herdr MCP.app, launchd plist, runtime/current, and state.db, or repair from an independent terminal before retrying";

fn now_ms_u64() -> u64 {
    crate::tcc_auth::unix_now_ms()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AppBundleMetadata {
    pub schema_version: u32,
    pub generation_id: String,
    pub bundle_id: String,
    pub manifest_sha256: String,
    pub executable_sha256: String,
    pub cdhash: String,
    pub certificate_fingerprint: String,
    pub designated_requirement: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AppLayoutMarker {
    pub schema_version: u32,
    pub layout: String,
    pub stable_app_path: String,
    pub generation_id: String,
    pub manifest_sha256: String,
    pub executable_sha256: String,
    pub cdhash: String,
    pub certificate_fingerprint: String,
    pub designated_requirement: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AppTransactionKind {
    Update,
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AppTransactionState {
    Staged,
    InProgress,
    Committed,
    RollingBack,
    RolledBack,
    RecoveryFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LedgerFileSnapshotMeta {
    pub file_name: String,
    pub present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AppTransactionRecoveryContext {
    pub snapshot_dir: String,
    pub previous_current_target: String,
    pub previous_was_loaded: bool,
    pub new_was_loaded: bool,
    pub plist_snapshot_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_plist_snapshot_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_snapshot_sha256: Option<String>,
    pub ledger_files: Vec<LedgerFileSnapshotMeta>,
    pub new_executable_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_backup_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_watchdog_snapshot_sha256: Option<String>,
    #[serde(default)]
    pub health_watchdog_was_loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_watchdog_backup_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_restore_health_watchdog_sha256: Option<String>,
    #[serde(default)]
    pub rollback_restore_health_watchdog_loaded: bool,
    #[serde(default)]
    pub ledger_restore_proven: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bare_binary_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bare_previous_generation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PreAppBareRestoreRecord {
    pub schema_version: u32,
    pub recorded_at_ms: u64,
    pub source_transaction_id: String,
    pub source_rollback_id: String,
    pub bare_generation_id: String,
    pub bare_binary_sha256: String,
    pub bare_plist_backup: String,
    pub bare_plist_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bare_health_watchdog_backup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bare_health_watchdog_sha256: Option<String>,
    #[serde(default)]
    pub bare_health_watchdog_was_loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bare_previous_generation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AppTransactionJournal {
    pub schema_version: u32,
    pub transaction_id: String,
    pub kind: AppTransactionKind,
    pub state: AppTransactionState,
    pub cutover_committed: bool,
    pub from_layout: String,
    pub to_layout: String,
    pub app_bundle: AppBundleJournalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<AppTransactionRecoveryContext>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppTxRecoveryOutcome {
    Clean,
    RestoredOld {
        transaction_id: String,
        restored_generation: Option<String>,
    },
    CompletedForward {
        transaction_id: String,
        active_generation: String,
    },
}

/// Action returned by startup app-transaction crash recovery in `host run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostStartRecoveryAction {
    Proceed,
    HandedOffToService,
    PrecommitHealthOnly {
        transaction_id: String,
        generation_id: String,
        config_dir: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrecommitHostDisposition {
    ProceedOldHost,
    PrecommitHealthOnly {
        transaction_id: String,
        generation_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrecommitPollOutcome {
    Wait,
    Committed,
    Aborted(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveAppTransactionPointer {
    schema_version: u32,
    transaction_id: String,
    journal_file: String,
    #[serde(default)]
    cutover_committed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    committed_owner_pid: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppTxFailurePoint {
    Staging,
    Sign,
    SnapshotFirstFileParentSync,
    SnapshotAfterFirstFile,
    InitialJournal,
    InitialBeforePointer,
    RenameOldToBackup,
    RenameNewToStable,
    Plist,
    Start,
    Health,
    Commit,
    AfterDbCommitBeforeJournal,
    TerminalJournal,
    TerminalWritten,
    TerminalBeforePointer,
}

/// Verified `.app` bundle staged at `~/Applications/.Herdr MCP.app.<tx>.new`,
/// ready for transactional cutover.
#[derive(Debug, Clone)]
pub(crate) struct StagedHostAppUpdate {
    payload_sha256: String,
    version: String,
    pub(super) tx_id: String,
    pub(super) staging_bundle_path: PathBuf,
    pub(super) generation_id: String,
    pub(super) verified: VerifiedAppBundle,
    pub(super) is_self_payload: bool,
}

impl StagedHostAppUpdate {
    pub(crate) fn executable_path(&self) -> &Path {
        &self.verified.executable_path
    }

    /// Clean up an unused sibling staging bundle (for example when TCC pause
    /// or candidate probing halts activation before cutover).
    pub(crate) fn cleanup(self) {
        let _ = fs::remove_dir_all(&self.staging_bundle_path);
    }
}

pub(super) trait AppTransactionOps {
    fn first_app_fda(&self, executable: &Path) -> bool {
        crate::tcc_broker::run_disclaimed_fda_probe(executable)
            .is_ok_and(|result| result.is_some_and(|status| status.success()))
    }
    fn expected_identity(&self, config_dir: &Path) -> Result<SignedIdentity, String>;
    fn sign_and_verify_bundle(
        &self,
        config_dir: &Path,
        bundle_dir: &Path,
        expected: &SignedIdentity,
    ) -> Result<VerifiedAppBundle, String>;
    fn verify_bundle(
        &self,
        bundle_dir: &Path,
        expected: &SignedIdentity,
        expected_manifest_sha256: Option<&str>,
        expected_executable_sha256: Option<&str>,
    ) -> Result<VerifiedAppBundle, String>;
    fn label_loaded_state(&self, label: &str) -> Option<bool>;
    fn service_pid(&self, label: &str) -> Option<u64>;
    fn stop_and_prove_exit(&self, label: &str, expected_pid: Option<u64>) -> Result<(), String>;
    fn bootstrap(&self, plist: &Path, label: &str) -> Result<(), String>;
    fn verify_running_host(
        &self,
        descriptor: &ServiceDescriptor,
        port: u16,
        label: &str,
        expected_generation: &str,
    ) -> Result<u64, String>;
    fn verify_precommit_candidate_host(
        &self,
        descriptor: &ServiceDescriptor,
        port: u16,
        label: &str,
        expected_generation: &str,
        _tx_id: &str,
    ) -> Result<u64, String> {
        self.verify_running_host(descriptor, port, label, expected_generation)
    }
    fn verify_single_owner_sidecars_absent(&self, paths: &ServicePaths) -> Result<(), String>;
    fn verify_non_health_watchdog_sidecars_absent(
        &self,
        paths: &ServicePaths,
    ) -> Result<(), String>;
    fn rename_path(&self, from: &Path, to: &Path) -> Result<(), String> {
        fs::rename(from, to).map_err(|error| {
            format!(
                "cannot rename {} to {}: {error}",
                from.display(),
                to.display()
            )
        })
    }
    fn sync_cleanup_parent(
        &self,
        _journal: &AppTransactionJournal,
        parent: &Path,
    ) -> Result<(), String> {
        sync_dir(parent)
    }
    fn checkpoint(&self, _point: AppTxFailurePoint) -> Result<(), String> {
        Ok(())
    }
}

pub(super) struct RealAppTransactionOps;

impl AppTransactionOps for RealAppTransactionOps {
    fn expected_identity(&self, config_dir: &Path) -> Result<SignedIdentity, String> {
        let Some((_, identity)) =
            crate::local_signing_identity::macos::load_local_signing_config(config_dir)?
        else {
            return Err(
                "local signing identity is missing; refusing to stage or activate Herdr MCP.app"
                    .to_owned(),
            );
        };
        Ok(identity)
    }

    fn sign_and_verify_bundle(
        &self,
        config_dir: &Path,
        bundle_dir: &Path,
        expected: &SignedIdentity,
    ) -> Result<VerifiedAppBundle, String> {
        let Some((keychain, configured)) =
            crate::local_signing_identity::macos::load_local_signing_config(config_dir)?
        else {
            return Err(
                "local signing identity is missing; refusing to sign Herdr MCP.app".to_owned(),
            );
        };
        if compare_requirements(
            Some(&configured.designated_requirement),
            Some(&expected.designated_requirement),
        ) != IdentityContinuity::Same
        {
            return Err(
                "configured local signing identity changed unexpectedly; refusing signer switch"
                    .to_owned(),
            );
        }
        let verified = crate::local_signing_identity::macos::LocalSigner {
            keychain: &keychain,
            identity: &configured,
        }
        .sign_app_bundle(bundle_dir)?;
        if compare_requirements(
            Some(&verified.identity.designated_requirement),
            Some(&expected.designated_requirement),
        ) != IdentityContinuity::Same
        {
            return Err(
                "signed Herdr MCP.app identity does not match expected pinned identity".to_owned(),
            );
        }
        Ok(verified)
    }

    fn verify_bundle(
        &self,
        bundle_dir: &Path,
        expected: &SignedIdentity,
        expected_manifest_sha256: Option<&str>,
        expected_executable_sha256: Option<&str>,
    ) -> Result<VerifiedAppBundle, String> {
        verify_app_bundle(
            bundle_dir,
            expected,
            expected_manifest_sha256,
            expected_executable_sha256,
        )
    }

    fn label_loaded_state(&self, label: &str) -> Option<bool> {
        crate::link::ownership::launchd_label_loaded_state(label)
    }

    fn service_pid(&self, label: &str) -> Option<u64> {
        launchd_service_pid(label)
    }

    fn stop_and_prove_exit(&self, label: &str, expected_pid: Option<u64>) -> Result<(), String> {
        let booted = request_bootout(label)?;
        if let Some(pid) = expected_pid {
            wait_host_stopped(label, pid)?;
        } else if booted {
            wait_launchd_absent(label, LAUNCHD_BOOTOUT_BUDGET)?;
        }
        if crate::link::ownership::launchd_label_loaded_state(label) != Some(false) {
            return Err(format!("could not prove launchd job {label} exited"));
        }
        Ok(())
    }

    fn bootstrap(&self, plist: &Path, label: &str) -> Result<(), String> {
        bootstrap_with_retry(plist, label)
    }

    fn verify_running_host(
        &self,
        descriptor: &ServiceDescriptor,
        port: u16,
        label: &str,
        expected_generation: &str,
    ) -> Result<u64, String> {
        wait_for_service_health(descriptor, port, label)?;
        let pid = launchd_service_pid(label)
            .ok_or_else(|| format!("single-host PID missing after health check for {label}"))?;
        let healthy = fetch_health_payload(port)
            .is_some_and(|health| host_health_matches(&health, expected_generation, pid));
        if !healthy {
            return Err(format!(
                "single-host /health did not confirm generation {expected_generation} and pid {pid}"
            ));
        }
        Ok(pid)
    }

    fn verify_precommit_candidate_host(
        &self,
        _descriptor: &ServiceDescriptor,
        port: u16,
        label: &str,
        expected_generation: &str,
        tx_id: &str,
    ) -> Result<u64, String> {
        wait_for_precommit_candidate_health(port, label, expected_generation, tx_id)
    }

    fn verify_single_owner_sidecars_absent(&self, paths: &ServicePaths) -> Result<(), String> {
        verify_single_owner_sidecars_absent_in(paths)
    }

    fn verify_non_health_watchdog_sidecars_absent(
        &self,
        paths: &ServicePaths,
    ) -> Result<(), String> {
        verify_non_health_watchdog_sidecars_absent_in(paths)
    }
}

pub(super) fn new_app_tx_id() -> Result<String, String> {
    let random = secure_token_hex()?;
    Ok(format!(
        "aptx-{}-{}-{}",
        now_ms_i64(),
        std::process::id(),
        &random[..12]
    ))
}

fn valid_app_tx_id(value: &str) -> bool {
    (12..=96).contains(&value.len())
        && value.starts_with("aptx-")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn sibling_staging_path(paths: &ServicePaths, tx_id: &str) -> PathBuf {
    paths
        .applications_dir
        .join(format!(".{APP_BUNDLE_NAME}.{tx_id}.new"))
}

pub(super) fn sibling_backup_path(paths: &ServicePaths, tx_id: &str) -> PathBuf {
    paths
        .applications_dir
        .join(format!(".{APP_BUNDLE_NAME}.{tx_id}.old"))
}

pub(super) fn app_layout_marker_path(paths: &ServicePaths) -> PathBuf {
    paths.runtime_root.join(APP_LAYOUT_MARKER_FILE)
}

pub(super) fn generation_meta_path(paths: &ServicePaths, generation_id: &str) -> PathBuf {
    paths
        .generation_dir(generation_id)
        .join(APP_BUNDLE_META_FILE)
}

fn app_transactions_dir(paths: &ServicePaths) -> PathBuf {
    paths.runtime_root.join(APP_TRANSACTIONS_DIR)
}

fn app_tx_journal_filename(tx_id: &str) -> String {
    format!("{tx_id}.json")
}

fn ensure_applications_dir(paths: &ServicePaths) -> Result<(), String> {
    if is_bare_system_temp_root(&paths.home) {
        return Err("HOME must not be a bare system temp root for Herdr MCP.app".to_owned());
    }
    match fs::symlink_metadata(&paths.applications_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "applications directory {} must be a real non-symlink directory",
                    paths.applications_dir.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&paths.applications_dir).map_err(|create_err| {
                format!(
                    "cannot create applications directory {}: {create_err}",
                    paths.applications_dir.display()
                )
            })?;
            fs::set_permissions(&paths.applications_dir, fs::Permissions::from_mode(0o755))
                .map_err(|perm_err| {
                    format!(
                        "cannot set permissions on applications directory {}: {perm_err}",
                        paths.applications_dir.display()
                    )
                })?;
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect applications directory {}: {error}",
                paths.applications_dir.display()
            ));
        }
    }
    Ok(())
}

pub(super) fn metadata_from_verified(
    generation_id: &str,
    verified: &VerifiedAppBundle,
) -> AppBundleMetadata {
    AppBundleMetadata {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        generation_id: generation_id.to_owned(),
        bundle_id: verified.bundle_id.clone(),
        manifest_sha256: verified.manifest_sha256.clone(),
        executable_sha256: verified.executable_sha256.clone(),
        cdhash: verified.cdhash.clone(),
        certificate_fingerprint: verified.identity.certificate_fingerprint.clone(),
        designated_requirement: verified.identity.designated_requirement.clone(),
    }
}

pub(super) fn layout_marker_from_verified(
    paths: &ServicePaths,
    generation_id: &str,
    verified: &VerifiedAppBundle,
) -> AppLayoutMarker {
    AppLayoutMarker {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        stable_app_path: paths.stable_app_bundle.to_string_lossy().into_owned(),
        generation_id: generation_id.to_owned(),
        manifest_sha256: verified.manifest_sha256.clone(),
        executable_sha256: verified.executable_sha256.clone(),
        cdhash: verified.cdhash.clone(),
        certificate_fingerprint: verified.identity.certificate_fingerprint.clone(),
        designated_requirement: verified.identity.designated_requirement.clone(),
    }
}

fn write_app_layout_marker(paths: &ServicePaths, marker: &AppLayoutMarker) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(marker)
        .map_err(|error| format!("cannot encode app-layout.json: {error}"))?;
    bytes.push(b'\n');
    atomic_write_fsynced(&app_layout_marker_path(paths), &bytes, 0o600)
}

pub(super) fn restore_app_layout_marker_bytes(
    paths: &ServicePaths,
    bytes: Option<&[u8]>,
) -> Result<(), String> {
    let path = app_layout_marker_path(paths);
    match bytes {
        Some(bytes) => atomic_write_fsynced(&path, bytes, 0o600),
        None => remove_regular_file(&path),
    }
}

fn read_app_layout_marker(paths: &ServicePaths) -> Result<Option<AppLayoutMarker>, String> {
    let Some(bytes) = read_optional_bounded(&app_layout_marker_path(paths), MAX_APP_JSON_BYTES)?
    else {
        return Ok(None);
    };
    let marker: AppLayoutMarker = serde_json::from_slice(&bytes)
        .map_err(|error| format!("cannot parse app-layout.json: {error}"))?;
    if marker.schema_version != APP_METADATA_SCHEMA_VERSION
        || marker.layout != ServiceLayout::SingleHostAppV1.as_str()
    {
        return Err("app-layout.json schema or layout is invalid".to_owned());
    }
    Ok(Some(marker))
}

pub(super) fn read_app_bundle_metadata(
    paths: &ServicePaths,
    generation_id: &str,
) -> Result<AppBundleMetadata, String> {
    let path = generation_meta_path(paths, generation_id);
    let bytes = read_optional_bounded(&path, MAX_APP_JSON_BYTES)?
        .ok_or_else(|| format!("missing app bundle metadata for {generation_id}"))?;
    let meta: AppBundleMetadata = serde_json::from_slice(&bytes).map_err(|error| {
        format!("cannot parse app bundle metadata for {generation_id}: {error}")
    })?;
    if meta.schema_version != APP_METADATA_SCHEMA_VERSION
        || meta.generation_id != generation_id
        || meta.bundle_id != APP_BUNDLE_IDENTIFIER
    {
        return Err(format!(
            "app bundle metadata for {generation_id} failed schema or identity check"
        ));
    }
    Ok(meta)
}

struct ActiveAppTransactionSnapshot {
    pointer: Option<ActiveAppTransactionPointer>,
    journal: AppTransactionJournal,
}

fn read_active_app_transaction(
    paths: &ServicePaths,
) -> Result<Option<AppTransactionJournal>, String> {
    read_active_app_transaction_in(&app_transactions_dir(paths))
}

fn read_active_app_transaction_snapshot(
    paths: &ServicePaths,
) -> Result<Option<ActiveAppTransactionSnapshot>, String> {
    read_active_app_transaction_snapshot_in(&app_transactions_dir(paths))
}

fn is_consistent_terminal(j: &AppTransactionJournal) -> bool {
    matches!(
        (j.state, j.cutover_committed),
        (AppTransactionState::Committed, true) | (AppTransactionState::RolledBack, false)
    )
}

fn journal_cutover_is_active_or_committed(journal: &AppTransactionJournal) -> bool {
    journal.cutover_committed
        && journal.app_bundle.rename_stage == AppBundleRenameStage::Committed
        && matches!(
            journal.state,
            AppTransactionState::Committed | AppTransactionState::InProgress
        )
}

fn read_active_app_transaction_in(tx_dir: &Path) -> Result<Option<AppTransactionJournal>, String> {
    Ok(read_active_app_transaction_snapshot_in(tx_dir)?.map(|snapshot| snapshot.journal))
}

fn read_active_app_transaction_snapshot_in(
    tx_dir: &Path,
) -> Result<Option<ActiveAppTransactionSnapshot>, String> {
    match fs::symlink_metadata(tx_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect app transactions directory {}: {error}",
                tx_dir.display()
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err("app-transactions directory must not be a symlink".to_owned());
        }
        Ok(_) => {}
    }
    let pointed = if let Some(ptr_bytes) =
        read_optional_bounded(&tx_dir.join(ACTIVE_APP_TX_FILE), MAX_APP_JSON_BYTES)?
    {
        let ptr: ActiveAppTransactionPointer = serde_json::from_slice(&ptr_bytes)
            .map_err(|error| format!("invalid app transaction pointer: {error}"))?;
        if ptr.schema_version != APP_METADATA_SCHEMA_VERSION
            || !valid_app_tx_id(&ptr.transaction_id)
            || ptr.journal_file != app_tx_journal_filename(&ptr.transaction_id)
            || (ptr.committed_owner_pid.is_some() && !ptr.cutover_committed)
        {
            return Err(
                "app transaction active pointer failed schema or filename check".to_owned(),
            );
        }
        let journal_bytes =
            read_optional_bounded(&tx_dir.join(&ptr.journal_file), MAX_APP_JSON_BYTES)?
                .ok_or_else(|| {
                    format!(
                        "referenced app transaction journal {} is missing",
                        ptr.transaction_id
                    )
                })?;
        let journal: AppTransactionJournal = serde_json::from_slice(&journal_bytes)
            .map_err(|error| format!("invalid app transaction journal: {error}"))?;
        if journal.schema_version != APP_METADATA_SCHEMA_VERSION
            || journal.transaction_id != ptr.transaction_id
        {
            return Err("app transaction journal id or schema mismatch".to_owned());
        }
        Some((ptr, journal))
    } else {
        None
    };

    let mut entries = fs::read_dir(tx_dir)
        .map_err(|error| {
            format!(
                "cannot read app transactions directory {}: {error}",
                tx_dir.display()
            )
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            format!(
                "cannot list app transactions directory {}: {error}",
                tx_dir.display()
            )
        })?;
    entries.sort_by_key(|entry| entry.file_name());

    let mut unpointed_non_terminal = Vec::new();
    for entry in entries {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name == ACTIVE_APP_TX_FILE
            || name.starts_with('.')
            || name.ends_with(".snapshot")
            || pointed
                .as_ref()
                .is_some_and(|(ptr, _)| ptr.journal_file == name)
        {
            continue;
        }
        let Some(tx_id) = name.strip_suffix(".json") else {
            continue;
        };
        if !tx_id.starts_with("aptx-") {
            continue;
        }
        if !valid_app_tx_id(tx_id) {
            return Err(format!("invalid app transaction journal filename: {name}"));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "cannot inspect app transaction journal {}: {error}",
                path.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "app transaction journal {} must be a regular non-symlink file",
                path.display()
            ));
        }
        let bytes = read_optional_bounded(&path, MAX_APP_JSON_BYTES)?.ok_or_else(|| {
            format!(
                "app transaction journal {} disappeared during read",
                path.display()
            )
        })?;
        let journal: AppTransactionJournal = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "invalid app transaction journal {}: {error}",
                path.display()
            )
        })?;
        if journal.schema_version != APP_METADATA_SCHEMA_VERSION || journal.transaction_id != tx_id
        {
            return Err(format!(
                "app transaction journal {} id or schema mismatch",
                path.display()
            ));
        }
        if !is_consistent_terminal(&journal) {
            unpointed_non_terminal.push(journal);
        }
    }

    if unpointed_non_terminal.is_empty() {
        return Ok(pointed.map(|(ptr, journal)| ActiveAppTransactionSnapshot {
            pointer: Some(ptr),
            journal,
        }));
    }
    if unpointed_non_terminal.len() > 1
        || pointed
            .as_ref()
            .is_some_and(|(_, journal)| !is_consistent_terminal(journal))
    {
        return Err("multiple non-terminal app transaction journals exist on disk".to_owned());
    }
    Ok(unpointed_non_terminal
        .into_iter()
        .next()
        .map(|journal| ActiveAppTransactionSnapshot {
            pointer: None,
            journal,
        }))
}

fn uncommitted_replay(j: &AppTransactionJournal) -> bool {
    !j.cutover_committed
        && matches!(
            j.state,
            AppTransactionState::Staged
                | AppTransactionState::InProgress
                | AppTransactionState::RollingBack
        )
}

fn orphan_blocked(j: &AppTransactionJournal) -> String {
    format_recovery_blocked_error(
        "offline_maintenance_required",
        Some(&j.transaction_id),
        Some(j.app_bundle.rename_stage),
        "incomplete app transaction; continuous exclusion of ledger writers cannot be established",
        "leave the healthy service, journal, and snapshot intact; obtain offline maintenance before recovery",
    )
}

// This observation can only rule out online replay; it is NEVER a maintenance
// proof. It neither creates/chmods a lease file nor writes the transaction.
fn an_existing_mutator_holds_lock(config: &Path) -> bool {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let path = config.join(super::super::MUTATION_LOCK_FILE);
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc != 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
}

fn is_cross_layout_bare_restore(journal: &AppTransactionJournal) -> bool {
    journal.kind == AppTransactionKind::Rollback
        && journal.from_layout == ServiceLayout::SingleHostAppV1.as_str()
        && journal.to_layout == ServiceLayout::SingleHostV1.as_str()
}

pub(super) fn pre_app_bare_restore_path(paths: &ServicePaths) -> PathBuf {
    paths.runtime_root.join(PRE_APP_BARE_RESTORE_FILE)
}

fn read_pre_app_bare_restore_record(
    paths: &ServicePaths,
) -> Result<Option<PreAppBareRestoreRecord>, String> {
    let path = pre_app_bare_restore_path(paths);
    let Some(bytes) = read_optional_bounded(&path, MAX_APP_JSON_BYTES)? else {
        return Ok(None);
    };
    let record: PreAppBareRestoreRecord = serde_json::from_slice(&bytes)
        .map_err(|error| format!("cannot parse {PRE_APP_BARE_RESTORE_FILE}: {error}"))?;
    if record.schema_version != APP_METADATA_SCHEMA_VERSION
        || !valid_app_tx_id(&record.source_transaction_id)
        || record.source_rollback_id.trim().is_empty()
        || !crate::single_host::is_valid_managed_generation(&record.bare_generation_id)
        || record.bare_binary_sha256.trim().is_empty()
        || record.bare_plist_backup.trim().is_empty()
        || record.bare_plist_sha256.trim().is_empty()
        || record
            .bare_previous_generation_id
            .as_deref()
            .is_some_and(|gen_id| !crate::single_host::is_valid_managed_generation(gen_id))
    {
        return Err(format!(
            "{PRE_APP_BARE_RESTORE_FILE} failed schema or generation identity validation"
        ));
    }
    Ok(Some(record))
}

pub(super) fn inspect_pre_app_bare_restore_status(paths: &ServicePaths) -> (bool, Option<String>) {
    match read_pre_app_bare_restore_record(paths) {
        Ok(Some(record)) => (true, Some(record.bare_generation_id)),
        Ok(None) | Err(_) => (false, None),
    }
}

fn materialize_pre_app_bare_restore_anchor(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
) -> Result<(), String> {
    if journal.kind != AppTransactionKind::Update
        || journal.from_layout != ServiceLayout::SingleHostV1.as_str()
    {
        return Ok(());
    }
    let Some(recovery) = journal.recovery.as_ref() else {
        return Err("bare-to-app commit missing recovery context for bare anchor".to_owned());
    };
    let bare_generation_id = journal
        .app_bundle
        .old_generation_id
        .as_deref()
        .filter(|id| crate::single_host::is_valid_managed_generation(id))
        .ok_or_else(|| "bare-to-app commit missing old bare generation id".to_owned())?;
    let source_rollback_id = recovery
        .rollback_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| "bare-to-app commit missing rollback_id for bare anchor".to_owned())?;
    let bare_binary_sha256 = recovery
        .bare_binary_sha256
        .as_deref()
        .filter(|sha| !sha.trim().is_empty())
        .ok_or_else(|| {
            "bare-to-app commit missing bare_binary_sha256 for bare anchor".to_owned()
        })?;
    let bare_plist_backup = recovery
        .server_backup_file
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(|name| paths.backups_dir.join(name).to_string_lossy().into_owned())
        .ok_or_else(|| {
            "bare-to-app commit missing server_backup_file for bare anchor".to_owned()
        })?;
    let bare_health_watchdog_backup = recovery
        .health_watchdog_backup_file
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(|name| paths.backups_dir.join(name).to_string_lossy().into_owned());
    let record = PreAppBareRestoreRecord {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        recorded_at_ms: now_ms_u64(),
        source_transaction_id: journal.transaction_id.clone(),
        source_rollback_id: source_rollback_id.to_owned(),
        bare_generation_id: bare_generation_id.to_owned(),
        bare_binary_sha256: bare_binary_sha256.to_owned(),
        bare_plist_backup,
        bare_plist_sha256: recovery.plist_snapshot_sha256.clone(),
        bare_health_watchdog_backup,
        bare_health_watchdog_sha256: recovery.health_watchdog_snapshot_sha256.clone(),
        bare_health_watchdog_was_loaded: recovery.health_watchdog_was_loaded,
        bare_previous_generation_id: recovery.bare_previous_generation_id.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&record)
        .map_err(|error| format!("cannot encode {PRE_APP_BARE_RESTORE_FILE}: {error}"))?;
    bytes.push(b'\n');
    atomic_write_fsynced(&pre_app_bare_restore_path(paths), &bytes, 0o600)
}

fn check_tx_commit_ownership_in(
    conn: &rusqlite::Connection,
    journal: &AppTransactionJournal,
) -> Result<Result<(), String>, String> {
    let expected_kind = match journal.kind {
        AppTransactionKind::Update => "update",
        AppTransactionKind::Rollback if is_cross_layout_bare_restore(journal) => "restore_bare",
        AppTransactionKind::Rollback => "rollback",
    };
    let Some(expected_rb) = journal
        .recovery
        .as_ref()
        .and_then(|r| r.rollback_id.as_deref())
    else {
        return Ok(Err(format!(
            "app transaction {} is missing rollback_id commit evidence",
            journal.transaction_id
        )));
    };
    let active_gen = crate::state_store::read_active_runtime_generation_in(conn)?
        .map(|record| record.generation_id);
    if active_gen.as_deref() != Some(journal.app_bundle.new_generation_id.as_str()) {
        return Ok(Err(format!(
            "state ledger active generation {:?} does not match target {}",
            active_gen, journal.app_bundle.new_generation_id
        )));
    }
    let Some(ownership) = crate::state_store::read_app_tx_commit_ownership_in(conn)? else {
        return Ok(Err(format!(
            "state ledger is missing commit ownership for transaction {}",
            journal.transaction_id
        )));
    };
    if ownership.transaction_id != journal.transaction_id
        || ownership.kind != expected_kind
        || ownership.generation_id != journal.app_bundle.new_generation_id
        || ownership.rollback_id.as_deref() != Some(expected_rb)
    {
        return Ok(Err(format!(
            "state ledger commit ownership {:?} does not match transaction {}",
            ownership.transaction_id, journal.transaction_id
        )));
    }
    match journal.kind {
        AppTransactionKind::Update => {
            let ready_rb = crate::state_store::read_latest_ready_service_rollback_in(conn)?;
            if !ready_rb.is_some_and(|rb| {
                rb.rollback_id == expected_rb
                    && rb.activated_generation_id == journal.app_bundle.new_generation_id
            }) {
                return Ok(Err(format!(
                    "ready service rollback {expected_rb} does not match committed generation {}",
                    journal.app_bundle.new_generation_id
                )));
            }
        }
        AppTransactionKind::Rollback => {
            let rb_state = crate::state_store::read_service_rollback_state_in(conn, expected_rb)?;
            if rb_state.as_deref() != Some("consumed") {
                return Ok(Err(format!(
                    "service rollback {expected_rb} state {:?} is not consumed",
                    rb_state
                )));
            }
        }
    }
    Ok(Ok(()))
}

fn require_tx_commit_ownership_in(
    conn: &rusqlite::Connection,
    journal: &AppTransactionJournal,
) -> Result<(), String> {
    check_tx_commit_ownership_in(conn, journal)?
}

fn db_proves_bootstrapped_commit(
    config_dir: &Path,
    journal: &AppTransactionJournal,
) -> Result<bool, String> {
    let at_commit_stage = journal.app_bundle.rename_stage == AppBundleRenameStage::Bootstrapped
        || (journal.kind == AppTransactionKind::Rollback
            && journal.recovery.as_ref().is_some_and(|r| !r.new_was_loaded)
            && journal.app_bundle.rename_stage == AppBundleRenameStage::PlistAndCurrentUpdated);
    if journal.cutover_committed
        || journal.state != AppTransactionState::InProgress
        || !at_commit_stage
    {
        return Ok(false);
    }
    if journal.app_bundle.old_generation_id.as_deref()
        == Some(journal.app_bundle.new_generation_id.as_str())
    {
        return Ok(false);
    }
    let verdict = crate::state_store::read_existing_service_preflight(config_dir, |tx| {
        check_tx_commit_ownership_in(tx, journal)
    })?;
    Ok(verdict.is_ok())
}

fn commit_proof_read_error(j: &AppTransactionJournal, error: &str) -> String {
    format_recovery_blocked_error(
        "recovery_failed",
        Some(&j.transaction_id),
        Some(j.app_bundle.rename_stage),
        &format!("cannot verify live ledger commit ownership: {error}"),
        RECOVERY_FAILED_NEXT_STEP,
    )
}

fn is_expected_old_host(
    journal: &AppTransactionJournal,
    self_pid: u64,
    self_env_generation: Option<&str>,
    expected_service_pid: Option<u64>,
) -> bool {
    let old_gen_matches = journal
        .app_bundle
        .old_generation_id
        .as_deref()
        .is_some_and(|old_gen| self_env_generation == Some(old_gen));
    old_gen_matches && expected_service_pid == Some(self_pid)
}

fn check_precommit_host_disposition(
    journal: &AppTransactionJournal,
    config: &Path,
    self_pid: u64,
    self_env_generation: Option<&str>,
    expected_service_pid: Option<u64>,
) -> Result<PrecommitHostDisposition, String> {
    if !an_existing_mutator_holds_lock(config) {
        return Err(orphan_blocked(journal));
    }
    // A busy lease is not a maintenance proof.
    // - Under `RollingBack`, only the restored old host matching BOTH the old
    //   generation and launchd service PID may proceed; a new-generation host
    //   must be refused before opening StateStore.
    // - Under `InProgress + Bootstrapped`, only the transaction's own candidate
    //   matching the target generation and launchd service PID may start in
    //   no-business precommit health-only mode until durable commit.
    if journal.state == AppTransactionState::RollingBack {
        if is_expected_old_host(journal, self_pid, self_env_generation, expected_service_pid) {
            return Ok(PrecommitHostDisposition::ProceedOldHost);
        }
        return Err(format_recovery_blocked_error(
            "precommit_candidate_not_admitted",
            Some(&journal.transaction_id),
            Some(journal.app_bundle.rename_stage),
            "host does not match expected old generation or service PID during rollback",
            "leave the active rollback intact; do not admit an unauthorized host",
        ));
    }
    if journal.state == AppTransactionState::InProgress
        && journal.app_bundle.rename_stage == AppBundleRenameStage::Bootstrapped
    {
        let target_gen_matches =
            self_env_generation == Some(journal.app_bundle.new_generation_id.as_str());
        let pid_matches = expected_service_pid == Some(self_pid)
            && journal
                .app_bundle
                .new_owner_pid
                .is_none_or(|p| p == self_pid);
        if target_gen_matches && pid_matches {
            return Ok(PrecommitHostDisposition::PrecommitHealthOnly {
                transaction_id: journal.transaction_id.clone(),
                generation_id: journal.app_bundle.new_generation_id.clone(),
            });
        }
        return Err(format_recovery_blocked_error(
            "precommit_candidate_not_admitted",
            Some(&journal.transaction_id),
            Some(journal.app_bundle.rename_stage),
            "bootstrapped business host cannot start while an uncommitted app transaction holds the lock",
            "wait for durable cutover commit before admitting business host startup",
        ));
    }
    Err(format_recovery_blocked_error(
        "transaction_in_progress",
        Some(&journal.transaction_id),
        Some(journal.app_bundle.rename_stage),
        "another service mutation holds the lease",
        "wait for the active service mutation; do not replay the journal",
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostTxAdmission {
    NoActiveTransaction,
    AdmitCommitted,
    AdmitTerminalCommitted,
    AdmitOldHost,
    PrecommitHealthOnly {
        transaction_id: String,
        generation_id: String,
    },
    NeedsPostCommitRecovery,
    Refuse(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostAdmissionContext {
    Preflight,
    AfterLeaseFailure,
    UnderOwnLease,
}

fn pointer_durably_admits_host(
    pointer: Option<&ActiveAppTransactionPointer>,
    journal: &AppTransactionJournal,
    self_pid: u64,
) -> bool {
    if !journal_cutover_is_active_or_committed(journal)
        || journal.app_bundle.new_owner_pid != Some(self_pid)
    {
        return false;
    }
    pointer.is_some_and(|ptr| {
        ptr.schema_version == APP_METADATA_SCHEMA_VERSION
            && ptr.transaction_id == journal.transaction_id
            && ptr.journal_file == app_tx_journal_filename(&journal.transaction_id)
            && ptr.cutover_committed
            && ptr.committed_owner_pid == Some(self_pid)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppTxTerminalConsistency {
    /// Terminal `Committed` with `cutover_committed == true`, `rename_stage == Committed`,
    /// and durable `pointer.cutover_committed == true`.
    CleanCommitted,
    /// Terminal `RolledBack` with `cutover_committed == false`, `rename_stage == RestoredOld`,
    /// and `!pointer.cutover_committed`.
    CleanRolledBack,
    /// Terminal `Committed` with `cutover_committed == true` and `rename_stage == Committed`,
    /// but `active.json` has not yet durably synced `cutover_committed == true`.
    CommittedPointerUnsynced,
    /// Terminal `Committed` or `RolledBack` with contradictory `cutover_committed` flag.
    ContradictoryCommitFlag,
    /// Terminal `Committed` or `RolledBack` with contradictory `rename_stage`.
    ContradictoryRenameStage,
    /// Terminal `RolledBack` with a `cutover_committed == true` active pointer.
    ContradictoryPointer,
    /// Terminal `RolledBack` that does not record the old generation, so host
    /// admission cannot identify (and never admits) any old host.
    MissingOldGeneration,
    /// Non-terminal state (`Staged`, `InProgress`, `RollingBack`, `RecoveryFailed`).
    NonTerminal,
}

fn classify_app_tx_terminal_consistency(
    snapshot: &ActiveAppTransactionSnapshot,
) -> AppTxTerminalConsistency {
    let journal = &snapshot.journal;
    let pointer_committed = snapshot
        .pointer
        .as_ref()
        .is_some_and(|ptr| ptr.cutover_committed);
    match journal.state {
        AppTransactionState::Committed => {
            if !journal.cutover_committed {
                AppTxTerminalConsistency::ContradictoryCommitFlag
            } else if journal.app_bundle.rename_stage != AppBundleRenameStage::Committed {
                AppTxTerminalConsistency::ContradictoryRenameStage
            } else if pointer_committed {
                AppTxTerminalConsistency::CleanCommitted
            } else {
                AppTxTerminalConsistency::CommittedPointerUnsynced
            }
        }
        AppTransactionState::RolledBack => {
            if journal.cutover_committed {
                AppTxTerminalConsistency::ContradictoryCommitFlag
            } else if pointer_committed {
                AppTxTerminalConsistency::ContradictoryPointer
            } else if journal.app_bundle.rename_stage != AppBundleRenameStage::RestoredOld {
                AppTxTerminalConsistency::ContradictoryRenameStage
            } else if journal
                .app_bundle
                .old_generation_id
                .as_deref()
                .is_none_or(str::is_empty)
            {
                AppTxTerminalConsistency::MissingOldGeneration
            } else {
                AppTxTerminalConsistency::CleanRolledBack
            }
        }
        AppTransactionState::Staged
        | AppTransactionState::InProgress
        | AppTransactionState::RollingBack
        | AppTransactionState::RecoveryFailed => AppTxTerminalConsistency::NonTerminal,
    }
}

fn evaluate_host_tx_admission(
    snapshot: Option<&ActiveAppTransactionSnapshot>,
    config: &Path,
    self_pid: u64,
    self_env_generation: Option<&str>,
    expected_service_pid: Option<u64>,
    context: HostAdmissionContext,
) -> HostTxAdmission {
    let Some(snapshot) = snapshot else {
        return match context {
            HostAdmissionContext::Preflight | HostAdmissionContext::UnderOwnLease => {
                HostTxAdmission::NoActiveTransaction
            }
            HostAdmissionContext::AfterLeaseFailure => {
                HostTxAdmission::Refuse(format_recovery_blocked_error(
                    "transaction_in_progress",
                    None,
                    None,
                    "active app transaction disappeared after mutation lease acquisition failed",
                    "retry startup after verifying service status",
                ))
            }
        };
    };
    let other_mutator_holds_lock = match context {
        HostAdmissionContext::UnderOwnLease => false,
        HostAdmissionContext::Preflight | HostAdmissionContext::AfterLeaseFailure => {
            an_existing_mutator_holds_lock(config)
        }
    };
    let journal = &snapshot.journal;
    match journal.state {
        AppTransactionState::Committed if !journal.cutover_committed => {
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "journal_corrupt",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "contradictory terminal state and cutover_committed flag",
                RECOVERY_FAILED_NEXT_STEP,
            ));
        }
        AppTransactionState::RolledBack if journal.cutover_committed => {
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "journal_corrupt",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "contradictory terminal state and cutover_committed flag",
                RECOVERY_FAILED_NEXT_STEP,
            ));
        }
        AppTransactionState::RecoveryFailed => {
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "recovery_failed",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                journal.detail.as_deref().unwrap_or("prior recovery failed"),
                journal
                    .next_step
                    .as_deref()
                    .unwrap_or(RECOVERY_FAILED_NEXT_STEP),
            ));
        }
        AppTransactionState::RolledBack => {
            if journal.app_bundle.rename_stage == AppBundleRenameStage::RestoredOld
                && is_expected_old_host(
                    journal,
                    self_pid,
                    self_env_generation,
                    expected_service_pid,
                )
            {
                return HostTxAdmission::AdmitOldHost;
            }
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "precommit_candidate_not_admitted",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "host does not match expected old generation or service PID after rollback",
                "leave the restored old host intact; do not admit an unauthorized host",
            ));
        }
        AppTransactionState::Committed
        | AppTransactionState::Staged
        | AppTransactionState::InProgress
        | AppTransactionState::RollingBack => {}
    }

    if journal.cutover_committed {
        if !journal_cutover_is_active_or_committed(journal) {
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "journal_corrupt",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "cutover_committed set on non-committed journal state or stage",
                RECOVERY_FAILED_NEXT_STEP,
            ));
        }
        if pointer_durably_admits_host(snapshot.pointer.as_ref(), journal, self_pid) {
            if self_env_generation
                .is_none_or(|gen_id| gen_id == journal.app_bundle.new_generation_id.as_str())
            {
                return HostTxAdmission::AdmitCommitted;
            }
            if other_mutator_holds_lock {
                return HostTxAdmission::Refuse(format_recovery_blocked_error(
                    "precommit_candidate_not_admitted",
                    Some(&journal.transaction_id),
                    Some(journal.app_bundle.rename_stage),
                    "host generation does not match committed transaction generation",
                    "wait for durable cutover commit before admitting business host startup",
                ));
            }
            return HostTxAdmission::NeedsPostCommitRecovery;
        }
        if journal.state == AppTransactionState::Committed
            && snapshot
                .pointer
                .as_ref()
                .is_some_and(|ptr| ptr.cutover_committed)
        {
            if !other_mutator_holds_lock
                || self_env_generation
                    .is_none_or(|gen_id| gen_id == journal.app_bundle.new_generation_id.as_str())
            {
                return HostTxAdmission::AdmitTerminalCommitted;
            }
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "precommit_candidate_not_admitted",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "host generation does not match committed transaction generation",
                "wait for durable cutover commit before admitting business host startup",
            ));
        }
        if journal.app_bundle.new_owner_pid != Some(self_pid) {
            if other_mutator_holds_lock {
                return HostTxAdmission::Refuse(format_recovery_blocked_error(
                    "precommit_candidate_not_admitted",
                    Some(&journal.transaction_id),
                    Some(journal.app_bundle.rename_stage),
                    "cutover committed without matching host PID",
                    "wait for durable cutover commit before admitting business host startup",
                ));
            }
            return HostTxAdmission::NeedsPostCommitRecovery;
        }
        if snapshot
            .pointer
            .as_ref()
            .and_then(|ptr| ptr.committed_owner_pid)
            .is_some_and(|pid| pid != self_pid)
        {
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "precommit_candidate_not_admitted",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "cutover pointer committed to a different host PID",
                "wait for durable cutover commit before admitting business host startup",
            ));
        }
        if other_mutator_holds_lock {
            let target_gen_matches =
                self_env_generation == Some(journal.app_bundle.new_generation_id.as_str());
            if target_gen_matches && expected_service_pid == Some(self_pid) {
                return HostTxAdmission::PrecommitHealthOnly {
                    transaction_id: journal.transaction_id.clone(),
                    generation_id: journal.app_bundle.new_generation_id.clone(),
                };
            }
            return HostTxAdmission::Refuse(format_recovery_blocked_error(
                "precommit_candidate_not_admitted",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "cutover pointer not yet durably synced for this host",
                "wait for durable cutover commit before admitting business host startup",
            ));
        }
        return HostTxAdmission::NeedsPostCommitRecovery;
    }

    // `cutover_committed == false` (Staged | InProgress | RollingBack).
    // If an active coordinator still holds the mutation lease, NEVER promote
    // from DB ownership (`AfterDbCommitBeforeJournal` window) and NEVER Proceed
    // straight into business; route strictly through pre-commit host disposition.
    if other_mutator_holds_lock {
        return match check_precommit_host_disposition(
            journal,
            config,
            self_pid,
            self_env_generation,
            expected_service_pid,
        ) {
            Ok(PrecommitHostDisposition::ProceedOldHost) => HostTxAdmission::AdmitOldHost,
            Ok(PrecommitHostDisposition::PrecommitHealthOnly {
                transaction_id,
                generation_id,
            }) => HostTxAdmission::PrecommitHealthOnly {
                transaction_id,
                generation_id,
            },
            Err(error) => HostTxAdmission::Refuse(error),
        };
    }

    match db_proves_bootstrapped_commit(config, journal) {
        Ok(true) => HostTxAdmission::NeedsPostCommitRecovery,
        Ok(false) => HostTxAdmission::Refuse(orphan_blocked(journal)),
        Err(error) => HostTxAdmission::Refuse(commit_proof_read_error(journal, &error)),
    }
}

pub(crate) fn precheck_app_journal_before_host_reap_disposition(
    config: &Path,
    state: &Path,
) -> Result<Option<PrecommitHostDisposition>, String> {
    let self_pid = u64::from(std::process::id());
    let self_env_generation = std::env::var("HERDR_MCP_RUNTIME_GENERATION").ok();
    precheck_app_journal_before_host_reap_disposition_with(
        config,
        state,
        self_pid,
        self_env_generation.as_deref(),
        |owner_launch_id| owner_launch_id.and_then(launchd_service_pid),
    )
}

fn precheck_app_journal_before_host_reap_disposition_with(
    config: &Path,
    state: &Path,
    self_pid: u64,
    self_env_generation: Option<&str>,
    resolve_expected_pid: impl FnOnce(Option<&str>) -> Option<u64>,
) -> Result<Option<PrecommitHostDisposition>, String> {
    let disposition = precheck_app_journal_before_host_reap_disposition_in(
        config,
        self_pid,
        self_env_generation,
        resolve_expected_pid,
    )?;
    if !matches!(
        disposition,
        Some(PrecommitHostDisposition::PrecommitHealthOnly { .. })
    ) {
        crate::updater::precheck_bridge_owner_takeover_paths(config, state)?;
    }
    Ok(disposition)
}

fn precheck_app_journal_before_host_reap_disposition_in(
    config: &Path,
    self_pid: u64,
    self_env_generation: Option<&str>,
    resolve_expected_pid: impl FnOnce(Option<&str>) -> Option<u64>,
) -> Result<Option<PrecommitHostDisposition>, String> {
    let tx_dir = config.join("runtime").join(APP_TRANSACTIONS_DIR);
    let snapshot = read_active_app_transaction_snapshot_in(&tx_dir).map_err(|e| {
        format_recovery_blocked_error("journal_corrupt", None, None, &e, RECOVERY_FAILED_NEXT_STEP)
    })?;
    let expected_pid = snapshot
        .as_ref()
        .and_then(|s| resolve_expected_pid(s.journal.app_bundle.owner_launch_id.as_deref()));
    match evaluate_host_tx_admission(
        snapshot.as_ref(),
        config,
        self_pid,
        self_env_generation,
        expected_pid,
        HostAdmissionContext::Preflight,
    ) {
        HostTxAdmission::PrecommitHealthOnly {
            transaction_id,
            generation_id,
        } => Ok(Some(PrecommitHostDisposition::PrecommitHealthOnly {
            transaction_id,
            generation_id,
        })),
        HostTxAdmission::AdmitOldHost => {
            if snapshot
                .as_ref()
                .is_some_and(|s| s.journal.state == AppTransactionState::RollingBack)
            {
                Ok(Some(PrecommitHostDisposition::ProceedOldHost))
            } else {
                Ok(None)
            }
        }
        HostTxAdmission::NoActiveTransaction
        | HostTxAdmission::AdmitCommitted
        | HostTxAdmission::AdmitTerminalCommitted
        | HostTxAdmission::NeedsPostCommitRecovery => Ok(None),
        HostTxAdmission::Refuse(error) => Err(error),
    }
}

#[cfg(test)]
pub(crate) fn precheck_app_journal_before_host_reap(config: &Path) -> Result<(), String> {
    precheck_app_journal_before_host_reap_disposition(config, config).map(|_| ())
}

pub(crate) fn poll_precommit_candidate_status(
    config_dir: &Path,
    transaction_id: &str,
    generation_id: &str,
    self_pid: u64,
) -> PrecommitPollOutcome {
    if !valid_app_tx_id(transaction_id) {
        return PrecommitPollOutcome::Aborted("invalid transaction id".to_owned());
    }
    let tx_dir = config_dir.join("runtime").join(APP_TRANSACTIONS_DIR);
    let path = tx_dir.join(app_tx_journal_filename(transaction_id));
    let bytes = match read_optional_bounded(&path, MAX_APP_JSON_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return PrecommitPollOutcome::Aborted(
                "app transaction journal disappeared before commit".to_owned(),
            );
        }
        Err(error) => return PrecommitPollOutcome::Aborted(error),
    };
    let journal: AppTransactionJournal = match serde_json::from_slice(&bytes) {
        Ok(journal) => journal,
        Err(error) => {
            return PrecommitPollOutcome::Aborted(format!(
                "invalid app transaction journal: {error}"
            ));
        }
    };
    if journal.schema_version != APP_METADATA_SCHEMA_VERSION
        || journal.transaction_id != transaction_id
        || journal.app_bundle.new_generation_id != generation_id
    {
        return PrecommitPollOutcome::Aborted(
            "app transaction identity or generation mismatch".to_owned(),
        );
    }

    let pointer_path = tx_dir.join(ACTIVE_APP_TX_FILE);
    let pointer = match read_optional_bounded(&pointer_path, MAX_APP_JSON_BYTES) {
        Ok(Some(bytes)) => {
            let ptr = match serde_json::from_slice::<ActiveAppTransactionPointer>(&bytes) {
                Ok(ptr) => ptr,
                Err(error) => {
                    return PrecommitPollOutcome::Aborted(format!(
                        "invalid active app transaction pointer: {error}"
                    ));
                }
            };
            if ptr.schema_version != APP_METADATA_SCHEMA_VERSION
                || ptr.transaction_id != transaction_id
                || ptr.journal_file != app_tx_journal_filename(transaction_id)
                || (ptr.committed_owner_pid.is_some() && !ptr.cutover_committed)
            {
                return PrecommitPollOutcome::Aborted(
                    "active app transaction pointer identity mismatch".to_owned(),
                );
            }
            Some(ptr)
        }
        Ok(None) => None,
        Err(error) => return PrecommitPollOutcome::Aborted(error),
    };

    let snapshot = ActiveAppTransactionSnapshot { pointer, journal };
    match evaluate_host_tx_admission(
        Some(&snapshot),
        config_dir,
        self_pid,
        Some(generation_id),
        Some(self_pid),
        HostAdmissionContext::Preflight,
    ) {
        HostTxAdmission::NoActiveTransaction => PrecommitPollOutcome::Aborted(
            "app transaction journal disappeared before commit".to_owned(),
        ),
        HostTxAdmission::AdmitCommitted => PrecommitPollOutcome::Committed,
        HostTxAdmission::PrecommitHealthOnly { .. } => PrecommitPollOutcome::Wait,
        HostTxAdmission::AdmitTerminalCommitted => {
            PrecommitPollOutcome::Aborted("cutover committed without matching host PID".to_owned())
        }
        HostTxAdmission::AdmitOldHost => PrecommitPollOutcome::Aborted(format!(
            "app transaction transitioned to {:?}",
            snapshot.journal.state
        )),
        HostTxAdmission::NeedsPostCommitRecovery => PrecommitPollOutcome::Aborted(
            if snapshot.journal.cutover_committed {
                "cutover journal was not durably synced before coordinator exited"
            } else {
                "transaction coordinator released lock before durable commit"
            }
            .to_owned(),
        ),
        HostTxAdmission::Refuse(reason) => PrecommitPollOutcome::Aborted(reason),
    }
}

pub(in crate::service_manager) fn precheck_orphan_before_lease(
    config: &Path,
) -> Result<(), String> {
    let tx_dir = config.join("runtime").join(APP_TRANSACTIONS_DIR);
    let Some(j) = read_active_app_transaction_in(&tx_dir).map_err(|e| {
        format_recovery_blocked_error("journal_corrupt", None, None, &e, RECOVERY_FAILED_NEXT_STEP)
    })?
    else {
        return Ok(());
    };
    if uncommitted_replay(&j)
        && !db_proves_bootstrapped_commit(config, &j)
            .map_err(|error| commit_proof_read_error(&j, &error))?
    {
        if an_existing_mutator_holds_lock(config) {
            return Err(format_recovery_blocked_error(
                "transaction_in_progress",
                Some(&j.transaction_id),
                Some(j.app_bundle.rename_stage),
                "another service mutation holds the lease",
                "wait for the ongoing mutation; do not replay the journal",
            ));
        }
        return Err(orphan_blocked(&j));
    }
    Ok(())
}

fn write_app_transaction_journal(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
) -> Result<(), String> {
    write_app_transaction_journal_with_pointer_boundary(paths, journal, || Ok(()))
}

fn write_app_transaction_journal_with_pointer_boundary(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
    before_pointer: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    ensure_secure_dir(&paths.config_dir)?;
    ensure_secure_dir(&paths.runtime_root)?;
    let tx_dir = app_transactions_dir(paths);
    ensure_secure_dir(&tx_dir)?;
    let file_name = app_tx_journal_filename(&journal.transaction_id);
    let mut bytes = serde_json::to_vec_pretty(journal)
        .map_err(|error| format!("cannot encode app transaction journal: {error}"))?;
    bytes.push(b'\n');
    atomic_write_fsynced(&tx_dir.join(&file_name), &bytes, 0o600)?;
    before_pointer()?;
    let pointer_admits_commit = journal_cutover_is_active_or_committed(journal);
    let pointer = ActiveAppTransactionPointer {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        transaction_id: journal.transaction_id.clone(),
        journal_file: file_name,
        cutover_committed: pointer_admits_commit,
        committed_owner_pid: if pointer_admits_commit {
            journal.app_bundle.new_owner_pid
        } else {
            None
        },
    };
    let mut ptr_bytes = serde_json::to_vec_pretty(&pointer)
        .map_err(|error| format!("cannot encode active app transaction pointer: {error}"))?;
    ptr_bytes.push(b'\n');
    atomic_write_fsynced(&tx_dir.join(ACTIVE_APP_TX_FILE), &ptr_bytes, 0o600)
}

fn persist_initial_journal(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
    ops: &dyn AppTransactionOps,
) -> Result<(), String> {
    ops.checkpoint(AppTxFailurePoint::InitialJournal)?;
    write_app_transaction_journal_with_pointer_boundary(paths, journal, || {
        ops.checkpoint(AppTxFailurePoint::InitialBeforePointer)
    })
}

fn persist_terminal_journal(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
    ops: &dyn AppTransactionOps,
) -> Result<(), String> {
    ops.checkpoint(AppTxFailurePoint::TerminalJournal)?;
    write_app_transaction_journal_with_pointer_boundary(paths, journal, || {
        ops.checkpoint(AppTxFailurePoint::TerminalBeforePointer)
    })?;
    ops.checkpoint(AppTxFailurePoint::TerminalWritten)
}

/// Only the mutation lease holder reaps terminal evidence. The independent host-start
/// fast path never races a mutator to delete an artifact.
fn reap_terminal_artifacts(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
    ops: &dyn AppTransactionOps,
) -> Result<(), String> {
    let tx = &journal.transaction_id;
    let terminal = matches!(
        (&journal.state, journal.cutover_committed),
        (AppTransactionState::Committed, true) | (AppTransactionState::RolledBack, false)
    );
    if !terminal || !valid_app_tx_id(tx) {
        return Err("refusing to reap non-terminal or invalid app transaction".into());
    }
    // Older journals without durable recovery context have no owned snapshot.
    let Some(recovery) = &journal.recovery else {
        return Ok(());
    };
    if recovery.snapshot_dir != tx_snapshot_dir_name(tx)
        || journal.app_bundle.app_path != paths.stable_app_bundle.to_string_lossy().as_ref()
    {
        return Err("terminal transaction paths are not owned by this transaction".into());
    }
    let snap = app_transactions_dir(paths).join(&recovery.snapshot_dir);
    let pending = |e: String| format!("app transaction {tx} is terminal; cleanup pending: {e}");
    let remove_dir_if_present = |path: &Path| -> Result<(), String> {
        let parent = path.parent().ok_or("missing artifact parent")?;
        match fs::symlink_metadata(parent) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => (),
            _ => {
                return Err(format!(
                    "unsafe or unreadable artifact parent {}",
                    parent.display()
                ));
            }
        }
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("cannot reap {}: {e}", path.display()))?;
                Ok(())
            }
            _ => Err(format!(
                "unsafe or unreadable app transaction artifact {}",
                path.display()
            )),
        }
    };
    remove_dir_if_present(&sibling_staging_path(paths, tx)).map_err(&pending)?;
    if journal.state == AppTransactionState::Committed {
        remove_dir_if_present(&sibling_backup_path(paths, tx)).map_err(&pending)?;
    }
    // An absent name can mean a previous unlink succeeded but the directory
    // fsync failed. Only a successful parent sync proves durable cleanup.
    ops.sync_cleanup_parent(journal, &paths.applications_dir)
        .map_err(&pending)?;
    if journal.state == AppTransactionState::Committed && is_cross_layout_bare_restore(journal) {
        let anchor_path = pre_app_bare_restore_path(paths);
        match fs::symlink_metadata(&anchor_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                remove_regular_file(&anchor_path).map_err(&pending)?;
                sync_dir(&paths.runtime_root).map_err(&pending)?;
            }
            _ => {
                return Err(pending(format!(
                    "unsafe or unreadable {PRE_APP_BARE_RESTORE_FILE} during cleanup"
                )));
            }
        }
    }
    if journal.state == AppTransactionState::RolledBack
        && journal.kind == AppTransactionKind::Update
        && fs::symlink_metadata(&snap).is_ok()
    {
        let cleanup_specs = [
            (
                recovery.server_backup_file.as_deref(),
                format!("{}.rust-server.", paths.service_label),
                Some(recovery.plist_snapshot_sha256.as_str()),
            ),
            (
                recovery.health_watchdog_backup_file.as_deref(),
                format!("{}.health-watchdog.", paths.service_label),
                recovery.health_watchdog_snapshot_sha256.as_deref(),
            ),
        ];
        let has_any_backup = cleanup_specs.iter().any(|(name, _, _)| name.is_some());
        if has_any_backup {
            let meta =
                fs::symlink_metadata(&paths.backups_dir).map_err(|e| pending(e.to_string()))?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(pending("unsafe backup directory".into()));
            }
            for (maybe_name, prefix, expected_sha) in cleanup_specs {
                let Some(name) = maybe_name else {
                    continue;
                };
                let timestamp = name
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix(".plist"));
                if !timestamp
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err(pending("invalid generated backup name".into()));
                }
                let path = paths.backups_dir.join(name);
                if let Some(bytes) = read_optional_bounded(&path, 256 * 1024).map_err(&pending)? {
                    if Some(sha256_bytes(&bytes).as_str()) != expected_sha {
                        return Err(pending(
                            "rollback backup digest no longer matches transaction".into(),
                        ));
                    }
                    remove_regular_file(&path).map_err(&pending)?;
                }
            }
            ops.sync_cleanup_parent(journal, &paths.backups_dir)
                .map_err(&pending)?;
        }
    }
    remove_dir_if_present(&snap).map_err(&pending)?;
    ops.sync_cleanup_parent(journal, &app_transactions_dir(paths))
        .map_err(&pending)
}

type StateLedgerEntry = (String, Option<Vec<u8>>);
type StateLedgerSnapshot = Vec<StateLedgerEntry>;

/// Witness proving all business writers on `state.db` were continuously stopped
/// and fenced from snapshot capture through byte-level restore completion.
///
/// No production constructor exists on macOS yet because no cross-process
/// all-writer SQLite exclusion boundary is established.
pub(super) struct ContinuousLedgerFence {
    transaction_id: String,
    config_dir: PathBuf,
}

impl ContinuousLedgerFence {
    #[cfg(test)]
    pub(super) fn new_for_test(transaction_id: &str, config_dir: &Path) -> Self {
        let canonical = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        Self {
            transaction_id: transaction_id.to_owned(),
            config_dir: canonical,
        }
    }

    fn matches(&self, transaction_id: &str, config_dir: &Path) -> bool {
        let canonical = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        self.transaction_id == transaction_id && self.config_dir == canonical
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
fn capture_state_ledger_in_memory(config_dir: &Path) -> Result<StateLedgerSnapshot, String> {
    let mut captured = Vec::with_capacity(STATE_LEDGER_FILES.len());
    for name in STATE_LEDGER_FILES {
        let path = config_dir.join(name);
        let bytes = read_optional_bounded(&path, MAX_LEDGER_FILE_BYTES)?;
        captured.push((name.to_owned(), bytes));
    }
    Ok(captured)
}

fn restore_state_ledger_in_memory(
    config_dir: &Path,
    snapshot: &[(String, Option<Vec<u8>>)],
) -> Result<(), String> {
    for (name, bytes) in snapshot {
        let path = config_dir.join(name);
        match bytes {
            Some(data) => atomic_write_fsynced(&path, data, 0o600)?,
            None => remove_regular_file(&path)?,
        }
    }
    sync_dir(config_dir)
}

fn validate_single_component_name(name: &str, label: &str) -> Result<(), String> {
    let path = Path::new(name);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(component)), None) if component.to_str() == Some(name) => Ok(()),
        _ => Err(format!("{label} must be a single path component: {name}")),
    }
}

fn tx_snapshot_dir_name(tx_id: &str) -> String {
    format!("{tx_id}.snapshot")
}

fn resolve_tx_snapshot_dir(
    paths: &ServicePaths,
    tx_id: &str,
    dir_name: &str,
) -> Result<PathBuf, String> {
    if !valid_app_tx_id(tx_id) || dir_name != tx_snapshot_dir_name(tx_id) {
        return Err(format!(
            "invalid app transaction snapshot directory name {dir_name:?} for {tx_id}"
        ));
    }
    let tx_dir = app_transactions_dir(paths);
    let tx_dir_meta = fs::symlink_metadata(&tx_dir).map_err(|error| {
        format!(
            "cannot inspect app transactions directory {}: {error}",
            tx_dir.display()
        )
    })?;
    if tx_dir_meta.file_type().is_symlink() || !tx_dir_meta.is_dir() {
        return Err("app-transactions directory must not be a symlink".to_owned());
    }
    let snapshot_dir = tx_dir.join(dir_name);
    let snap_meta = fs::symlink_metadata(&snapshot_dir).map_err(|error| {
        format!(
            "missing app transaction snapshot {}: {error}",
            snapshot_dir.display()
        )
    })?;
    if snap_meta.file_type().is_symlink() || !snap_meta.is_dir() {
        return Err(format!(
            "app transaction snapshot {} must be a real non-symlink directory",
            snapshot_dir.display()
        ));
    }
    Ok(snapshot_dir)
}

#[derive(Default)]
struct HealthWatchdogSnapshotInput<'a> {
    update_retire: Option<(&'a [u8], bool, Option<&'a str>)>,
    rollback_restore: Option<(&'a [u8], bool)>,
}

#[allow(clippy::too_many_arguments)]
fn persist_tx_snapshot(
    paths: &ServicePaths,
    tx_id: &str,
    old_plist_bytes: &[u8],
    new_plist_bytes: &[u8],
    prev_marker_bytes: Option<&[u8]>,
    previous_current_target: &Path,
    previous_was_loaded: bool,
    new_was_loaded: bool,
    ledger_snapshot: Option<&[StateLedgerEntry]>,
    ledger_restore_proven: bool,
    new_executable_sha256: &str,
    rollback_id: Option<&str>,
    server_backup_file: Option<&str>,
    health_watchdog: HealthWatchdogSnapshotInput<'_>,
    ops: &dyn AppTransactionOps,
) -> Result<AppTransactionRecoveryContext, String> {
    if !valid_app_tx_id(tx_id) {
        return Err(format!("invalid app transaction id {tx_id}"));
    }
    if ledger_restore_proven && ledger_snapshot.is_none() {
        return Err("cannot mark ledger restore proven without a captured snapshot".to_owned());
    }
    ensure_secure_dir(&paths.config_dir)?;
    ensure_secure_dir(&paths.runtime_root)?;
    let tx_dir = app_transactions_dir(paths);
    ensure_secure_dir(&tx_dir)?;

    let dir_name = tx_snapshot_dir_name(tx_id);
    let snapshot_dir = tx_dir.join(&dir_name);
    if fs::symlink_metadata(&snapshot_dir).is_ok() {
        return Err(format!(
            "app transaction snapshot directory already exists: {}",
            snapshot_dir.display()
        ));
    }
    let mut any_file_fsynced = false;
    let build_res = (|| -> Result<AppTransactionRecoveryContext, String> {
        ensure_secure_dir(&snapshot_dir)?;

        atomic_write_fsynced_with_parent_sync(
            &snapshot_dir.join("plist.bak"),
            old_plist_bytes,
            0o600,
            || {
                any_file_fsynced = true;
            },
            |parent| {
                ops.checkpoint(AppTxFailurePoint::SnapshotFirstFileParentSync)?;
                sync_dir(parent)
            },
        )?;
        ops.checkpoint(AppTxFailurePoint::SnapshotAfterFirstFile)?;
        atomic_write_fsynced(&snapshot_dir.join("new-plist.bak"), new_plist_bytes, 0o600)?;
        let marker_snapshot_sha256 = match prev_marker_bytes {
            Some(bytes) => {
                atomic_write_fsynced(&snapshot_dir.join("app-layout.json.bak"), bytes, 0o600)?;
                Some(sha256_bytes(bytes))
            }
            None => None,
        };
        let (
            health_watchdog_snapshot_sha256,
            health_watchdog_was_loaded,
            health_watchdog_backup_file,
        ) = match health_watchdog.update_retire {
            Some((bytes, was_loaded, backup_file)) => {
                atomic_write_fsynced(
                    &snapshot_dir.join("health-watchdog.plist.bak"),
                    bytes,
                    0o600,
                )?;
                (
                    Some(sha256_bytes(bytes)),
                    was_loaded,
                    backup_file.map(str::to_owned),
                )
            }
            None => (None, false, None),
        };
        let (rollback_restore_health_watchdog_sha256, rollback_restore_health_watchdog_loaded) =
            match health_watchdog.rollback_restore {
                Some((bytes, was_loaded)) => {
                    atomic_write_fsynced(
                        &snapshot_dir.join("rollback-health-watchdog.plist.bak"),
                        bytes,
                        0o600,
                    )?;
                    (Some(sha256_bytes(bytes)), was_loaded)
                }
                None => (None, false),
            };

        let mut ledger_files = Vec::new();
        if let Some(ledger_snapshot) = ledger_snapshot {
            let ledger_dir = snapshot_dir.join("ledger");
            ensure_secure_dir(&ledger_dir)?;
            ledger_files.reserve(ledger_snapshot.len());
            for (file_name, bytes) in ledger_snapshot {
                validate_single_component_name(file_name, "ledger snapshot file")?;
                let meta = match bytes {
                    Some(data) => {
                        atomic_write_fsynced(&ledger_dir.join(file_name), data, 0o600)?;
                        LedgerFileSnapshotMeta {
                            file_name: file_name.clone(),
                            present: true,
                            sha256: Some(sha256_bytes(data)),
                        }
                    }
                    None => LedgerFileSnapshotMeta {
                        file_name: file_name.clone(),
                        present: false,
                        sha256: None,
                    },
                };
                ledger_files.push(meta);
            }
            sync_dir(&ledger_dir)?;
        }

        sync_dir(&snapshot_dir)?;
        sync_dir(&tx_dir)?;

        Ok(AppTransactionRecoveryContext {
            snapshot_dir: dir_name.clone(),
            previous_current_target: previous_current_target.to_string_lossy().into_owned(),
            previous_was_loaded,
            new_was_loaded,
            plist_snapshot_sha256: sha256_bytes(old_plist_bytes),
            new_plist_snapshot_sha256: Some(sha256_bytes(new_plist_bytes)),
            marker_snapshot_sha256,
            ledger_files,
            new_executable_sha256: new_executable_sha256.to_owned(),
            rollback_id: rollback_id.map(str::to_owned),
            server_backup_file: server_backup_file.map(str::to_owned),
            health_watchdog_snapshot_sha256,
            health_watchdog_was_loaded,
            health_watchdog_backup_file,
            rollback_restore_health_watchdog_sha256,
            rollback_restore_health_watchdog_loaded,
            ledger_restore_proven,
            bare_binary_sha256: None,
            bare_previous_generation_id: None,
        })
    })();
    if build_res.is_err() && !any_file_fsynced {
        let _ = fs::remove_dir_all(&snapshot_dir);
    }
    build_res
}

fn validate_ledger_snapshot_metas(
    snapshot_dir: &Path,
    expected_files: &[LedgerFileSnapshotMeta],
) -> Result<StateLedgerSnapshot, String> {
    if expected_files.len() != STATE_LEDGER_FILES.len() {
        return Err("state ledger snapshot metadata has unexpected entry count".to_owned());
    }
    let ledger_dir = snapshot_dir.join("ledger");
    let ledger_meta = fs::symlink_metadata(&ledger_dir).map_err(|error| {
        format!(
            "state ledger snapshot directory {} missing: {error}",
            ledger_dir.display()
        )
    })?;
    if ledger_meta.file_type().is_symlink() || !ledger_meta.is_dir() {
        return Err("state ledger snapshot directory must not be a symlink".to_owned());
    }

    let mut seen = BTreeSet::new();
    let mut loaded = Vec::with_capacity(expected_files.len());
    for entry in expected_files {
        if !STATE_LEDGER_FILES.contains(&entry.file_name.as_str())
            || !seen.insert(entry.file_name.as_str())
        {
            return Err(format!(
                "unexpected or duplicate state ledger snapshot entry {:?}",
                entry.file_name
            ));
        }
        if entry.present {
            let expected_sha = entry.sha256.as_deref().ok_or_else(|| {
                format!(
                    "state ledger snapshot {} marked present without sha256",
                    entry.file_name
                )
            })?;
            let snap_file = ledger_dir.join(&entry.file_name);
            let bytes =
                read_optional_bounded(&snap_file, MAX_LEDGER_FILE_BYTES)?.ok_or_else(|| {
                    format!("missing state ledger snapshot file {}", snap_file.display())
                })?;
            if sha256_bytes(&bytes) != expected_sha {
                return Err(format!(
                    "state ledger snapshot {} sha256 mismatch",
                    entry.file_name
                ));
            }
            loaded.push((entry.file_name.clone(), Some(bytes)));
        } else {
            if entry.sha256.is_some() {
                return Err(format!(
                    "state ledger snapshot {} marked absent with sha256",
                    entry.file_name
                ));
            }
            loaded.push((entry.file_name.clone(), None));
        }
    }
    Ok(loaded)
}

fn restore_state_ledger_from_snapshot(
    paths: &ServicePaths,
    snapshot_dir: &Path,
    expected_files: &[LedgerFileSnapshotMeta],
) -> Result<(), String> {
    let loaded = validate_ledger_snapshot_metas(snapshot_dir, expected_files)?;
    restore_state_ledger_in_memory(&paths.config_dir, &loaded)?;

    // Post-verify every file matches exact presence and byte digest.
    for (meta, (name, _)) in expected_files.iter().zip(loaded.iter()) {
        let dest = paths.config_dir.join(name);
        let actual = read_optional_bounded(&dest, MAX_LEDGER_FILE_BYTES)?;
        match (meta.present, meta.sha256.as_deref(), actual) {
            (true, Some(expected_sha), Some(bytes)) if sha256_bytes(&bytes) == expected_sha => {}
            (false, None, None) => {}
            _ => {
                return Err(format!(
                    "restored state ledger file {} failed post-restore byte verification",
                    dest.display()
                ));
            }
        }
    }
    Ok(())
}

/// Host-start fast path: is there any app transaction evidence worth the full
/// admission path?
///
/// This deliberately delegates to the same strict snapshot reader the admission
/// itself uses, so an unreadable entry, an invalid journal name, a symlinked or
/// non-directory `app-transactions` path is an error instead of a silent
/// "nothing found". A directory that is provably empty of active transactions
/// still returns `Ok(false)` and lets the host start proceed.
pub(super) fn has_active_app_transaction_file(config_dir: &Path) -> Result<bool, String> {
    let tx_dir = config_dir.join("runtime").join(APP_TRANSACTIONS_DIR);
    Ok(read_active_app_transaction_snapshot_in(&tx_dir)?.is_some())
}

fn format_recovery_blocked_error(
    status: &str,
    tx_id: Option<&str>,
    stage: Option<AppBundleRenameStage>,
    detail: &str,
    next_step: &str,
) -> String {
    let mut msg = format!("app bundle transaction blocked (status={status}");
    if let Some(tx_id) = tx_id {
        msg.push_str(&format!(", transaction_id={tx_id}"));
    }
    if let Some(stage) = stage {
        msg.push_str(&format!(", rename_stage={stage:?}"));
    }
    msg.push_str(&format!("): {detail}; next_step={next_step}"));
    msg
}

fn ensure_no_blocked_app_transaction(paths: &ServicePaths) -> Result<(), String> {
    match read_active_app_transaction(paths) {
        Ok(None) => Ok(()),
        Ok(Some(active)) => match active.state {
            AppTransactionState::Committed if active.cutover_committed => Ok(()),
            AppTransactionState::RolledBack if !active.cutover_committed => Ok(()),
            AppTransactionState::Committed | AppTransactionState::RolledBack => {
                Err(format_recovery_blocked_error(
                    "journal_corrupt",
                    Some(&active.transaction_id),
                    Some(active.app_bundle.rename_stage),
                    "contradictory terminal transaction state and cutover_committed flag",
                    RECOVERY_FAILED_NEXT_STEP,
                ))
            }
            AppTransactionState::RecoveryFailed => Err(format_recovery_blocked_error(
                "recovery_failed",
                Some(&active.transaction_id),
                Some(active.app_bundle.rename_stage),
                active.detail.as_deref().unwrap_or("prior recovery failed"),
                active
                    .next_step
                    .as_deref()
                    .unwrap_or(RECOVERY_FAILED_NEXT_STEP),
            )),
            _ => Err(format_recovery_blocked_error(
                "unfinished_transaction",
                Some(&active.transaction_id),
                Some(active.app_bundle.rename_stage),
                active
                    .detail
                    .as_deref()
                    .unwrap_or("unfinished app bundle transaction on disk"),
                "run 'herdr-mcp service restart' (or another service mutation) from an independent terminal to complete crash recovery",
            )),
        },
        Err(error) => Err(format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )),
    }
}

/// Shared read-only check for any conflicting or unreadable app-bundle transaction under
/// `<config_dir>/runtime/app-transactions`.
///
/// Reuses `read_active_app_transaction_snapshot_in` so pointered, pointer-less, `RecoveryFailed`,
/// unsynced-pointer, contradictory-terminal, and corrupt/unreadable transaction stores all refuse
/// consistently without mutating the store.
pub(crate) fn ensure_no_conflicting_app_transaction(config_dir: &Path) -> Result<(), String> {
    let runtime_dir = config_dir.join("runtime");
    match fs::symlink_metadata(&runtime_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format_recovery_blocked_error(
                "journal_corrupt",
                None,
                None,
                &format!(
                    "cannot inspect runtime directory {}: {error}",
                    runtime_dir.display()
                ),
                RECOVERY_FAILED_NEXT_STEP,
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format_recovery_blocked_error(
                "journal_corrupt",
                None,
                None,
                "runtime directory must not be a symlink",
                RECOVERY_FAILED_NEXT_STEP,
            ));
        }
        Ok(_) => {}
    }

    let tx_dir = runtime_dir.join(APP_TRANSACTIONS_DIR);
    let Some(snapshot) = read_active_app_transaction_snapshot_in(&tx_dir).map_err(|error| {
        format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )
    })?
    else {
        return Ok(());
    };

    let active = &snapshot.journal;
    match classify_app_tx_terminal_consistency(&snapshot) {
        AppTxTerminalConsistency::CleanCommitted | AppTxTerminalConsistency::CleanRolledBack => {
            Ok(())
        }
        AppTxTerminalConsistency::CommittedPointerUnsynced => Err(format_recovery_blocked_error(
            "unfinished_transaction",
            Some(&active.transaction_id),
            Some(active.app_bundle.rename_stage),
            "committed transaction pointer is not yet durably synced",
            "run 'herdr-mcp service restart' (or another service mutation) from an independent terminal to complete crash recovery",
        )),
        AppTxTerminalConsistency::ContradictoryCommitFlag => Err(format_recovery_blocked_error(
            "journal_corrupt",
            Some(&active.transaction_id),
            Some(active.app_bundle.rename_stage),
            "contradictory terminal transaction state and cutover_committed flag",
            RECOVERY_FAILED_NEXT_STEP,
        )),
        AppTxTerminalConsistency::ContradictoryRenameStage => Err(format_recovery_blocked_error(
            "journal_corrupt",
            Some(&active.transaction_id),
            Some(active.app_bundle.rename_stage),
            "contradictory terminal transaction state and rename stage",
            RECOVERY_FAILED_NEXT_STEP,
        )),
        AppTxTerminalConsistency::ContradictoryPointer => Err(format_recovery_blocked_error(
            "journal_corrupt",
            Some(&active.transaction_id),
            Some(active.app_bundle.rename_stage),
            "rolled-back transaction has cutover_committed pointer",
            RECOVERY_FAILED_NEXT_STEP,
        )),
        AppTxTerminalConsistency::MissingOldGeneration => Err(format_recovery_blocked_error(
            "journal_corrupt",
            Some(&active.transaction_id),
            Some(active.app_bundle.rename_stage),
            "rolled-back transaction does not record the old generation",
            RECOVERY_FAILED_NEXT_STEP,
        )),
        AppTxTerminalConsistency::NonTerminal => match active.state {
            AppTransactionState::RecoveryFailed => Err(format_recovery_blocked_error(
                "recovery_failed",
                Some(&active.transaction_id),
                Some(active.app_bundle.rename_stage),
                active.detail.as_deref().unwrap_or("prior recovery failed"),
                active
                    .next_step
                    .as_deref()
                    .unwrap_or(RECOVERY_FAILED_NEXT_STEP),
            )),
            AppTransactionState::Staged
            | AppTransactionState::InProgress
            | AppTransactionState::RollingBack => Err(format_recovery_blocked_error(
                "unfinished_transaction",
                Some(&active.transaction_id),
                Some(active.app_bundle.rename_stage),
                active
                    .detail
                    .as_deref()
                    .unwrap_or("unfinished app bundle transaction on disk"),
                "run 'herdr-mcp service restart' (or another service mutation) from an independent terminal to complete crash recovery",
            )),
            AppTransactionState::Committed | AppTransactionState::RolledBack => unreachable!(),
        },
    }
}

/// Read-only inspection of `active.json` for `service status`.
pub(super) fn inspect_app_transaction_status(paths: &ServicePaths) -> Option<Value> {
    match read_active_app_transaction(paths) {
        Ok(None) => None,
        Ok(Some(active)) => match active.state {
            AppTransactionState::Committed if active.cutover_committed => None,
            AppTransactionState::RolledBack if !active.cutover_committed => None,
            AppTransactionState::RecoveryFailed => Some(json!({
                "status": "recovery_failed",
                "transaction_id": active.transaction_id,
                "kind": active.kind,
                "rename_stage": active.app_bundle.rename_stage,
                "cutover_committed": active.cutover_committed,
                "detail": active.detail,
                "next_step": active.next_step.unwrap_or_else(|| RECOVERY_FAILED_NEXT_STEP.to_owned()),
            })),
            AppTransactionState::Committed | AppTransactionState::RolledBack => Some(json!({
                "status": "journal_corrupt",
                "transaction_id": active.transaction_id,
                "kind": active.kind,
                "rename_stage": active.app_bundle.rename_stage,
                "cutover_committed": active.cutover_committed,
                "detail": "contradictory terminal state and cutover_committed flag",
                "next_step": RECOVERY_FAILED_NEXT_STEP,
            })),
            _ => Some(json!({
                "status": if active.cutover_committed { "unfinished_post_commit" } else { "unfinished_pre_commit" },
                "transaction_id": active.transaction_id,
                "kind": active.kind,
                "state": active.state,
                "rename_stage": active.app_bundle.rename_stage,
                "cutover_committed": active.cutover_committed,
                "detail": active.detail,
                "next_step": active.next_step.unwrap_or_else(|| {
                    "run 'herdr-mcp service restart' from an independent terminal to complete crash recovery".to_owned()
                }),
            })),
        },
        Err(error) => Some(json!({
            "status": "journal_corrupt",
            "detail": error,
            "next_step": RECOVERY_FAILED_NEXT_STEP,
        })),
    }
}

/// Return any generation IDs referenced by an uncommitted/failed app bundle
/// transaction so generation GC never deletes them.
pub(super) fn protected_app_transaction_generations(
    paths: &ServicePaths,
) -> Result<BTreeSet<String>, String> {
    let mut protected = BTreeSet::new();
    if let Some(active) = read_active_app_transaction(paths)?
        && !matches!(
            active.state,
            AppTransactionState::Committed | AppTransactionState::RolledBack
        )
    {
        if let Some(old_gen) = active.app_bundle.old_generation_id {
            protected.insert(old_gen);
        }
        protected.insert(active.app_bundle.new_generation_id);
    }
    if let Some(anchor) = read_pre_app_bare_restore_record(paths)? {
        protected.insert(anchor.bare_generation_id);
        if let Some(prev) = anchor.bare_previous_generation_id {
            protected.insert(prev);
        }
    }
    Ok(protected)
}

/// Build an immutable `runtime/generations/<gen_id>/Herdr MCP.app` archive from
/// a verified `.app` bundle without overwriting an existing generation in place.
pub(super) fn archive_app_bundle_generation(
    paths: &ServicePaths,
    generation_id: &str,
    verified_bundle_dir: &Path,
    verified: &VerifiedAppBundle,
    tx_id: &str,
    ops: &dyn AppTransactionOps,
) -> Result<PathBuf, String> {
    ensure_secure_dir(&paths.config_dir)?;
    ensure_secure_dir(&paths.runtime_root)?;
    ensure_secure_dir(&paths.generations_dir)?;

    let gen_dir = paths.generation_dir(generation_id);
    let gen_bundle = paths.generation_app_bundle(generation_id);
    let gen_exec_link = gen_dir.join(APP_EXECUTABLE_NAME);
    match fs::symlink_metadata(&gen_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "generation directory {} must be a real non-symlink directory",
                    gen_dir.display()
                ));
            }
            // Existing generations are immutable: verify integrity instead of overwriting.
            let existing_meta = read_app_bundle_metadata(paths, generation_id)?;
            if existing_meta.manifest_sha256 != verified.manifest_sha256
                || existing_meta.executable_sha256 != verified.executable_sha256
                || compare_requirements(
                    Some(&existing_meta.designated_requirement),
                    Some(&verified.identity.designated_requirement),
                ) != IdentityContinuity::Same
            {
                return Err(format!(
                    "immutable generation {generation_id} metadata does not match candidate bundle"
                ));
            }
            ops.verify_bundle(
                &gen_bundle,
                &verified.identity,
                Some(&verified.manifest_sha256),
                Some(&verified.executable_sha256),
            )?;
            let exec_meta = fs::symlink_metadata(&gen_exec_link).map_err(|error| {
                format!(
                    "archived generation executable entry {} missing: {error}",
                    gen_exec_link.display()
                )
            })?;
            if exec_meta.file_type().is_symlink() {
                let target = fs::read_link(&gen_exec_link).map_err(|error| {
                    format!(
                        "cannot inspect generation executable symlink {}: {error}",
                        gen_exec_link.display()
                    )
                })?;
                let expected = PathBuf::from(APP_BUNDLE_NAME)
                    .join("Contents")
                    .join("MacOS")
                    .join(APP_EXECUTABLE_NAME);
                if target != expected {
                    return Err(format!(
                        "generation executable symlink {} points outside archived app bundle",
                        gen_exec_link.display()
                    ));
                }
            }
            return Ok(gen_bundle);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect generation directory {}: {error}",
                gen_dir.display()
            ));
        }
    }

    let stage_gen_dir = paths
        .generations_dir
        .join(format!(".stage-{generation_id}-{tx_id}"));
    if fs::symlink_metadata(&stage_gen_dir).is_ok() {
        let _ = fs::remove_dir_all(&stage_gen_dir);
    }
    let stage_result = (|| -> Result<(), String> {
        ensure_secure_dir(&stage_gen_dir)?;
        let staged_bundle = stage_gen_dir.join(APP_BUNDLE_NAME);
        copy_app_bundle_dir(verified_bundle_dir, &staged_bundle)?;
        ops.verify_bundle(
            &staged_bundle,
            &verified.identity,
            Some(&verified.manifest_sha256),
            Some(&verified.executable_sha256),
        )?;
        let meta = metadata_from_verified(generation_id, verified);
        let mut meta_bytes = serde_json::to_vec_pretty(&meta)
            .map_err(|error| format!("cannot encode app bundle metadata: {error}"))?;
        meta_bytes.push(b'\n');
        atomic_write_fsynced(
            &stage_gen_dir.join(APP_BUNDLE_META_FILE),
            &meta_bytes,
            0o600,
        )?;
        let rel_exec = PathBuf::from(APP_BUNDLE_NAME)
            .join("Contents")
            .join("MacOS")
            .join(APP_EXECUTABLE_NAME);
        symlink(&rel_exec, stage_gen_dir.join(APP_EXECUTABLE_NAME)).map_err(|error| {
            format!("cannot create generation executable compatibility symlink: {error}")
        })?;
        fs::rename(&stage_gen_dir, &gen_dir).map_err(|error| {
            format!(
                "cannot publish immutable generation {}: {error}",
                gen_dir.display()
            )
        })?;
        sync_dir(&paths.generations_dir)?;
        Ok(())
    })();
    if stage_result.is_err() {
        let _ = fs::remove_dir_all(&stage_gen_dir);
    }
    stage_result?;
    Ok(gen_bundle)
}

pub(super) fn is_self_payload(paths: &ServicePaths, source_binary: &Path) -> bool {
    matches!(
        (
            fs::canonicalize(source_binary),
            fs::canonicalize(&paths.orchestrator_binary),
        ),
        (Ok(source), Ok(orchestrator)) if source == orchestrator
    )
}

/// Construct `~/Applications/.Herdr MCP.app.<tx>.new`, sign it with the pinned
/// local signing identity, and verify bundle integrity, DR, Bundle ID, Mach-O
/// architecture, and absence of `com.apple.quarantine`.
pub(super) fn stage_app_bundle_update(
    paths: &ServicePaths,
    source_binary: &Path,
    version: &str,
    ops: &dyn AppTransactionOps,
) -> Result<StagedHostAppUpdate, String> {
    stage_app_bundle_update_with_expected_sha256(paths, source_binary, None, version, ops)
}

pub(super) fn stage_app_bundle_update_with_expected_sha256(
    paths: &ServicePaths,
    source_binary: &Path,
    expected_payload_sha256: Option<&str>,
    version: &str,
    ops: &dyn AppTransactionOps,
) -> Result<StagedHostAppUpdate, String> {
    ensure_no_blocked_app_transaction(paths)?;
    ensure_applications_dir(paths)?;
    let expected_identity = ops.expected_identity(&paths.config_dir)?;
    let tx_id = new_app_tx_id()?;
    let staging_bundle_path = sibling_staging_path(paths, &tx_id);
    if fs::symlink_metadata(&staging_bundle_path).is_ok() {
        return Err(format!(
            "sibling staging bundle already exists: {}",
            staging_bundle_path.display()
        ));
    }

    let staged = (|| -> Result<(VerifiedAppBundle, String), String> {
        ops.checkpoint(AppTxFailurePoint::Staging)?;
        let unsigned = build_app_bundle(source_binary, &staging_bundle_path, version)?;
        let payload_sha256 = file_sha256(&unsigned)?;
        if let Some(expected) = expected_payload_sha256
            && !payload_sha256.eq_ignore_ascii_case(expected)
        {
            return Err(format!(
                "staged app payload sha256 mismatch against verified ledger digest (expected {expected}, got {payload_sha256})"
            ));
        }
        if let Some(verified) = first_grant::reuse(
            paths,
            &staging_bundle_path,
            &payload_sha256,
            version,
            &expected_identity,
            ops,
        )? {
            return Ok((verified, payload_sha256));
        }
        ops.checkpoint(AppTxFailurePoint::Sign)?;
        let verified = ops.sign_and_verify_bundle(
            &paths.config_dir,
            &staging_bundle_path,
            &expected_identity,
        )?;
        if compare_requirements(
            Some(&verified.identity.designated_requirement),
            Some(&expected_identity.designated_requirement),
        ) != IdentityContinuity::Same
        {
            return Err(
                "candidate app bundle signing identity does not match expected pinned identity"
                    .to_owned(),
            );
        }
        Ok((verified, payload_sha256))
    })();

    let (verified, payload_sha256) = match staged {
        Ok(verified) => verified,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_bundle_path);
            return Err(error);
        }
    };
    let generation_id = format!("rust-{}", &verified.manifest_sha256[..16]);
    let is_self_payload = is_self_payload(paths, source_binary);
    Ok(StagedHostAppUpdate {
        payload_sha256,
        version: version.into(),
        tx_id,
        staging_bundle_path,
        generation_id,
        verified,
        is_self_payload,
    })
}

fn verify_lease_matches(lease: &ServiceMutationLease, paths: &ServicePaths) -> Result<(), String> {
    let canonical =
        fs::canonicalize(&paths.config_dir).unwrap_or_else(|_| paths.config_dir.clone());
    if canonical != lease.config_dir() {
        return Err("service mutation lease does not match target config_dir".to_owned());
    }
    Ok(())
}

fn build_updated_app_plist(
    paths: &ServicePaths,
    existing: &ServiceDescriptor,
    generation_id: &str,
) -> Result<Vec<u8>, String> {
    let mut env = existing.env.clone();
    env.insert(
        "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
        generation_id.to_owned(),
    );
    env.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
    env.insert("HOME".to_owned(), paths.home.to_string_lossy().into_owned());
    env.insert(
        "HERDR_MCP_STATE_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "HERDR_MCP_CONFIG_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    env.insert("HERDR_MCP_HOST".to_owned(), "127.0.0.1".to_owned());
    env.insert("HERDR_MCP_PORT".to_owned(), paths.port.to_string());
    encode_service_plist_for_layout(paths, &env, ServiceLayout::SingleHostAppV1)
}

fn inspect_existing_stable_app_for_update(
    paths: &ServicePaths,
    existing: &ServiceDescriptor,
    previous_generation: &str,
) -> Result<Option<String>, String> {
    match existing.layout {
        Some(ServiceLayout::SingleHostAppV1) => {
            let meta = fs::symlink_metadata(&paths.stable_app_bundle).map_err(|error| {
                format!(
                    "stable app bundle {} missing for single_host_app_v1 update: {error}",
                    paths.stable_app_bundle.display()
                )
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("stable app bundle must be a real non-symlink directory".to_owned());
            }
            let old_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
            if let Some(marker) = read_app_layout_marker(paths)?
                && (marker.generation_id != previous_generation
                    || marker.manifest_sha256 != old_hash)
            {
                return Err(
                    "app-layout.json marker disagrees with active generation or stable app bundle"
                        .to_owned(),
                );
            }
            Ok(Some(old_hash))
        }
        Some(ServiceLayout::SingleHostV1) => {
            if fs::symlink_metadata(&paths.stable_app_bundle).is_ok() {
                return Err(format!(
                    "unexpected stable app bundle {} present under bare single_host_v1 layout",
                    paths.stable_app_bundle.display()
                ));
            }
            Ok(None)
        }
        _ => Err("host app update requires an existing single-host service".to_owned()),
    }
}

struct HealthWatchdogBackup {
    plist_bytes: Vec<u8>,
    was_loaded: bool,
}

struct UpdatePreflightState {
    existing_bytes: Vec<u8>,
    existing: ServiceDescriptor,
    previous_current: PathBuf,
    previous_generation: String,
    old_pid: u64,
    old_bundle_sha256: Option<String>,
    retire_health_watchdog: Option<HealthWatchdogBackup>,
    bare_binary_sha256: Option<String>,
    bare_previous_generation_id: Option<String>,
}

struct PreparedAppUpdate {
    verified: VerifiedAppBundle,
    new_plist: Vec<u8>,
    rollback_id: String,
    tx_id: String,
    recovery: AppTransactionRecoveryContext,
    server_backup: String,
    health_watchdog_backup: Option<String>,
    prepared_at: i64,
}

fn ensure_health_watchdog_absent(
    paths: &ServicePaths,
    ops: &dyn AppTransactionOps,
    context: &str,
) -> Result<(), String> {
    match ops.label_loaded_state(&paths.health_watchdog_label) {
        Some(true) => {
            let pid = ops.service_pid(&paths.health_watchdog_label);
            ops.stop_and_prove_exit(&paths.health_watchdog_label, pid)?;
        }
        Some(false) => {}
        None => {
            return Err(format!(
                "cannot determine launchd state for {} during {context}",
                paths.health_watchdog_label
            ));
        }
    }
    remove_regular_file(&paths.health_watchdog_plist)
}

fn restore_health_watchdog_from_snapshot(
    paths: &ServicePaths,
    snapshot_path: &Path,
    expected_sha256: &str,
    was_loaded: bool,
    ops: &dyn AppTransactionOps,
    context: &str,
) -> Result<(), String> {
    let hw_bytes = read_optional_bounded(snapshot_path, 256 * 1024)?
        .ok_or_else(|| format!("{} is missing", snapshot_path.display()))?;
    if sha256_bytes(&hw_bytes) != expected_sha256 {
        return Err(format!("{} sha256 mismatch", snapshot_path.display()));
    }
    if !health_watchdog_is_owned(Some(&hw_bytes), &paths.health_watchdog_label)? {
        return Err(format!(
            "{} is not owned by herdr-mcp",
            snapshot_path.display()
        ));
    }
    if read_optional_bounded(&paths.health_watchdog_plist, 256 * 1024)?.as_deref()
        != Some(hw_bytes.as_slice())
    {
        atomic_write_fsynced(&paths.health_watchdog_plist, &hw_bytes, 0o600)?;
    }
    if was_loaded {
        match ops.label_loaded_state(&paths.health_watchdog_label) {
            Some(false) => {
                ops.bootstrap(&paths.health_watchdog_plist, &paths.health_watchdog_label)?
            }
            Some(true) => {}
            None => {
                return Err(format!(
                    "cannot determine launchd state for {} during {context}",
                    paths.health_watchdog_label
                ));
            }
        }
    }
    Ok(())
}

fn verify_stable_app_absence_or_reject(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(format!(
            "stable app bundle {} still exists after pre-commit cleanup",
            path.display()
        )),
        Err(error) => Err(format!(
            "cannot inspect stable app bundle {}: {error}",
            path.display()
        )),
    }
}

fn restore_bundle_state_for_pre_commit(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
    ops: &dyn AppTransactionOps,
    was_in_progress: bool,
) -> Result<(), String> {
    let stable_meta = fs::symlink_metadata(&paths.stable_app_bundle);
    if let Ok(meta) = &stable_meta
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err("stable app bundle must be a real non-symlink directory".to_owned());
    }
    let stable_exists = match &stable_meta {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "cannot inspect stable app bundle {}: {error}",
                paths.stable_app_bundle.display()
            ));
        }
    };

    let expected_backup = sibling_backup_path(paths, &journal.transaction_id);
    if let Some(recorded_backup) = journal.app_bundle.backup_path.as_deref()
        && recorded_backup != expected_backup.to_string_lossy().as_ref()
    {
        return Err(format!(
            "journal backup_path {recorded_backup} does not match expected sibling backup"
        ));
    }
    let backup_meta = fs::symlink_metadata(&expected_backup);
    if let Ok(meta) = &backup_meta
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err("sibling backup app bundle must be a real non-symlink directory".to_owned());
    }
    let backup_exists = match &backup_meta {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "cannot inspect sibling backup {}: {error}",
                expected_backup.display()
            ));
        }
    };

    let expected_staging = sibling_staging_path(paths, &journal.transaction_id);
    if let Some(recorded_staging) = journal.app_bundle.staging_path.as_deref()
        && recorded_staging != expected_staging.to_string_lossy().as_ref()
    {
        return Err(format!(
            "journal staging_path {recorded_staging} does not match expected sibling staging"
        ));
    }
    let staging_exists = match fs::symlink_metadata(&expected_staging) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(
                    "sibling staging app bundle must be a real non-symlink directory".to_owned(),
                );
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!(
                "cannot inspect sibling staging {}: {error}",
                expected_staging.display()
            ));
        }
    };

    if was_in_progress {
        match journal.app_bundle.rename_stage {
            AppBundleRenameStage::Staged | AppBundleRenameStage::OldHostStopped => {
                if backup_exists {
                    return Err(format!(
                        "unexpected sibling backup {} present at stage {:?}",
                        expected_backup.display(),
                        journal.app_bundle.rename_stage
                    ));
                }
            }
            AppBundleRenameStage::PlistAndCurrentUpdated | AppBundleRenameStage::Bootstrapped => {
                if is_cross_layout_bare_restore(journal) {
                    if stable_exists {
                        return Err(format!(
                            "unexpected stable app bundle {} present during bare restore at stage {:?}",
                            paths.stable_app_bundle.display(),
                            journal.app_bundle.rename_stage
                        ));
                    }
                    if !backup_exists {
                        return Err(format!(
                            "sibling backup {} missing during bare restore at stage {:?}",
                            expected_backup.display(),
                            journal.app_bundle.rename_stage
                        ));
                    }
                } else {
                    if !stable_exists {
                        return Err(format!(
                            "stable app bundle {} missing at stage {:?}",
                            paths.stable_app_bundle.display(),
                            journal.app_bundle.rename_stage
                        ));
                    }
                    if journal.app_bundle.old_bundle_sha256.is_some() && !backup_exists {
                        return Err(format!(
                            "sibling backup {} missing at stage {:?}",
                            expected_backup.display(),
                            journal.app_bundle.rename_stage
                        ));
                    }
                }
            }
            AppBundleRenameStage::OldMovedToBackup
            | AppBundleRenameStage::NewMovedToStable
            | AppBundleRenameStage::Committed
            | AppBundleRenameStage::RestoredOld => {}
        }
    }

    match journal.app_bundle.old_bundle_sha256.as_deref() {
        Some(expected_old_hash) => {
            if stable_exists && !backup_exists {
                let stable_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
                if stable_hash != expected_old_hash {
                    return Err(
                        "stable app bundle manifest hash does not match previous generation"
                            .to_owned(),
                    );
                }
            } else if stable_exists && backup_exists {
                let stable_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
                if stable_hash != journal.app_bundle.new_bundle_sha256 {
                    return Err(
                        "stable app bundle hash matches neither old nor candidate generation"
                            .to_owned(),
                    );
                }
                let backup_hash = bundle_manifest_sha256(&expected_backup)?;
                if backup_hash != expected_old_hash {
                    return Err(
                        "backup app bundle manifest hash does not match previous generation"
                            .to_owned(),
                    );
                }
                if staging_exists {
                    return Err(format!(
                        "ambiguous bundle state: stable, backup, and staging {} all exist",
                        expected_staging.display()
                    ));
                }
                ops.rename_path(&paths.stable_app_bundle, &expected_staging)?;
                sync_dir(&paths.applications_dir)?;
                ops.rename_path(&expected_backup, &paths.stable_app_bundle)?;
                sync_dir(&paths.applications_dir)?;
            } else if !stable_exists && backup_exists {
                let backup_hash = bundle_manifest_sha256(&expected_backup)?;
                if backup_hash != expected_old_hash {
                    return Err(
                        "backup app bundle manifest hash does not match previous generation"
                            .to_owned(),
                    );
                }
                ops.rename_path(&expected_backup, &paths.stable_app_bundle)?;
                sync_dir(&paths.applications_dir)?;
            } else {
                return Err(
                    "neither stable app bundle nor sibling backup exists to restore old generation"
                        .to_owned(),
                );
            }

            let restored_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
            if restored_hash != expected_old_hash {
                return Err(
                    "restored stable app bundle manifest hash does not match previous generation"
                        .to_owned(),
                );
            }
        }
        None => {
            if backup_exists {
                return Err(format!(
                    "unexpected backup bundle {} present when prior layout had no stable app",
                    expected_backup.display()
                ));
            }
            if stable_exists {
                let stable_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
                if stable_hash != journal.app_bundle.new_bundle_sha256 {
                    return Err(
                        "stable app bundle present under prior bare layout does not match candidate"
                            .to_owned(),
                    );
                }
                if !staging_exists {
                    ops.rename_path(&paths.stable_app_bundle, &expected_staging)?;
                } else {
                    fs::remove_dir_all(&paths.stable_app_bundle).map_err(|error| {
                        format!(
                            "cannot remove uncommitted stable app {}: {error}",
                            paths.stable_app_bundle.display()
                        )
                    })?;
                }
                sync_dir(&paths.applications_dir)?;
            }
            verify_stable_app_absence_or_reject(&paths.stable_app_bundle)?;
        }
    }
    Ok(())
}

fn recover_pre_commit_from_journal(
    paths: &ServicePaths,
    journal: &mut AppTransactionJournal,
    ops: &dyn AppTransactionOps,
    reason: &str,
    self_host_running_old: bool,
    ledger_fence: Option<&ContinuousLedgerFence>,
) -> Result<AppTxRecoveryOutcome, String> {
    if journal.cutover_committed
        || journal.app_bundle.rename_stage == AppBundleRenameStage::Committed
    {
        return Err("refusing pre-commit recovery on committed app transaction".to_owned());
    }
    let was_in_progress = journal.state != AppTransactionState::RollingBack;
    journal.state = AppTransactionState::RollingBack;
    journal.updated_at_ms = now_ms_u64();
    journal.detail = Some(format!("pre-commit recovery started: {reason}"));
    journal.next_step = None;
    if let Err(write_error) = write_app_transaction_journal(paths, journal) {
        return Err(format_recovery_blocked_error(
            "recovery_failed",
            Some(&journal.transaction_id),
            Some(journal.app_bundle.rename_stage),
            &format!("{reason}; cannot persist RollingBack journal: {write_error}"),
            RECOVERY_FAILED_NEXT_STEP,
        ));
    }

    let recovery_result = (|| -> Result<Option<String>, String> {
        ensure_applications_dir(paths)?;
        if journal.app_bundle.app_path != paths.stable_app_bundle.to_string_lossy().as_ref() {
            return Err(format!(
                "journal app_path {} does not match expected {}",
                journal.app_bundle.app_path,
                paths.stable_app_bundle.display()
            ));
        }
        let recovery = journal
            .recovery
            .as_ref()
            .ok_or_else(|| "app transaction journal missing durable recovery context".to_owned())?
            .clone();
        let snapshot_dir =
            resolve_tx_snapshot_dir(paths, &journal.transaction_id, &recovery.snapshot_dir)?;

        let old_plist_bytes =
            read_optional_bounded(&snapshot_dir.join("plist.bak"), 256 * 1024)?
                .ok_or_else(|| "app transaction snapshot plist.bak is missing".to_owned())?;
        if sha256_bytes(&old_plist_bytes) != recovery.plist_snapshot_sha256 {
            return Err("app transaction snapshot plist.bak sha256 mismatch".to_owned());
        }
        let old_generation_id = journal
            .app_bundle
            .old_generation_id
            .as_deref()
            .ok_or_else(|| "journal missing old_generation_id".to_owned())?;

        let old_marker_bytes = match recovery.marker_snapshot_sha256.as_deref() {
            Some(expected_marker_sha) => {
                let bytes = read_optional_bounded(
                    &snapshot_dir.join("app-layout.json.bak"),
                    MAX_APP_JSON_BYTES,
                )?
                .ok_or_else(|| "snapshot app-layout.json.bak is missing".to_owned())?;
                if sha256_bytes(&bytes) != expected_marker_sha {
                    return Err("snapshot app-layout.json.bak sha256 mismatch".to_owned());
                }
                Some(bytes)
            }
            None => None,
        };

        let previous_current = PathBuf::from(&recovery.previous_current_target);
        if !is_owned_generation_target(&previous_current)
            || generation_id_from_target(&previous_current) != Some(old_generation_id)
        {
            return Err(
                "snapshot previous_current_target is invalid for old_generation_id".to_owned(),
            );
        }

        // Byte-level restore of state.db (+ sidecars) is permitted ONLY when the
        // snapshot was captured under a proven continuous writer fence that is
        // still held through restore completion. Otherwise restore program and
        // config only and never overwrite or delete the business database.
        let should_restore_ledger = match ledger_fence {
            Some(fence) => {
                if !recovery.ledger_restore_proven
                    || !fence.matches(&journal.transaction_id, &paths.config_dir)
                    || recovery.ledger_files.is_empty()
                {
                    return Err(
                        "continuous writer fence does not match transaction or snapshot was not taken under fence"
                            .to_owned(),
                    );
                }
                let _ = validate_ledger_snapshot_metas(&snapshot_dir, &recovery.ledger_files)?;
                true
            }
            None => false,
        };

        if !self_host_running_old {
            match ops.label_loaded_state(&paths.service_label) {
                Some(true) => {
                    let pid = ops.service_pid(&paths.service_label);
                    ops.stop_and_prove_exit(&paths.service_label, pid)?;
                }
                Some(false) => {}
                None => {
                    return Err(format!(
                        "cannot determine launchd state for {} during pre-commit recovery",
                        paths.service_label
                    ));
                }
            }
        }
        if journal.kind == AppTransactionKind::Rollback
            && recovery.rollback_restore_health_watchdog_sha256.is_some()
        {
            ensure_health_watchdog_absent(paths, ops, "rollback pre-commit recovery")?;
        }

        restore_bundle_state_for_pre_commit(paths, journal, ops, was_in_progress)?;
        // Validate old_descriptor after bundle restoration because `describe_service`
        // requires the stable app bundle to exist on disk for `SingleHostAppV1`.
        let old_descriptor = describe_service(Some(&old_plist_bytes), paths)?;
        if old_descriptor.kind != ServiceKind::Rust
            || old_descriptor.layout.map(ServiceLayout::as_str)
                != Some(journal.from_layout.as_str())
        {
            return Err("snapshot plist.bak layout disagrees with journal from_layout".to_owned());
        }
        if old_descriptor
            .env
            .get("HERDR_MCP_RUNTIME_GENERATION")
            .map(String::as_str)
            != Some(old_generation_id)
        {
            return Err(
                "snapshot plist.bak generation disagrees with old_generation_id".to_owned(),
            );
        }
        atomic_write_fsynced(&paths.plist, &old_plist_bytes, 0o600)?;
        restore_current(paths, Some(&previous_current))?;
        restore_app_layout_marker_bytes(paths, old_marker_bytes.as_deref())?;
        if should_restore_ledger {
            restore_state_ledger_from_snapshot(paths, &snapshot_dir, &recovery.ledger_files)?;
        }

        if recovery.previous_was_loaded && !self_host_running_old {
            ops.bootstrap(&paths.plist, &paths.service_label)?;
            ops.verify_running_host(
                &old_descriptor,
                paths.port,
                &paths.service_label,
                old_generation_id,
            )?;
        }
        if journal.kind == AppTransactionKind::Update
            && let Some(expected_hw_sha) = recovery.health_watchdog_snapshot_sha256.as_deref()
        {
            restore_health_watchdog_from_snapshot(
                paths,
                &snapshot_dir.join("health-watchdog.plist.bak"),
                expected_hw_sha,
                recovery.health_watchdog_was_loaded,
                ops,
                "pre-commit recovery",
            )?;
        }

        Ok(Some(old_generation_id.to_owned()))
    })();

    match recovery_result {
        Ok(restored_generation) => {
            journal.app_bundle.rename_stage = AppBundleRenameStage::RestoredOld;
            journal.state = AppTransactionState::RolledBack;
            journal.next_step = None;
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!("restored previous layout after: {reason}"));
            persist_terminal_journal(paths, journal, ops)?;
            reap_terminal_artifacts(paths, journal, ops)?;
            Ok(AppTxRecoveryOutcome::RestoredOld {
                transaction_id: journal.transaction_id.clone(),
                restored_generation,
            })
        }
        Err(recovery_error) => {
            journal.state = AppTransactionState::RecoveryFailed;
            journal.next_step = Some(RECOVERY_FAILED_NEXT_STEP.to_owned());
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!(
                "pre-commit recovery failed after ({reason}): {recovery_error}"
            ));
            let persist_note = match write_app_transaction_journal(paths, journal) {
                Ok(()) => String::new(),
                Err(write_err) => {
                    format!("; failed to persist RecoveryFailed journal: {write_err}")
                }
            };
            Err(format_recovery_blocked_error(
                "recovery_failed",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                &format!("{reason}; recovery failed: {recovery_error}{persist_note}"),
                RECOVERY_FAILED_NEXT_STEP,
            ))
        }
    }
}

fn recover_post_commit_forward(
    paths: &ServicePaths,
    journal: &mut AppTransactionJournal,
    ops: &dyn AppTransactionOps,
    self_host_pid: Option<u64>,
) -> Result<AppTxRecoveryOutcome, String> {
    if !journal.cutover_committed {
        return Err(
            "refusing post-commit forward recovery on uncommitted app transaction".to_owned(),
        );
    }
    if is_cross_layout_bare_restore(journal) {
        return recover_post_commit_bare_restore_forward(paths, journal, ops, self_host_pid);
    }
    let finish_result = (|| -> Result<(), String> {
        ensure_applications_dir(paths)?;
        let recovery = journal
            .recovery
            .as_ref()
            .ok_or_else(|| "committed app transaction journal missing recovery context".to_owned())?
            .clone();
        let snapshot_dir =
            resolve_tx_snapshot_dir(paths, &journal.transaction_id, &recovery.snapshot_dir)?;
        let new_generation_id = journal.app_bundle.new_generation_id.clone();

        let expected_identity = ops.expected_identity(&paths.config_dir)?;
        if compare_requirements(
            Some(&expected_identity.designated_requirement),
            Some(&journal.app_bundle.signing_designated_requirement),
        ) != IdentityContinuity::Same
        {
            return Err(
                "configured signing identity disagrees with committed transaction identity"
                    .to_owned(),
            );
        }

        let verified_stable = ops.verify_bundle(
            &paths.stable_app_bundle,
            &expected_identity,
            Some(&journal.app_bundle.new_bundle_sha256),
            Some(&recovery.new_executable_sha256),
        )?;

        let archived_gen_dir = paths.generation_dir(&new_generation_id);
        let gen_meta = fs::symlink_metadata(&archived_gen_dir).map_err(|error| {
            format!(
                "committed generation archive {} missing: {error}",
                archived_gen_dir.display()
            )
        })?;
        if gen_meta.file_type().is_symlink() || !gen_meta.is_dir() {
            return Err("committed generation archive must be a real directory".to_owned());
        }

        // Verify live-ledger commit ownership for this exact transaction before
        // touching plist, runtime/current, or app-layout.json.
        crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
            require_tx_commit_ownership_in(tx, journal)
        })?;

        let plist_valid = read_optional_bounded(&paths.plist, 256 * 1024)?
            .and_then(|bytes| {
                describe_service(Some(&bytes), paths)
                    .ok()
                    .map(|d| (bytes, d))
            })
            .filter(|(_, d)| {
                d.kind == ServiceKind::Rust
                    && d.layout == Some(ServiceLayout::SingleHostAppV1)
                    && d.env
                        .get("HERDR_MCP_RUNTIME_GENERATION")
                        .map(String::as_str)
                        == Some(new_generation_id.as_str())
            });
        let (_, new_descriptor) = match plist_valid {
            Some(valid) => valid,
            None => {
                let new_plist_sha =
                    recovery
                        .new_plist_snapshot_sha256
                        .as_deref()
                        .ok_or_else(|| {
                            "committed transaction missing new_plist_snapshot_sha256".to_owned()
                        })?;
                let new_plist_bytes =
                    read_optional_bounded(&snapshot_dir.join("new-plist.bak"), 256 * 1024)?
                        .ok_or_else(|| "snapshot new-plist.bak is missing".to_owned())?;
                if sha256_bytes(&new_plist_bytes) != new_plist_sha {
                    return Err("snapshot new-plist.bak sha256 mismatch".to_owned());
                }
                let descriptor = describe_service(Some(&new_plist_bytes), paths)?;
                if descriptor.kind != ServiceKind::Rust
                    || descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
                    || descriptor
                        .env
                        .get("HERDR_MCP_RUNTIME_GENERATION")
                        .map(String::as_str)
                        != Some(new_generation_id.as_str())
                {
                    return Err(
                        "snapshot new-plist.bak failed single_host_app_v1 validation".to_owned(),
                    );
                }
                atomic_write_fsynced(&paths.plist, &new_plist_bytes, 0o600)?;
                (new_plist_bytes, descriptor)
            }
        };

        let expected_target = PathBuf::from("generations").join(&new_generation_id);
        if current_target(paths)?.as_ref() != Some(&expected_target) {
            switch_current_generation_id(paths, &new_generation_id)?;
        }

        let marker_ok = read_app_layout_marker(paths)?.is_some_and(|marker| {
            marker.generation_id == new_generation_id
                && marker.manifest_sha256 == journal.app_bundle.new_bundle_sha256
        });
        if !marker_ok {
            let marker = layout_marker_from_verified(paths, &new_generation_id, &verified_stable);
            write_app_layout_marker(paths, &marker)?;
        }

        let restore_hw_sha = if journal.kind == AppTransactionKind::Rollback {
            recovery.rollback_restore_health_watchdog_sha256.as_deref()
        } else {
            None
        };
        if restore_hw_sha.is_some() {
            ops.verify_non_health_watchdog_sidecars_absent(paths)?;
        } else {
            ops.verify_single_owner_sidecars_absent(paths)?;
        }
        if let Some(self_pid) = self_host_pid {
            journal.app_bundle.new_owner_pid = Some(self_pid);
        } else if recovery.new_was_loaded {
            match ops.label_loaded_state(&paths.service_label) {
                Some(false) => {
                    ops.bootstrap(&paths.plist, &paths.service_label)?;
                }
                Some(true) => {}
                None => {
                    return Err(format!(
                        "cannot determine launchd state for {} during forward recovery",
                        paths.service_label
                    ));
                }
            }
            let pid = ops.verify_running_host(
                &new_descriptor,
                paths.port,
                &paths.service_label,
                &new_generation_id,
            )?;
            journal.app_bundle.new_owner_pid = Some(pid);
        }
        if let Some(expected_hw_sha) = restore_hw_sha {
            restore_health_watchdog_from_snapshot(
                paths,
                &snapshot_dir.join("rollback-health-watchdog.plist.bak"),
                expected_hw_sha,
                recovery.rollback_restore_health_watchdog_loaded,
                ops,
                "rollback forward recovery",
            )?;
        }

        Ok(())
    })();

    match finish_result {
        Ok(()) => {
            if journal.kind == AppTransactionKind::Update
                && journal.from_layout == ServiceLayout::SingleHostV1.as_str()
            {
                materialize_pre_app_bare_restore_anchor(paths, journal)?;
            }
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
            journal.state = AppTransactionState::Committed;
            journal.next_step = None;
            journal.updated_at_ms = now_ms_u64();
            journal.detail =
                Some("post-commit app bundle transaction completed forward".to_owned());
            persist_terminal_journal(paths, journal, ops)?;
            reap_terminal_artifacts(paths, journal, ops)?;
            if journal.kind == AppTransactionKind::Update {
                let _ = prune_obsolete_generations(paths);
            }
            Ok(AppTxRecoveryOutcome::CompletedForward {
                transaction_id: journal.transaction_id.clone(),
                active_generation: journal.app_bundle.new_generation_id.clone(),
            })
        }
        Err(error) => {
            journal.state = AppTransactionState::RecoveryFailed;
            journal.next_step = Some(RECOVERY_FAILED_NEXT_STEP.to_owned());
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!("post-commit forward recovery failed: {error}"));
            let persist_note = match write_app_transaction_journal(paths, journal) {
                Ok(()) => String::new(),
                Err(write_err) => {
                    format!("; failed to persist RecoveryFailed journal: {write_err}")
                }
            };
            Err(format_recovery_blocked_error(
                "recovery_failed",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                &format!("{error}{persist_note}"),
                RECOVERY_FAILED_NEXT_STEP,
            ))
        }
    }
}

fn recover_post_commit_bare_restore_forward(
    paths: &ServicePaths,
    journal: &mut AppTransactionJournal,
    ops: &dyn AppTransactionOps,
    self_host_pid: Option<u64>,
) -> Result<AppTxRecoveryOutcome, String> {
    let finish_result = (|| -> Result<(), String> {
        ensure_applications_dir(paths)?;
        let recovery = journal
            .recovery
            .as_ref()
            .ok_or_else(|| "committed bare restore journal missing recovery context".to_owned())?
            .clone();
        let snapshot_dir =
            resolve_tx_snapshot_dir(paths, &journal.transaction_id, &recovery.snapshot_dir)?;
        let bare_generation_id = journal.app_bundle.new_generation_id.clone();

        verify_stable_app_absence_or_reject(&paths.stable_app_bundle)?;
        let (_, installed_sha) = inspect_installed_generation_binary(paths, &bare_generation_id)?
            .ok_or_else(|| {
            format!("committed bare generation binary for {bare_generation_id} is missing")
        })?;
        if !installed_sha.eq_ignore_ascii_case(&recovery.new_executable_sha256) {
            return Err("committed bare generation binary sha256 mismatch".to_owned());
        }

        crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
            require_tx_commit_ownership_in(tx, journal)
        })?;

        let plist_valid = read_optional_bounded(&paths.plist, 256 * 1024)?
            .and_then(|bytes| {
                describe_service(Some(&bytes), paths)
                    .ok()
                    .map(|d| (bytes, d))
            })
            .filter(|(_, d)| {
                d.kind == ServiceKind::Rust
                    && d.layout == Some(ServiceLayout::SingleHostV1)
                    && d.env
                        .get("HERDR_MCP_RUNTIME_GENERATION")
                        .map(String::as_str)
                        == Some(bare_generation_id.as_str())
            });
        let (_, new_descriptor) = match plist_valid {
            Some(valid) => valid,
            None => {
                let new_plist_sha =
                    recovery
                        .new_plist_snapshot_sha256
                        .as_deref()
                        .ok_or_else(|| {
                            "committed bare restore missing new_plist_snapshot_sha256".to_owned()
                        })?;
                let new_plist_bytes =
                    read_optional_bounded(&snapshot_dir.join("new-plist.bak"), 256 * 1024)?
                        .ok_or_else(|| "snapshot new-plist.bak is missing".to_owned())?;
                if sha256_bytes(&new_plist_bytes) != new_plist_sha {
                    return Err("snapshot new-plist.bak sha256 mismatch".to_owned());
                }
                let descriptor = describe_service(Some(&new_plist_bytes), paths)?;
                if descriptor.kind != ServiceKind::Rust
                    || descriptor.layout != Some(ServiceLayout::SingleHostV1)
                    || descriptor
                        .env
                        .get("HERDR_MCP_RUNTIME_GENERATION")
                        .map(String::as_str)
                        != Some(bare_generation_id.as_str())
                {
                    return Err(
                        "snapshot new-plist.bak failed single_host_v1 validation".to_owned()
                    );
                }
                atomic_write_fsynced(&paths.plist, &new_plist_bytes, 0o600)?;
                (new_plist_bytes, descriptor)
            }
        };

        let expected_target = PathBuf::from("generations").join(&bare_generation_id);
        if current_target(paths)?.as_ref() != Some(&expected_target) {
            switch_current_generation_id(paths, &bare_generation_id)?;
        }
        restore_app_layout_marker_bytes(paths, None)?;

        let restore_hw_sha = recovery.rollback_restore_health_watchdog_sha256.as_deref();
        if restore_hw_sha.is_some() {
            ops.verify_non_health_watchdog_sidecars_absent(paths)?;
        } else {
            ops.verify_single_owner_sidecars_absent(paths)?;
        }
        if let Some(self_pid) = self_host_pid {
            journal.app_bundle.new_owner_pid = Some(self_pid);
        } else if recovery.new_was_loaded {
            match ops.label_loaded_state(&paths.service_label) {
                Some(false) => {
                    ops.bootstrap(&paths.plist, &paths.service_label)?;
                }
                Some(true) => {}
                None => {
                    return Err(format!(
                        "cannot determine launchd state for {} during bare restore forward recovery",
                        paths.service_label
                    ));
                }
            }
            let pid = ops.verify_running_host(
                &new_descriptor,
                paths.port,
                &paths.service_label,
                &bare_generation_id,
            )?;
            journal.app_bundle.new_owner_pid = Some(pid);
        }
        if let Some(expected_hw_sha) = restore_hw_sha {
            restore_health_watchdog_from_snapshot(
                paths,
                &snapshot_dir.join("rollback-health-watchdog.plist.bak"),
                expected_hw_sha,
                recovery.rollback_restore_health_watchdog_loaded,
                ops,
                "bare restore forward recovery",
            )?;
        }
        Ok(())
    })();

    match finish_result {
        Ok(()) => {
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
            journal.state = AppTransactionState::Committed;
            journal.next_step = None;
            journal.updated_at_ms = now_ms_u64();
            journal.detail =
                Some("post-commit cross-layout bare restore completed forward".to_owned());
            persist_terminal_journal(paths, journal, ops)?;
            reap_terminal_artifacts(paths, journal, ops)?;
            Ok(AppTxRecoveryOutcome::CompletedForward {
                transaction_id: journal.transaction_id.clone(),
                active_generation: journal.app_bundle.new_generation_id.clone(),
            })
        }
        Err(error) => {
            journal.state = AppTransactionState::RecoveryFailed;
            journal.next_step = Some(RECOVERY_FAILED_NEXT_STEP.to_owned());
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!(
                "post-commit bare restore forward recovery failed: {error}"
            ));
            let persist_note = match write_app_transaction_journal(paths, journal) {
                Ok(()) => String::new(),
                Err(write_err) => {
                    format!("; failed to persist RecoveryFailed journal: {write_err}")
                }
            };
            Err(format_recovery_blocked_error(
                "recovery_failed",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                &format!("{error}{persist_note}"),
                RECOVERY_FAILED_NEXT_STEP,
            ))
        }
    }
}

/// Recover any unfinished app transaction on the next service mutation while
/// holding the exclusive `ServiceMutationLease`.
pub(super) fn recover_unfinished_app_transaction_if_needed(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    ops: &dyn AppTransactionOps,
) -> Result<AppTxRecoveryOutcome, String> {
    verify_lease_matches(lease, paths)?;
    let Some(mut journal) = read_active_app_transaction(paths).map_err(|error| {
        format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )
    })?
    else {
        return Ok(AppTxRecoveryOutcome::Clean);
    };

    // If the DB commit succeeded at Bootstrapped right before the coordinator
    // could flip `cutover_committed` in the journal, treat the DB generation +
    // rollback row as authoritative and finish forward instead of rewinding.
    if uncommitted_replay(&journal) {
        if db_proves_bootstrapped_commit(&paths.config_dir, &journal)
            .map_err(|error| commit_proof_read_error(&journal, &error))?
        {
            journal.cutover_committed = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
            return recover_post_commit_forward(paths, &mut journal, ops, None);
        }
        // A newly acquired coordinator lease proves nothing about writes since the
        // former coordinator exited. Never restore detached legacy SQLite files here.
        return Err(orphan_blocked(&journal));
    }

    match journal.state {
        AppTransactionState::Committed if journal.cutover_committed => {
            reap_terminal_artifacts(paths, &journal, ops)?;
            Ok(AppTxRecoveryOutcome::Clean)
        }
        AppTransactionState::RolledBack if !journal.cutover_committed => {
            reap_terminal_artifacts(paths, &journal, ops)?;
            Ok(AppTxRecoveryOutcome::Clean)
        }
        AppTransactionState::Committed | AppTransactionState::RolledBack => {
            Err(format_recovery_blocked_error(
                "journal_corrupt",
                Some(&journal.transaction_id),
                Some(journal.app_bundle.rename_stage),
                "contradictory terminal state and cutover_committed flag",
                RECOVERY_FAILED_NEXT_STEP,
            ))
        }
        AppTransactionState::RecoveryFailed => Err(format_recovery_blocked_error(
            "recovery_failed",
            Some(&journal.transaction_id),
            Some(journal.app_bundle.rename_stage),
            journal.detail.as_deref().unwrap_or("prior recovery failed"),
            journal
                .next_step
                .as_deref()
                .unwrap_or(RECOVERY_FAILED_NEXT_STEP),
        )),
        AppTransactionState::Staged
        | AppTransactionState::InProgress
        | AppTransactionState::RollingBack => {
            recover_post_commit_forward(paths, &mut journal, ops, None)
        }
    }
}

fn decide_host_start_after_lease_failure(
    paths: &ServicePaths,
    ops: &dyn AppTransactionOps,
    self_pid: u64,
    self_env_generation: Option<&str>,
    acquire_error: String,
) -> Result<HostStartRecoveryAction, String> {
    let fresh_snapshot = read_active_app_transaction_snapshot(paths).map_err(|error| {
        format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )
    })?;
    let fresh_expected_pid = ops.service_pid(&paths.service_label);
    match evaluate_host_tx_admission(
        fresh_snapshot.as_ref(),
        &paths.config_dir,
        self_pid,
        self_env_generation,
        fresh_expected_pid,
        HostAdmissionContext::AfterLeaseFailure,
    ) {
        HostTxAdmission::AdmitTerminalCommitted | HostTxAdmission::AdmitOldHost => {
            Ok(HostStartRecoveryAction::Proceed)
        }
        HostTxAdmission::AdmitCommitted => {
            if fresh_snapshot
                .as_ref()
                .is_some_and(|s| s.journal.state == AppTransactionState::Committed)
                || an_existing_mutator_holds_lock(&paths.config_dir)
            {
                Ok(HostStartRecoveryAction::Proceed)
            } else {
                Err(acquire_error)
            }
        }
        HostTxAdmission::PrecommitHealthOnly {
            transaction_id,
            generation_id,
        } => Ok(HostStartRecoveryAction::PrecommitHealthOnly {
            transaction_id,
            generation_id,
            config_dir: paths.config_dir.clone(),
        }),
        HostTxAdmission::Refuse(error) => Err(error),
        HostTxAdmission::NoActiveTransaction | HostTxAdmission::NeedsPostCommitRecovery => {
            Err(acquire_error)
        }
    }
}

/// Recover any unfinished app transaction during `host run` startup.
pub(super) fn recover_app_transaction_on_host_start_in(
    paths: &ServicePaths,
    ops: &dyn AppTransactionOps,
    self_pid: u64,
    self_env_generation: Option<&str>,
) -> Result<HostStartRecoveryAction, String> {
    let snapshot = read_active_app_transaction_snapshot(paths).map_err(|error| {
        format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )
    })?;

    let expected_pid = snapshot
        .as_ref()
        .and_then(|_| ops.service_pid(&paths.service_label));
    match evaluate_host_tx_admission(
        snapshot.as_ref(),
        &paths.config_dir,
        self_pid,
        self_env_generation,
        expected_pid,
        HostAdmissionContext::Preflight,
    ) {
        HostTxAdmission::NoActiveTransaction
        | HostTxAdmission::AdmitOldHost
        | HostTxAdmission::AdmitTerminalCommitted => {
            return Ok(HostStartRecoveryAction::Proceed);
        }
        HostTxAdmission::AdmitCommitted => {
            if snapshot
                .as_ref()
                .is_some_and(|s| s.journal.state == AppTransactionState::Committed)
                || an_existing_mutator_holds_lock(&paths.config_dir)
            {
                return Ok(HostStartRecoveryAction::Proceed);
            }
        }
        HostTxAdmission::PrecommitHealthOnly {
            transaction_id,
            generation_id,
        } => {
            return Ok(HostStartRecoveryAction::PrecommitHealthOnly {
                transaction_id,
                generation_id,
                config_dir: paths.config_dir.clone(),
            });
        }
        HostTxAdmission::Refuse(error) => return Err(error),
        HostTxAdmission::NeedsPostCommitRecovery => {}
    }

    let lease = match ServiceMutationLease::acquire(&paths.config_dir) {
        Ok(lease) => lease,
        Err(acquire_error) => {
            return decide_host_start_after_lease_failure(
                paths,
                ops,
                self_pid,
                self_env_generation,
                acquire_error,
            );
        }
    };

    let fresh_snapshot = read_active_app_transaction_snapshot(paths).map_err(|error| {
        format_recovery_blocked_error(
            "journal_corrupt",
            None,
            None,
            &error,
            RECOVERY_FAILED_NEXT_STEP,
        )
    })?;
    let fresh_expected_pid = ops.service_pid(&paths.service_label);
    match evaluate_host_tx_admission(
        fresh_snapshot.as_ref(),
        &paths.config_dir,
        self_pid,
        self_env_generation,
        fresh_expected_pid,
        HostAdmissionContext::UnderOwnLease,
    ) {
        HostTxAdmission::NoActiveTransaction
        | HostTxAdmission::AdmitTerminalCommitted
        | HostTxAdmission::AdmitOldHost => {
            drop(lease);
            return Ok(HostStartRecoveryAction::Proceed);
        }
        HostTxAdmission::AdmitCommitted => {
            if fresh_snapshot
                .as_ref()
                .is_some_and(|s| s.journal.state == AppTransactionState::Committed)
            {
                drop(lease);
                return Ok(HostStartRecoveryAction::Proceed);
            }
        }
        HostTxAdmission::PrecommitHealthOnly {
            transaction_id,
            generation_id,
        } => {
            drop(lease);
            return Ok(HostStartRecoveryAction::PrecommitHealthOnly {
                transaction_id,
                generation_id,
                config_dir: paths.config_dir.clone(),
            });
        }
        HostTxAdmission::Refuse(error) => {
            drop(lease);
            return Err(error);
        }
        HostTxAdmission::NeedsPostCommitRecovery => {}
    }
    let mut journal = fresh_snapshot
        .expect("NeedsPostCommitRecovery requires active transaction snapshot")
        .journal;

    if uncommitted_replay(&journal) {
        if db_proves_bootstrapped_commit(&paths.config_dir, &journal)
            .map_err(|error| commit_proof_read_error(&journal, &error))?
        {
            journal.cutover_committed = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        } else {
            drop(lease);
            return Err(orphan_blocked(&journal));
        }
    }

    let running_as_launchd_owner = fresh_expected_pid == Some(self_pid);
    if running_as_launchd_owner {
        if self_env_generation == Some(journal.app_bundle.new_generation_id.as_str()) {
            let _ = recover_post_commit_forward(paths, &mut journal, ops, Some(self_pid))?;
            drop(lease);
            return Ok(HostStartRecoveryAction::Proceed);
        }
        let next_step = "run 'herdr-mcp service restart' from an independent terminal to reload the committed generation";
        journal.next_step = Some(next_step.to_owned());
        journal.updated_at_ms = now_ms_u64();
        let _ = write_app_transaction_journal(paths, &journal);
        drop(lease);
        return Err(format_recovery_blocked_error(
            "recovery_reload_required",
            Some(&journal.transaction_id),
            Some(journal.app_bundle.rename_stage),
            "launchd host started with stale generation after committed cutover",
            next_step,
        ));
    }
    let _ = recover_post_commit_forward(paths, &mut journal, ops, None)?;
    drop(lease);
    // This process is not the launchd service PID, so forward recovery may finish a
    // transaction whose new host was never loaded (`recovery.new_was_loaded == false`).
    // Launchd is then the only authority on whether another owner already serves the
    // recovered generation. Only a confirmed absent label proves nobody took over;
    // an unknown label state is not evidence of absence, so the host must not start a
    // second business owner and hands off instead.
    Ok(match ops.label_loaded_state(&paths.service_label) {
        Some(false) => HostStartRecoveryAction::Proceed,
        Some(true) | None => HostStartRecoveryAction::HandedOffToService,
    })
}

/// Commit a staged, signed `StagedHostAppUpdate` into `~/Applications/Herdr MCP.app`
/// with stop-and-exit proof, sibling atomic renames, plist/`runtime/current` sync,
/// post-start health/generation/signature/single-owner verification, and deferred GC.
pub(super) fn commit_staged_app_bundle_update(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    staged: StagedHostAppUpdate,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    commit_staged_app_bundle_update_with_metadata(
        paths,
        lease,
        staged,
        None,
        &crate::qualification::generation_trigger("service_install"),
        ops,
    )
}

pub(super) fn commit_staged_app_bundle_update_with_metadata(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    staged: StagedHostAppUpdate,
    expected_source_commit: Option<&str>,
    trigger: &str,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    if let Err(error) = verify_lease_matches(lease, paths)
        .and_then(|()| recover_unfinished_app_transaction_if_needed(paths, lease, ops).map(|_| ()))
    {
        let staging = staged.staging_bundle_path.clone();
        staged.cleanup();
        let _ = fs::remove_dir_all(staging);
        return Err(error);
    }

    let preflight = (|| -> Result<UpdatePreflightState, String> {
        let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?
            .ok_or_else(|| "single-host service plist is missing".to_owned())?;
        let existing = describe_service(Some(&existing_bytes), paths)?;
        if existing.kind != ServiceKind::Rust
            || !existing.layout.is_some_and(ServiceLayout::is_single_host)
        {
            return Err(
                "host app update requires an existing owned single-host service".to_owned(),
            );
        }
        ops.verify_non_health_watchdog_sidecars_absent(paths)?;
        let hw_loaded = ops
            .label_loaded_state(&paths.health_watchdog_label)
            .ok_or_else(|| {
                format!(
                    "single-host update cannot prove sidecar {} is absent",
                    paths.health_watchdog_label
                )
            })?;
        let hw_plist = read_optional_bounded(&paths.health_watchdog_plist, 256 * 1024)?;
        if hw_loaded && hw_plist.is_none() {
            return Err(format!(
                "single-host update found loaded sidecar {} without an inspectable plist",
                paths.health_watchdog_label
            ));
        }
        if hw_plist.is_some()
            && !health_watchdog_is_owned(hw_plist.as_deref(), &paths.health_watchdog_label)?
        {
            return Err("existing health watchdog plist is not owned by herdr-mcp".to_owned());
        }
        let retire_health_watchdog = hw_plist.map(|plist_bytes| HealthWatchdogBackup {
            plist_bytes,
            was_loaded: hw_loaded,
        });
        let (previous_current, active_gen) = verify_active_managed_generation(paths, &existing)?;
        let previous_generation = active_gen.generation_id;
        let old_pid = ops
            .service_pid(&paths.service_label)
            .ok_or_else(|| "single-host update requires a running managed host".to_owned())?;
        let verified_pid = ops.verify_running_host(
            &existing,
            paths.port,
            &paths.service_label,
            &previous_generation,
        )?;
        if verified_pid != old_pid {
            return Err("running single-host PID changed during preflight".to_owned());
        }
        let old_bundle_sha256 =
            inspect_existing_stable_app_for_update(paths, &existing, &previous_generation)?;
        if existing.layout == Some(ServiceLayout::SingleHostAppV1) {
            let previous = read_app_bundle_metadata(paths, &previous_generation)?;
            let identity = SignedIdentity {
                designated_requirement: previous.designated_requirement,
                certificate_fingerprint: previous.certificate_fingerprint,
                expires_at: staged.verified.identity.expires_at,
            };
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &identity,
                Some(&previous.manifest_sha256),
                Some(&previous.executable_sha256),
            )?;
            ops.verify_bundle(
                &staged.staging_bundle_path,
                &identity,
                Some(&staged.verified.manifest_sha256),
                Some(&staged.verified.executable_sha256),
            )?;
        } else {
            first_grant::require(paths, &previous_generation, &staged, ops)?;
        }
        let (bare_binary_sha256, bare_previous_generation_id) = if existing.layout
            == Some(ServiceLayout::SingleHostV1)
        {
            let prev_bare_gen = crate::state_store::read_existing_service_preflight(
                &paths.config_dir,
                crate::state_store::read_latest_ready_service_rollback_in,
            )?
            .and_then(|rb| {
                if rb.source_kind != "rust" || rb.activated_generation_id != previous_generation {
                    return None;
                }
                let backup_path = rb.server_plist_backup.as_deref()?;
                let backup_bytes = read_owned_backup(paths, backup_path).ok()?;
                let backup_desc = describe_service(Some(&backup_bytes), paths).ok()?;
                if backup_desc.kind != ServiceKind::Rust
                    || backup_desc.layout != Some(ServiceLayout::SingleHostV1)
                {
                    return None;
                }
                let prev_target = rb.previous_current_target.as_deref()?;
                let prev_gen = generation_id_from_target(Path::new(prev_target))?;
                if !crate::single_host::is_valid_managed_generation(prev_gen)
                    || prev_gen == previous_generation
                {
                    return None;
                }
                Some(prev_gen.to_owned())
            });
            (Some(active_gen.sha256.clone()), prev_bare_gen)
        } else {
            (None, None)
        };
        Ok(UpdatePreflightState {
            existing_bytes,
            existing,
            previous_current,
            previous_generation,
            old_pid,
            old_bundle_sha256,
            retire_health_watchdog,
            bare_binary_sha256,
            bare_previous_generation_id,
        })
    })();

    let UpdatePreflightState {
        existing_bytes,
        existing,
        previous_current,
        previous_generation,
        old_pid,
        old_bundle_sha256,
        retire_health_watchdog,
        bare_binary_sha256,
        bare_previous_generation_id,
    } = match preflight {
        Ok(ok) => ok,
        Err(error) => {
            staged.cleanup();
            return Err(error);
        }
    };

    if previous_generation == staged.generation_id
        && existing.layout == Some(ServiceLayout::SingleHostAppV1)
    {
        let generation_id = staged.generation_id.clone();
        staged.cleanup();
        return Ok(json!({
            "ok": true,
            "generation": generation_id,
            "unchanged": true,
        }));
    }

    let backup_bundle_path = sibling_backup_path(paths, &staged.tx_id);
    if fs::symlink_metadata(&backup_bundle_path).is_ok() {
        staged.cleanup();
        return Err(format!(
            "sibling backup bundle path already exists: {}",
            backup_bundle_path.display()
        ));
    }

    let mut evidence_persisted = false;
    let prep = (|| -> Result<PreparedAppUpdate, String> {
        let re_verified = ops.verify_bundle(
            &staged.staging_bundle_path,
            &staged.verified.identity,
            Some(&staged.verified.manifest_sha256),
            Some(&staged.verified.executable_sha256),
        )?;
        archive_app_bundle_generation(
            paths,
            &staged.generation_id,
            &staged.staging_bundle_path,
            &re_verified,
            &staged.tx_id,
            ops,
        )?;
        let now = now_ms_i64();
        let new_plist = build_updated_app_plist(paths, &existing, &staged.generation_id)?;
        let rollback_id = format!(
            "rb-{}-rust-{}",
            now,
            re_verified.manifest_sha256.get(..8).unwrap_or("generation")
        );
        let prev_marker_bytes =
            read_optional_bounded(&app_layout_marker_path(paths), MAX_APP_JSON_BYTES)?;
        evidence_persisted = true;
        let server_backup = backup_bytes(paths, "rust-server", &existing_bytes)?;
        let server_backup_file = Path::new(&server_backup)
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_owned);
        let health_watchdog_backup = retire_health_watchdog
            .as_ref()
            .map(|hw| backup_bytes(paths, "health-watchdog", &hw.plist_bytes))
            .transpose()?;
        let health_watchdog_backup_file = health_watchdog_backup
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|value| value.to_str())
            .map(str::to_owned);
        let hw_snapshot = retire_health_watchdog.as_ref().map(|hw| {
            (
                hw.plist_bytes.as_slice(),
                hw.was_loaded,
                health_watchdog_backup_file.as_deref(),
            )
        });
        let mut recovery = persist_tx_snapshot(
            paths,
            &staged.tx_id,
            &existing_bytes,
            &new_plist,
            prev_marker_bytes.as_deref(),
            &previous_current,
            true,
            true,
            None,
            false,
            &re_verified.executable_sha256,
            Some(&rollback_id),
            server_backup_file.as_deref(),
            HealthWatchdogSnapshotInput {
                update_retire: hw_snapshot,
                rollback_restore: None,
            },
            ops,
        )?;
        recovery.bare_binary_sha256 = bare_binary_sha256;
        recovery.bare_previous_generation_id = bare_previous_generation_id;

        Ok(PreparedAppUpdate {
            verified: re_verified,
            new_plist,
            rollback_id,
            tx_id: staged.tx_id.clone(),
            recovery,
            server_backup,
            health_watchdog_backup,
            prepared_at: now,
        })
    })();

    let PreparedAppUpdate {
        verified,
        new_plist,
        rollback_id,
        tx_id,
        recovery,
        server_backup,
        health_watchdog_backup,
        prepared_at,
    } = match prep {
        Ok(ok) => ok,
        Err(error) => {
            if !evidence_persisted {
                staged.cleanup();
            }
            return Err(error);
        }
    };

    let created_ms = now_ms_u64();
    let from_layout = existing
        .layout
        .map_or("unknown", ServiceLayout::as_str)
        .to_owned();
    let mut journal = AppTransactionJournal {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        transaction_id: tx_id.clone(),
        kind: AppTransactionKind::Update,
        state: AppTransactionState::InProgress,
        cutover_committed: false,
        from_layout,
        to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        app_bundle: AppBundleJournalState {
            app_path: paths.stable_app_bundle.to_string_lossy().into_owned(),
            staging_path: Some(staged.staging_bundle_path.to_string_lossy().into_owned()),
            backup_path: old_bundle_sha256
                .as_ref()
                .map(|_| backup_bundle_path.to_string_lossy().into_owned()),
            old_bundle_sha256: old_bundle_sha256.clone(),
            new_bundle_sha256: verified.manifest_sha256.clone(),
            old_generation_id: Some(previous_generation.clone()),
            new_generation_id: staged.generation_id.clone(),
            signing_certificate_fingerprint: verified.identity.certificate_fingerprint.clone(),
            signing_designated_requirement: verified.identity.designated_requirement.clone(),
            rename_stage: AppBundleRenameStage::Staged,
            previous_owner_pid: Some(old_pid),
            new_owner_pid: None,
            owner_launch_id: Some(paths.service_label.clone()),
        },
        recovery: Some(recovery.clone()),
        created_at_ms: created_ms,
        updated_at_ms: created_ms,
        detail: Some("staged sibling bundle verified; beginning host cutover".to_owned()),
        next_step: None,
    };
    if let Err(error) = persist_initial_journal(paths, &journal, ops) {
        return Err(format!(
            "cannot persist initial app transaction journal {tx_id} (recovery evidence preserved): {error}"
        ));
    }

    let previous_source_commit = fetch_health_payload(paths.port).and_then(|health| {
        health.get("build").and_then(|build| {
            build
                .get("source_commit")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    build
                        .get("commit")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != "unknown")
                        .map(str::to_owned)
                })
        })
    });
    let new_source_commit = expected_source_commit.map(str::to_owned).or_else(|| {
        if staged.is_self_payload {
            crate::runtime_meta::compiled_source_commit().map(str::to_owned)
        } else {
            None
        }
    });

    enum ActivationError {
        HealthWatchdogRetireFailed(String),
        PreCommit(String),
        PostDbCommitJournalFailed(String),
    }

    let activation = (|| -> Result<u64, ActivationError> {
        if let Some(hw) = retire_health_watchdog.as_ref() {
            if hw.was_loaded {
                let hw_pid = ops.service_pid(&paths.health_watchdog_label);
                ops.stop_and_prove_exit(&paths.health_watchdog_label, hw_pid)
                    .map_err(ActivationError::HealthWatchdogRetireFailed)?;
            }
            remove_regular_file(&paths.health_watchdog_plist)
                .map_err(ActivationError::HealthWatchdogRetireFailed)?;
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(ActivationError::PreCommit)?;
        ops.stop_and_prove_exit(&paths.service_label, Some(old_pid))
            .map_err(ActivationError::PreCommit)?;

        if old_bundle_sha256.is_some() {
            journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal).map_err(ActivationError::PreCommit)?;
            ops.checkpoint(AppTxFailurePoint::RenameOldToBackup)
                .map_err(ActivationError::PreCommit)?;
            ops.rename_path(&paths.stable_app_bundle, &backup_bundle_path)
                .map_err(ActivationError::PreCommit)?;
            sync_dir(&paths.applications_dir).map_err(ActivationError::PreCommit)?;
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::NewMovedToStable;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(ActivationError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::RenameNewToStable)
            .map_err(ActivationError::PreCommit)?;
        ops.rename_path(&staged.staging_bundle_path, &paths.stable_app_bundle)
            .map_err(ActivationError::PreCommit)?;
        sync_dir(&paths.applications_dir).map_err(ActivationError::PreCommit)?;

        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(ActivationError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::Plist)
            .map_err(ActivationError::PreCommit)?;
        atomic_write_fsynced(&paths.plist, &new_plist, 0o600)
            .map_err(ActivationError::PreCommit)?;
        switch_current_generation_id(paths, &staged.generation_id)
            .map_err(ActivationError::PreCommit)?;
        let new_marker = layout_marker_from_verified(paths, &staged.generation_id, &verified);
        write_app_layout_marker(paths, &new_marker).map_err(ActivationError::PreCommit)?;
        let new_descriptor =
            describe_service(Some(&new_plist), paths).map_err(ActivationError::PreCommit)?;
        if new_descriptor.kind != ServiceKind::Rust
            || new_descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err(ActivationError::PreCommit(
                "updated plist failed single_host_app_v1 validation".to_owned(),
            ));
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(ActivationError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::Start)
            .map_err(ActivationError::PreCommit)?;
        ops.bootstrap(&paths.plist, &paths.service_label)
            .map_err(ActivationError::PreCommit)?;

        ops.checkpoint(AppTxFailurePoint::Health)
            .map_err(ActivationError::PreCommit)?;
        ops.verify_bundle(
            &paths.stable_app_bundle,
            &verified.identity,
            Some(&verified.manifest_sha256),
            Some(&verified.executable_sha256),
        )
        .map_err(ActivationError::PreCommit)?;
        let active_target = current_target(paths).map_err(ActivationError::PreCommit)?;
        let expected_target = PathBuf::from("generations").join(&staged.generation_id);
        if active_target.as_ref() != Some(&expected_target) {
            return Err(ActivationError::PreCommit(
                "runtime/current does not point to new generation".to_owned(),
            ));
        }
        let marker = read_app_layout_marker(paths)
            .map_err(ActivationError::PreCommit)?
            .ok_or_else(|| {
                ActivationError::PreCommit("app-layout.json missing after update".to_owned())
            })?;
        if marker.generation_id != staged.generation_id
            || marker.manifest_sha256 != verified.manifest_sha256
        {
            return Err(ActivationError::PreCommit(
                "app-layout.json does not match new generation".to_owned(),
            ));
        }
        ops.verify_single_owner_sidecars_absent(paths)
            .map_err(ActivationError::PreCommit)?;
        let new_pid = ops
            .verify_precommit_candidate_host(
                &new_descriptor,
                paths.port,
                &paths.service_label,
                &staged.generation_id,
                &tx_id,
            )
            .map_err(ActivationError::PreCommit)?;
        if new_pid == old_pid {
            return Err(ActivationError::PreCommit(
                "restarted host unexpectedly kept previous PID".to_owned(),
            ));
        }

        ops.checkpoint(AppTxFailurePoint::Commit)
            .map_err(ActivationError::PreCommit)?;
        {
            let mut store = StateStore::open_in_dir(&paths.config_dir, "state")
                .map_err(ActivationError::PreCommit)?;
            let archived_exec = paths.generation_app_executable(&staged.generation_id);
            let effective_new_source_commit = new_source_commit
                .clone()
                .or_else(|| running_source_commit(paths.port));
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(previous_generation.clone()),
                new_generation: Some(staged.generation_id.clone()),
                previous_source_commit: previous_source_commit.clone(),
                new_source_commit: effective_new_source_commit,
                trigger: trigger.to_owned(),
            };
            let rollback_record = ServiceRollbackRecord {
                rollback_id: rollback_id.clone(),
                source_kind: "rust".to_owned(),
                activated_generation_id: staged.generation_id.clone(),
                server_plist_backup: Some(server_backup),
                watchdog_plist_backup: health_watchdog_backup,
                previous_current_target: Some(previous_current.to_string_lossy().into_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: retire_health_watchdog
                    .as_ref()
                    .is_some_and(|hw| hw.was_loaded),
                created_at: prepared_at,
                state: "prepared".to_owned(),
            };
            store
                .commit_app_bundle_generation(
                    &staged.generation_id,
                    &archived_exec.to_string_lossy(),
                    &verified.manifest_sha256,
                    "host-app-update",
                    &rollback_record,
                    transition.timestamp_ms,
                    &transition,
                    &tx_id,
                )
                .map_err(ActivationError::PreCommit)?;
        }
        let mut committed_journal = journal.clone();
        committed_journal.app_bundle.new_owner_pid = Some(new_pid);
        committed_journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        committed_journal.state = AppTransactionState::InProgress;
        committed_journal.cutover_committed = true;
        committed_journal.updated_at_ms = now_ms_u64();
        committed_journal.detail =
            Some("app bundle update committed; running post-commit finalization".to_owned());
        ops.checkpoint(AppTxFailurePoint::AfterDbCommitBeforeJournal)
            .and_then(|()| write_app_transaction_journal(paths, &committed_journal))
            .map_err(|journal_error| {
                ActivationError::PostDbCommitJournalFailed(format!(
                    "app bundle cutover committed in state ledger but failed to persist cutover journal: {journal_error}"
                ))
            })?;
        journal = committed_journal;
        Ok(new_pid)
    })();

    let new_pid = match activation {
        Ok(pid) => pid,
        Err(ActivationError::HealthWatchdogRetireFailed(error)) => {
            if let Some(hw) = retire_health_watchdog.as_ref() {
                if read_optional_bounded(&paths.health_watchdog_plist, 256 * 1024)?.as_deref()
                    != Some(hw.plist_bytes.as_slice())
                {
                    atomic_write_fsynced(&paths.health_watchdog_plist, &hw.plist_bytes, 0o600)?;
                }
                if hw.was_loaded
                    && ops.label_loaded_state(&paths.health_watchdog_label) == Some(false)
                {
                    let _ =
                        ops.bootstrap(&paths.health_watchdog_plist, &paths.health_watchdog_label);
                }
            }
            journal.app_bundle.rename_stage = AppBundleRenameStage::RestoredOld;
            journal.state = AppTransactionState::RolledBack;
            journal.next_step = None;
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!(
                "aborted before host cutover while retiring health watchdog: {error}"
            ));
            persist_terminal_journal(paths, &journal, ops)?;
            reap_terminal_artifacts(paths, &journal, ops)?;
            return Err(format!(
                "Herdr MCP.app update aborted before host cutover: {error}"
            ));
        }
        Err(ActivationError::PreCommit(error)) => {
            recover_pre_commit_from_journal(paths, &mut journal, ops, &error, false, None)?;
            return Err(format!(
                "Herdr MCP.app activation failed and previous generation was restored: {error}"
            ));
        }
        Err(ActivationError::PostDbCommitJournalFailed(error)) => return Err(error),
    };

    let mut bare_restore_ready = false;
    if existing.layout == Some(ServiceLayout::SingleHostV1) {
        materialize_pre_app_bare_restore_anchor(paths, &journal)?;
        bare_restore_ready = true;
    }

    journal.state = AppTransactionState::Committed;
    journal.updated_at_ms = now_ms_u64();
    journal.detail = Some("app bundle update verified and committed".to_owned());
    persist_terminal_journal(paths, &journal, ops)?;

    let cleanup_error = reap_terminal_artifacts(paths, &journal, ops).err();
    let gen_gc = prune_obsolete_generations(paths);
    let store = StateStore::open_in_dir(&paths.config_dir, "state");
    if let Ok(store) = store {
        let _ = store.record_service_event(
            "install",
            "ok",
            Some(&staged.generation_id),
            now_ms_i64(),
            Some("single_host_app_v1"),
        );
    }

    let rollback_ready = existing.layout == Some(ServiceLayout::SingleHostAppV1);
    let mut result = json!({
        "ok": true,
        "implementation": "rust",
        "layout": ServiceLayout::SingleHostAppV1.as_str(),
        "label": paths.service_label,
        "transaction_id": tx_id,
        "generation": staged.generation_id,
        "previous_generation": previous_generation,
        "sha256": verified.manifest_sha256,
        "executable_sha256": verified.executable_sha256,
        "app_bundle": paths.stable_app_bundle,
        "runtime_binary": paths.generation_app_executable(&staged.generation_id),
        "current_binary": paths.current_binary,
        "plist": paths.plist,
        "host_pid": new_pid,
        "rollback_id": rollback_id,
        "rollback_ready": rollback_ready,
        "bare_restore_ready": bare_restore_ready,
        "retired_health_watchdog": retire_health_watchdog.is_some(),
        "backup_bundle_gc_ok": cleanup_error.is_none(),
    });
    if bare_restore_ready {
        result["pre_app_bare_generation"] = json!(previous_generation);
    }
    if let Some(error) = cleanup_error {
        result["cleanup_pending"] = json!(true);
        result["cleanup_error"] = json!(error);
    }
    annotate_generation_gc(&mut result, gen_gc);
    crate::macos_permissions::annotate_service_result(&mut result, &paths.config_dir);
    Ok(result)
}

pub(super) fn run_app_bundle_update(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    payload: &Path,
    version: &str,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    run_app_bundle_update_with_expected_sha256(paths, lease, payload, None, version, ops)
}

pub(super) fn run_app_bundle_update_with_expected_sha256(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    payload: &Path,
    expected_payload_sha256: Option<&str>,
    version: &str,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    run_app_bundle_update_with_metadata(
        paths,
        lease,
        payload,
        expected_payload_sha256,
        version,
        None,
        &crate::qualification::generation_trigger("service_install"),
        ops,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_app_bundle_update_with_metadata(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    payload: &Path,
    expected_payload_sha256: Option<&str>,
    version: &str,
    expected_source_commit: Option<&str>,
    trigger: &str,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    verify_lease_matches(lease, paths)?;
    recover_unfinished_app_transaction_if_needed(paths, lease, ops)?;
    let staged = stage_app_bundle_update_with_expected_sha256(
        paths,
        payload,
        expected_payload_sha256,
        version,
        ops,
    )?;
    commit_staged_app_bundle_update_with_metadata(
        paths,
        lease,
        staged,
        expected_source_commit,
        trigger,
        ops,
    )
}

/// Roll back a committed `SingleHostAppV1` generation to the previously
/// installed, hash/DR-verified `Herdr MCP.app` generation without rebuilding or
/// re-signing.
pub(super) fn rollback_app_bundle(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    verify_lease_matches(lease, paths)?;
    recover_unfinished_app_transaction_if_needed(paths, lease, ops)?;
    ensure_applications_dir(paths)?;

    let transition_trigger = crate::qualification::generation_trigger("service_rollback");
    if env::var_os("HERDR_MCP_INTERNAL_GENERATION_RECOVERY").is_none() {
        crate::qualification::ensure_generation_change_allowed_in(
            &paths.config_dir,
            &transition_trigger,
        )?;
    }

    let rollback_setup = (|| -> Result<_, String> {
        let current_source_commit = running_source_commit(paths.port);
        let current_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?
            .ok_or_else(|| "Rust service plist is missing".to_owned())?;
        let current = describe_service(Some(&current_bytes), paths)?;
        if current.kind != ServiceKind::Rust
            || current.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err(
                "app bundle rollback requires an active single_host_app_v1 service".to_owned(),
            );
        }
        let current_generation = current
            .env
            .get("HERDR_MCP_RUNTIME_GENERATION")
            .cloned()
            .ok_or_else(|| "Rust service generation identity is missing".to_owned())?;
        let current_target_val = current_target(paths)?
            .ok_or_else(|| "Rust service runtime/current pointer is missing".to_owned())?;
        if !is_owned_generation_target(&current_target_val) {
            return Err("Rust service runtime/current pointer is not managed".to_owned());
        }
        if generation_id_from_target(&current_target_val) != Some(current_generation.as_str()) {
            return Err("service plist generation does not match runtime/current".to_owned());
        }
        let current_bundle_sha256 = bundle_manifest_sha256(&paths.stable_app_bundle)?;
        let current_marker_bytes =
            read_optional_bounded(&app_layout_marker_path(paths), MAX_APP_JSON_BYTES)?;

        let current_was_loaded = ops.label_loaded_state(&paths.service_label) == Some(true);
        let current_host_pid = if current_was_loaded {
            Some(
                ops.service_pid(&paths.service_label)
                    .ok_or_else(|| "cannot verify the running host PID for rollback".to_owned())?,
            )
        } else {
            None
        };

        let rollback = crate::state_store::read_existing_service_preflight(
            &paths.config_dir,
            |tx| {
                let active_generation = crate::state_store::read_active_runtime_generation_in(tx)?;
                if active_generation
                    .as_ref()
                    .map(|gen_rec| gen_rec.generation_id.as_str())
                    != Some(current_generation.as_str())
                {
                    return Err(format!(
                        "runtime generation ledger is not aligned with current service generation {current_generation}"
                    ));
                }
                crate::state_store::read_latest_ready_service_rollback_in(tx)?
                    .ok_or_else(|| "no ready service rollback is available".to_owned())
            },
        )?;
        if rollback.activated_generation_id != current_generation {
            return Err(format!(
                "ready rollback {} targets generation {}, but current service is {}",
                rollback.rollback_id, rollback.activated_generation_id, current_generation
            ));
        }
        let server_backup = rollback.server_plist_backup.as_deref().ok_or_else(|| {
            format!(
                "rollback {} has no server plist backup",
                rollback.rollback_id
            )
        })?;
        let source_bytes = read_owned_backup(paths, server_backup)?;
        let source_descriptor = describe_service(Some(&source_bytes), paths)?;
        if source_descriptor.kind != ServiceKind::Rust
            || source_descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err(
                "returning from single host to split or non-app layout requires an explicit migration"
                    .to_owned(),
            );
        }
        let restore_health_watchdog = match rollback.watchdog_plist_backup.as_deref() {
            Some(path) => {
                let bytes = read_owned_backup(paths, path)?;
                if !health_watchdog_is_owned(Some(&bytes), &paths.health_watchdog_label)? {
                    return Err(
                        "rollback health watchdog backup is not owned by herdr-mcp".to_owned()
                    );
                }
                Some((bytes, rollback.watchdog_was_loaded))
            }
            None if rollback.watchdog_was_loaded => {
                return Err(
                    "rollback expected a loaded health watchdog but has no backup".to_owned(),
                );
            }
            None => None,
        };

        let previous_target = rollback
            .previous_current_target
            .as_deref()
            .map(PathBuf::from)
            .filter(|target| is_owned_generation_target(target))
            .ok_or_else(|| {
                "Rust rollback source has no managed previous generation target".to_owned()
            })?;
        let previous_generation_id = generation_id_from_target(&previous_target)
            .ok_or_else(|| "Rust rollback source has no managed previous generation id".to_owned())?
            .to_owned();

        let expected_identity = ops.expected_identity(&paths.config_dir)?;
        let previous_meta = read_app_bundle_metadata(paths, &previous_generation_id)?;
        if compare_requirements(
            Some(&previous_meta.designated_requirement),
            Some(&expected_identity.designated_requirement),
        ) != IdentityContinuity::Same
        {
            return Err(format!(
                "archived rollback generation {previous_generation_id} was signed by a different identity"
            ));
        }

        let archived_bundle = paths.generation_app_bundle(&previous_generation_id);
        // Verify the archived bundle before mutating any state or claiming rollback.
        let verified_archive = ops.verify_bundle(
            &archived_bundle,
            &expected_identity,
            Some(&previous_meta.manifest_sha256),
            Some(&previous_meta.executable_sha256),
        )?;

        let tx_id = new_app_tx_id()?;
        let staging_bundle_path = sibling_staging_path(paths, &tx_id);
        let backup_bundle_path = sibling_backup_path(paths, &tx_id);
        if fs::symlink_metadata(&staging_bundle_path).is_ok()
            || fs::symlink_metadata(&backup_bundle_path).is_ok()
        {
            return Err("sibling rollback staging or backup path already exists".to_owned());
        }

        ops.checkpoint(AppTxFailurePoint::Staging)?;
        copy_app_bundle_dir(&archived_bundle, &staging_bundle_path)?;
        if let Err(error) = ops.verify_bundle(
            &staging_bundle_path,
            &expected_identity,
            Some(&verified_archive.manifest_sha256),
            Some(&verified_archive.executable_sha256),
        ) {
            let _ = fs::remove_dir_all(&staging_bundle_path);
            return Err(error);
        }

        let recovery = match persist_tx_snapshot(
            paths,
            &tx_id,
            &current_bytes,
            &source_bytes,
            current_marker_bytes.as_deref(),
            &current_target_val,
            current_was_loaded,
            rollback.server_was_loaded,
            None,
            false,
            &verified_archive.executable_sha256,
            Some(&rollback.rollback_id),
            None,
            HealthWatchdogSnapshotInput {
                update_retire: None,
                rollback_restore: restore_health_watchdog
                    .as_ref()
                    .map(|(bytes, was_loaded)| (bytes.as_slice(), *was_loaded)),
            },
            ops,
        ) {
            Ok(ctx) => ctx,
            Err(error) => {
                let snapshot_dir = app_transactions_dir(paths).join(tx_snapshot_dir_name(&tx_id));
                if !snapshot_dir.exists() {
                    let _ = fs::remove_dir_all(&staging_bundle_path);
                }
                return Err(error);
            }
        };

        Ok((
            current_source_commit,
            current_generation,
            current_target_val,
            current_bundle_sha256,
            current_was_loaded,
            current_host_pid,
            rollback,
            source_bytes,
            restore_health_watchdog,
            previous_target,
            previous_generation_id,
            verified_archive,
            tx_id,
            staging_bundle_path,
            backup_bundle_path,
            recovery,
        ))
    })();

    let (
        current_source_commit,
        current_generation,
        _current_target_val,
        current_bundle_sha256,
        current_was_loaded,
        current_host_pid,
        rollback,
        source_bytes,
        restore_health_watchdog,
        previous_target,
        previous_generation_id,
        verified_archive,
        tx_id,
        staging_bundle_path,
        backup_bundle_path,
        recovery,
    ) = rollback_setup?;

    let created_ms = now_ms_u64();
    let mut journal = AppTransactionJournal {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        transaction_id: tx_id.clone(),
        kind: AppTransactionKind::Rollback,
        state: AppTransactionState::InProgress,
        cutover_committed: false,
        from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        app_bundle: AppBundleJournalState {
            app_path: paths.stable_app_bundle.to_string_lossy().into_owned(),
            staging_path: Some(staging_bundle_path.to_string_lossy().into_owned()),
            backup_path: Some(backup_bundle_path.to_string_lossy().into_owned()),
            old_bundle_sha256: Some(current_bundle_sha256.clone()),
            new_bundle_sha256: verified_archive.manifest_sha256.clone(),
            old_generation_id: Some(current_generation.clone()),
            new_generation_id: previous_generation_id.clone(),
            signing_certificate_fingerprint: verified_archive
                .identity
                .certificate_fingerprint
                .clone(),
            signing_designated_requirement: verified_archive
                .identity
                .designated_requirement
                .clone(),
            rename_stage: AppBundleRenameStage::Staged,
            previous_owner_pid: current_host_pid,
            new_owner_pid: None,
            owner_launch_id: Some(paths.service_label.clone()),
        },
        recovery: Some(recovery.clone()),
        created_at_ms: created_ms,
        updated_at_ms: created_ms,
        detail: Some("verified archived bundle staged for rollback".to_owned()),
        next_step: None,
    };
    if let Err(error) = persist_initial_journal(paths, &journal, ops) {
        return Err(format!(
            "cannot persist initial app transaction journal {tx_id} (recovery evidence preserved): {error}"
        ));
    }

    enum RollbackApplyError {
        PreCommit(String),
        PostDbCommitJournalFailed(String),
    }

    let apply = (|| -> Result<Option<u64>, RollbackApplyError> {
        if current_was_loaded {
            journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)
                .map_err(RollbackApplyError::PreCommit)?;
            ops.stop_and_prove_exit(&paths.service_label, current_host_pid)
                .map_err(RollbackApplyError::PreCommit)?;
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(RollbackApplyError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::RenameOldToBackup)
            .map_err(RollbackApplyError::PreCommit)?;
        ops.rename_path(&paths.stable_app_bundle, &backup_bundle_path)
            .map_err(RollbackApplyError::PreCommit)?;
        sync_dir(&paths.applications_dir).map_err(RollbackApplyError::PreCommit)?;

        journal.app_bundle.rename_stage = AppBundleRenameStage::NewMovedToStable;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(RollbackApplyError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::RenameNewToStable)
            .map_err(RollbackApplyError::PreCommit)?;
        ops.rename_path(&staging_bundle_path, &paths.stable_app_bundle)
            .map_err(RollbackApplyError::PreCommit)?;
        sync_dir(&paths.applications_dir).map_err(RollbackApplyError::PreCommit)?;

        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(RollbackApplyError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::Plist)
            .map_err(RollbackApplyError::PreCommit)?;
        atomic_write_fsynced(&paths.plist, &source_bytes, 0o600)
            .map_err(RollbackApplyError::PreCommit)?;
        restore_current(paths, Some(&previous_target)).map_err(RollbackApplyError::PreCommit)?;
        let restored_marker =
            layout_marker_from_verified(paths, &previous_generation_id, &verified_archive);
        write_app_layout_marker(paths, &restored_marker).map_err(RollbackApplyError::PreCommit)?;
        let source_descriptor =
            describe_service(Some(&source_bytes), paths).map_err(RollbackApplyError::PreCommit)?;
        if source_descriptor.kind != ServiceKind::Rust
            || source_descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err(RollbackApplyError::PreCommit(
                "restored rollback plist failed single_host_app_v1 validation".to_owned(),
            ));
        }

        let new_pid = if rollback.server_was_loaded {
            journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)
                .map_err(RollbackApplyError::PreCommit)?;
            ops.checkpoint(AppTxFailurePoint::Start)
                .map_err(RollbackApplyError::PreCommit)?;
            ops.bootstrap(&paths.plist, &paths.service_label)
                .map_err(RollbackApplyError::PreCommit)?;

            ops.checkpoint(AppTxFailurePoint::Health)
                .map_err(RollbackApplyError::PreCommit)?;
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &verified_archive.identity,
                Some(&verified_archive.manifest_sha256),
                Some(&verified_archive.executable_sha256),
            )
            .map_err(RollbackApplyError::PreCommit)?;
            ops.verify_single_owner_sidecars_absent(paths)
                .map_err(RollbackApplyError::PreCommit)?;
            let pid = ops
                .verify_precommit_candidate_host(
                    &source_descriptor,
                    paths.port,
                    &paths.service_label,
                    &previous_generation_id,
                    &tx_id,
                )
                .map_err(RollbackApplyError::PreCommit)?;
            Some(pid)
        } else {
            ops.checkpoint(AppTxFailurePoint::Health)
                .map_err(RollbackApplyError::PreCommit)?;
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &verified_archive.identity,
                Some(&verified_archive.manifest_sha256),
                Some(&verified_archive.executable_sha256),
            )
            .map_err(RollbackApplyError::PreCommit)?;
            None
        };

        if let Some((hw_bytes, hw_was_loaded)) = restore_health_watchdog.as_ref() {
            atomic_write_fsynced(&paths.health_watchdog_plist, hw_bytes, 0o600)
                .map_err(RollbackApplyError::PreCommit)?;
            if *hw_was_loaded && ops.label_loaded_state(&paths.health_watchdog_label) != Some(true)
            {
                ops.bootstrap(&paths.health_watchdog_plist, &paths.health_watchdog_label)
                    .map_err(RollbackApplyError::PreCommit)?;
            }
        }

        ops.checkpoint(AppTxFailurePoint::Commit)
            .map_err(RollbackApplyError::PreCommit)?;
        {
            let mut store = StateStore::open_in_dir(&paths.config_dir, "state")
                .map_err(RollbackApplyError::PreCommit)?;
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(current_generation.clone()),
                new_generation: Some(previous_generation_id.clone()),
                previous_source_commit: current_source_commit,
                new_source_commit: running_source_commit(paths.port),
                trigger: transition_trigger,
            };
            store
                .commit_ready_service_rollback(
                    &rollback.rollback_id,
                    &rollback.activated_generation_id,
                    Some(&previous_generation_id),
                    transition.timestamp_ms,
                    &transition,
                    &tx_id,
                )
                .map_err(RollbackApplyError::PreCommit)?;
        }
        let mut committed_journal = journal.clone();
        committed_journal.app_bundle.new_owner_pid = new_pid;
        committed_journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        committed_journal.state = AppTransactionState::InProgress;
        committed_journal.cutover_committed = true;
        committed_journal.updated_at_ms = now_ms_u64();
        committed_journal.detail =
            Some("app bundle rollback committed; running post-commit finalization".to_owned());
        ops.checkpoint(AppTxFailurePoint::AfterDbCommitBeforeJournal)
            .and_then(|()| write_app_transaction_journal(paths, &committed_journal))
            .map_err(|journal_error| {
                RollbackApplyError::PostDbCommitJournalFailed(format!(
                    "app bundle rollback committed in state ledger but failed to persist cutover journal: {journal_error}"
                ))
            })?;
        journal = committed_journal;
        Ok(new_pid)
    })();

    let new_pid = match apply {
        Ok(pid) => pid,
        Err(RollbackApplyError::PreCommit(error)) => {
            recover_pre_commit_from_journal(paths, &mut journal, ops, &error, false, None)?;
            return Err(format!(
                "app bundle rollback failed and current generation was restored: {error}"
            ));
        }
        Err(RollbackApplyError::PostDbCommitJournalFailed(error)) => return Err(error),
    };

    journal.state = AppTransactionState::Committed;
    journal.updated_at_ms = now_ms_u64();
    journal.detail = Some("app bundle rollback verified and committed".to_owned());
    persist_terminal_journal(paths, &journal, ops)?;

    let cleanup_error = reap_terminal_artifacts(paths, &journal, ops).err();

    let evidence_recorded = StateStore::open_in_dir(&paths.config_dir, "state")
        .and_then(|store| {
            store.record_service_event(
                "rollback",
                "ok",
                Some(&rollback.activated_generation_id),
                now_ms_i64(),
                Some("restored-single_host_app_v1"),
            )
        })
        .is_ok();

    let mut result = json!({
        "ok": true,
        "action": "rollback",
        "layout": ServiceLayout::SingleHostAppV1.as_str(),
        "transaction_id": tx_id,
        "rollback_id": rollback.rollback_id,
        "from_generation": rollback.activated_generation_id,
        "to_generation": previous_generation_id,
        "restored_implementation": rollback.source_kind,
        "restored_loaded": rollback.server_was_loaded,
        "restored_health_watchdog": restore_health_watchdog.is_some(),
        "host_pid": new_pid,
        "evidence_recorded": evidence_recorded,
        "generation_transition_recorded": true,
    });
    if let Some(error) = cleanup_error {
        result["cleanup_pending"] = json!(true);
        result["cleanup_error"] = json!(error);
    }
    Ok(result)
}

struct ResolvedBareRestoreTarget {
    source_rollback_id: String,
    bare_generation_id: String,
    bare_binary_sha256: String,
    bare_plist_bytes: Vec<u8>,
    bare_was_loaded: bool,
    restore_health_watchdog: Option<(Vec<u8>, bool)>,
}

fn verify_bare_generation_binary_against_ledger(
    paths: &ServicePaths,
    generation_id: &str,
    expected_sha256: Option<&str>,
) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let Some((binary_path, actual_sha)) =
        inspect_installed_generation_binary(paths, generation_id)?
    else {
        return Err(format!(
            "bare restore target binary for generation {generation_id} is missing"
        ));
    };
    let meta = fs::symlink_metadata(&binary_path).map_err(|error| {
        format!(
            "cannot inspect bare restore binary {}: {error}",
            binary_path.display()
        )
    })?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "bare restore target binary {} is not an executable regular file",
            binary_path.display()
        ));
    }
    if let Some(expected) = expected_sha256
        && !actual_sha.eq_ignore_ascii_case(expected)
    {
        return Err(format!(
            "bare restore target generation {generation_id} binary sha256 mismatch against anchor"
        ));
    }
    let ledger_sha: Option<String> =
        crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
            use rusqlite::OptionalExtension;
            tx.query_row(
                "SELECT sha256 FROM runtime_generations WHERE generation_id = ?1",
                [generation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                format!("cannot read runtime_generations ledger for {generation_id}: {error}")
            })
        })?;
    let ledger_sha = ledger_sha.ok_or_else(|| {
        format!("bare restore target generation {generation_id} is missing from state.db")
    })?;
    if !actual_sha.eq_ignore_ascii_case(&ledger_sha) {
        return Err(format!(
            "bare restore target generation {generation_id} binary sha256 mismatch against state.db"
        ));
    }
    Ok(actual_sha)
}

fn resolve_pre_app_bare_restore_target(
    paths: &ServicePaths,
    current_app_generation: &str,
) -> Result<ResolvedBareRestoreTarget, String> {
    if let Some(anchor) = read_pre_app_bare_restore_record(paths)? {
        if anchor.bare_generation_id == current_app_generation {
            return Err(
                "pre-app bare restore anchor points at the already-active generation".to_owned(),
            );
        }
        let bare_plist_bytes = read_owned_backup(paths, &anchor.bare_plist_backup)?;
        if sha256_bytes(&bare_plist_bytes) != anchor.bare_plist_sha256 {
            return Err(format!(
                "{PRE_APP_BARE_RESTORE_FILE} plist backup sha256 mismatch"
            ));
        }
        let bare_descriptor = describe_service(Some(&bare_plist_bytes), paths)?;
        if bare_descriptor.kind != ServiceKind::Rust
            || bare_descriptor.layout != Some(ServiceLayout::SingleHostV1)
        {
            return Err(format!(
                "{PRE_APP_BARE_RESTORE_FILE} plist backup is not single_host_v1"
            ));
        }
        if bare_descriptor
            .env
            .get("HERDR_MCP_RUNTIME_GENERATION")
            .map(String::as_str)
            != Some(anchor.bare_generation_id.as_str())
        {
            return Err(format!(
                "{PRE_APP_BARE_RESTORE_FILE} plist backup generation disagrees with bare_generation_id"
            ));
        }
        let bare_binary_sha256 = verify_bare_generation_binary_against_ledger(
            paths,
            &anchor.bare_generation_id,
            Some(&anchor.bare_binary_sha256),
        )?;
        let restore_health_watchdog = match anchor.bare_health_watchdog_backup.as_deref() {
            Some(hw_path) => {
                let hw_bytes = read_owned_backup(paths, hw_path)?;
                if anchor.bare_health_watchdog_sha256.as_deref()
                    != Some(sha256_bytes(&hw_bytes).as_str())
                {
                    return Err(format!(
                        "{PRE_APP_BARE_RESTORE_FILE} health watchdog backup sha256 mismatch"
                    ));
                }
                if !health_watchdog_is_owned(Some(&hw_bytes), &paths.health_watchdog_label)? {
                    return Err(
                        "bare restore health watchdog backup is not owned by herdr-mcp".to_owned(),
                    );
                }
                Some((hw_bytes, anchor.bare_health_watchdog_was_loaded))
            }
            None if anchor.bare_health_watchdog_was_loaded => {
                return Err(
                    "bare restore anchor expected a loaded health watchdog without backup"
                        .to_owned(),
                );
            }
            None => None,
        };
        return Ok(ResolvedBareRestoreTarget {
            source_rollback_id: anchor.source_rollback_id,
            bare_generation_id: anchor.bare_generation_id,
            bare_binary_sha256,
            bare_plist_bytes,
            bare_was_loaded: true,
            restore_health_watchdog,
        });
    }

    // Legacy fallback: only when pre-app-bare-restore.json does not exist yet
    // (e.g., immediate bare -> App commit created before v1.7).
    let rollback = crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
        crate::state_store::read_latest_ready_service_rollback_in(tx)
    })?
    .ok_or_else(|| {
        "no pre-app-bare-restore.json anchor and no ready bare rollback found".to_owned()
    })?;
    if rollback.activated_generation_id != current_app_generation {
        return Err(format!(
            "ready rollback {} targets {}, not current generation {current_app_generation}",
            rollback.rollback_id, rollback.activated_generation_id
        ));
    }
    if rollback.source_kind != "rust" {
        return Err("ready rollback source is not Rust".to_owned());
    }
    let backup_path = rollback
        .server_plist_backup
        .as_deref()
        .ok_or_else(|| "ready rollback is missing server_plist_backup".to_owned())?;
    let bare_plist_bytes = read_owned_backup(paths, backup_path)?;
    let bare_descriptor = describe_service(Some(&bare_plist_bytes), paths)?;
    if bare_descriptor.kind != ServiceKind::Rust
        || bare_descriptor.layout != Some(ServiceLayout::SingleHostV1)
    {
        return Err(
            "ready rollback backup is not bare single_host_v1; cannot restore bare host".to_owned(),
        );
    }
    let bare_generation_id = rollback
        .previous_current_target
        .as_deref()
        .map(Path::new)
        .filter(|target| is_owned_generation_target(target))
        .and_then(generation_id_from_target)
        .filter(|id| crate::single_host::is_valid_managed_generation(id))
        .ok_or_else(|| "ready rollback has no valid bare previous_current_target".to_owned())?
        .to_owned();
    if bare_generation_id == current_app_generation {
        return Err("ready rollback target matches current generation".to_owned());
    }
    if bare_descriptor
        .env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .map(String::as_str)
        != Some(bare_generation_id.as_str())
    {
        return Err("ready rollback plist backup generation disagrees with target".to_owned());
    }
    let bare_binary_sha256 =
        verify_bare_generation_binary_against_ledger(paths, &bare_generation_id, None)?;
    let restore_health_watchdog = match rollback.watchdog_plist_backup.as_deref() {
        Some(hw_path) => {
            let hw_bytes = read_owned_backup(paths, hw_path)?;
            if !health_watchdog_is_owned(Some(&hw_bytes), &paths.health_watchdog_label)? {
                return Err(
                    "ready rollback health watchdog backup is not owned by herdr-mcp".to_owned(),
                );
            }
            Some((hw_bytes, rollback.watchdog_was_loaded))
        }
        None if rollback.watchdog_was_loaded => {
            return Err(
                "ready rollback expected a loaded health watchdog without backup".to_owned(),
            );
        }
        None => None,
    };
    Ok(ResolvedBareRestoreTarget {
        source_rollback_id: rollback.rollback_id,
        bare_generation_id,
        bare_binary_sha256,
        bare_plist_bytes,
        bare_was_loaded: rollback.server_was_loaded,
        restore_health_watchdog,
    })
}

fn resolve_reactivable_bare_rollback(
    paths: &ServicePaths,
    bare_generation_id: &str,
) -> Result<Option<String>, String> {
    let candidate = crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
        crate::state_store::read_latest_superseded_service_rollback_for_generation_in(
            tx,
            bare_generation_id,
        )
    })?;
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    if candidate.source_kind != "rust" {
        return Ok(None);
    }
    let Some(backup_path) = candidate.server_plist_backup.as_deref() else {
        return Ok(None);
    };
    let Ok(backup_bytes) = read_owned_backup(paths, backup_path) else {
        return Ok(None);
    };
    let Ok(backup_desc) = describe_service(Some(&backup_bytes), paths) else {
        return Ok(None);
    };
    if backup_desc.kind != ServiceKind::Rust
        || backup_desc.layout != Some(ServiceLayout::SingleHostV1)
    {
        return Ok(None);
    }
    let Some(prev_target) = candidate.previous_current_target.as_deref() else {
        return Ok(None);
    };
    let prev_path = Path::new(prev_target);
    if !is_owned_generation_target(prev_path) {
        return Ok(None);
    }
    let Some(prev_gen) = generation_id_from_target(prev_path) else {
        return Ok(None);
    };
    if !crate::single_host::is_valid_managed_generation(prev_gen) || prev_gen == bare_generation_id
    {
        return Ok(None);
    }
    if backup_desc
        .env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .map(String::as_str)
        != Some(prev_gen)
    {
        return Ok(None);
    }
    if verify_bare_generation_binary_against_ledger(paths, prev_gen, None).is_err() {
        return Ok(None);
    }
    Ok(Some(candidate.rollback_id))
}

pub(super) fn restore_pre_app_bare_host(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    ops: &dyn AppTransactionOps,
) -> Result<Value, String> {
    verify_lease_matches(lease, paths)?;
    recover_unfinished_app_transaction_if_needed(paths, lease, ops)?;
    ensure_applications_dir(paths)?;

    let transition_trigger = crate::qualification::generation_trigger("host_restore_bare");
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &transition_trigger,
    )?;

    let setup = (|| -> Result<_, String> {
        let current_source_commit = running_source_commit(paths.port);
        let current_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?
            .ok_or_else(|| "Rust service plist is missing".to_owned())?;
        let current = describe_service(Some(&current_bytes), paths)?;
        if current.kind != ServiceKind::Rust
            || current.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err(
                "cross-layout bare restore requires an active single_host_app_v1 service"
                    .to_owned(),
            );
        }
        let (current_target_val, active_rec) = verify_active_managed_generation(paths, &current)?;
        let current_generation = active_rec.generation_id;
        let current_bundle_sha256 = bundle_manifest_sha256(&paths.stable_app_bundle)?;
        let current_marker_bytes =
            read_optional_bounded(&app_layout_marker_path(paths), MAX_APP_JSON_BYTES)?;

        let current_was_loaded = ops.label_loaded_state(&paths.service_label) == Some(true);
        let current_host_pid = if current_was_loaded {
            let pid = ops
                .service_pid(&paths.service_label)
                .ok_or_else(|| "cannot verify running App host PID for bare restore".to_owned())?;
            let verified_pid = ops.verify_running_host(
                &current,
                paths.port,
                &paths.service_label,
                &current_generation,
            )?;
            if verified_pid != pid {
                return Err("running single-host PID changed during preflight".to_owned());
            }
            Some(pid)
        } else {
            None
        };

        let target = resolve_pre_app_bare_restore_target(paths, &current_generation)?;
        if target.restore_health_watchdog.is_some() {
            ops.verify_non_health_watchdog_sidecars_absent(paths)?;
        } else {
            ops.verify_single_owner_sidecars_absent(paths)?;
        }
        let reactivate_rollback_id =
            resolve_reactivable_bare_rollback(paths, &target.bare_generation_id)?;

        let tx_id = new_app_tx_id()?;
        let backup_bundle_path = sibling_backup_path(paths, &tx_id);
        if fs::symlink_metadata(&backup_bundle_path).is_ok() {
            return Err(format!(
                "sibling backup bundle path already exists: {}",
                backup_bundle_path.display()
            ));
        }

        let recovery = persist_tx_snapshot(
            paths,
            &tx_id,
            &current_bytes,
            &target.bare_plist_bytes,
            current_marker_bytes.as_deref(),
            &current_target_val,
            current_was_loaded,
            target.bare_was_loaded,
            None,
            false,
            &target.bare_binary_sha256,
            Some(&target.source_rollback_id),
            None,
            HealthWatchdogSnapshotInput {
                update_retire: None,
                rollback_restore: target
                    .restore_health_watchdog
                    .as_ref()
                    .map(|(bytes, was_loaded)| (bytes.as_slice(), *was_loaded)),
            },
            ops,
        )?;

        Ok((
            current_source_commit,
            current_generation,
            current_bundle_sha256,
            current_was_loaded,
            current_host_pid,
            target,
            reactivate_rollback_id,
            tx_id,
            backup_bundle_path,
            recovery,
        ))
    })();

    let (
        current_source_commit,
        current_generation,
        current_bundle_sha256,
        current_was_loaded,
        current_host_pid,
        target,
        reactivate_rollback_id,
        tx_id,
        backup_bundle_path,
        recovery,
    ) = setup?;

    let created_ms = now_ms_u64();
    let mut journal = AppTransactionJournal {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        transaction_id: tx_id.clone(),
        kind: AppTransactionKind::Rollback,
        state: AppTransactionState::InProgress,
        cutover_committed: false,
        from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        to_layout: ServiceLayout::SingleHostV1.as_str().to_owned(),
        app_bundle: AppBundleJournalState {
            app_path: paths.stable_app_bundle.to_string_lossy().into_owned(),
            staging_path: None,
            backup_path: Some(backup_bundle_path.to_string_lossy().into_owned()),
            old_bundle_sha256: Some(current_bundle_sha256),
            new_bundle_sha256: target.bare_binary_sha256.clone(),
            old_generation_id: Some(current_generation.clone()),
            new_generation_id: target.bare_generation_id.clone(),
            signing_certificate_fingerprint: String::new(),
            signing_designated_requirement: String::new(),
            rename_stage: AppBundleRenameStage::Staged,
            previous_owner_pid: current_host_pid,
            new_owner_pid: None,
            owner_launch_id: Some(paths.service_label.clone()),
        },
        recovery: Some(recovery),
        created_at_ms: created_ms,
        updated_at_ms: created_ms,
        detail: Some("verified pre-app bare target; beginning cross-layout restore".to_owned()),
        next_step: None,
    };
    if let Err(error) = persist_initial_journal(paths, &journal, ops) {
        return Err(format!(
            "cannot persist initial cross-layout bare restore journal {tx_id}: {error}"
        ));
    }

    enum BareRestoreApplyError {
        PreCommit(String),
        PostDbCommitJournalFailed(String),
    }

    let apply = (|| -> Result<(Option<u64>, bool), BareRestoreApplyError> {
        if current_was_loaded {
            journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)
                .map_err(BareRestoreApplyError::PreCommit)?;
            ops.stop_and_prove_exit(&paths.service_label, current_host_pid)
                .map_err(BareRestoreApplyError::PreCommit)?;
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(BareRestoreApplyError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::RenameOldToBackup)
            .map_err(BareRestoreApplyError::PreCommit)?;
        ops.rename_path(&paths.stable_app_bundle, &backup_bundle_path)
            .map_err(BareRestoreApplyError::PreCommit)?;
        sync_dir(&paths.applications_dir).map_err(BareRestoreApplyError::PreCommit)?;

        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal).map_err(BareRestoreApplyError::PreCommit)?;
        ops.checkpoint(AppTxFailurePoint::Plist)
            .map_err(BareRestoreApplyError::PreCommit)?;
        atomic_write_fsynced(&paths.plist, &target.bare_plist_bytes, 0o600)
            .map_err(BareRestoreApplyError::PreCommit)?;
        switch_current_generation_id(paths, &target.bare_generation_id)
            .map_err(BareRestoreApplyError::PreCommit)?;
        restore_app_layout_marker_bytes(paths, None).map_err(BareRestoreApplyError::PreCommit)?;
        let bare_desc = describe_service(Some(&target.bare_plist_bytes), paths)
            .map_err(BareRestoreApplyError::PreCommit)?;
        if bare_desc.kind != ServiceKind::Rust
            || bare_desc.layout != Some(ServiceLayout::SingleHostV1)
        {
            return Err(BareRestoreApplyError::PreCommit(
                "restored bare plist failed single_host_v1 validation".to_owned(),
            ));
        }

        let new_pid = if target.bare_was_loaded {
            journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)
                .map_err(BareRestoreApplyError::PreCommit)?;
            ops.checkpoint(AppTxFailurePoint::Start)
                .map_err(BareRestoreApplyError::PreCommit)?;
            ops.bootstrap(&paths.plist, &paths.service_label)
                .map_err(BareRestoreApplyError::PreCommit)?;

            ops.checkpoint(AppTxFailurePoint::Health)
                .map_err(BareRestoreApplyError::PreCommit)?;
            verify_stable_app_absence_or_reject(&paths.stable_app_bundle)
                .map_err(BareRestoreApplyError::PreCommit)?;
            ops.verify_single_owner_sidecars_absent(paths)
                .map_err(BareRestoreApplyError::PreCommit)?;
            let pid = ops
                .verify_precommit_candidate_host(
                    &bare_desc,
                    paths.port,
                    &paths.service_label,
                    &target.bare_generation_id,
                    &tx_id,
                )
                .map_err(BareRestoreApplyError::PreCommit)?;
            if current_host_pid == Some(pid) {
                return Err(BareRestoreApplyError::PreCommit(
                    "restored bare host unexpectedly kept previous App PID".to_owned(),
                ));
            }
            Some(pid)
        } else {
            ops.checkpoint(AppTxFailurePoint::Health)
                .map_err(BareRestoreApplyError::PreCommit)?;
            verify_stable_app_absence_or_reject(&paths.stable_app_bundle)
                .map_err(BareRestoreApplyError::PreCommit)?;
            None
        };

        if let Some((hw_bytes, hw_was_loaded)) = target.restore_health_watchdog.as_ref() {
            atomic_write_fsynced(&paths.health_watchdog_plist, hw_bytes, 0o600)
                .map_err(BareRestoreApplyError::PreCommit)?;
            if *hw_was_loaded && ops.label_loaded_state(&paths.health_watchdog_label) != Some(true)
            {
                ops.bootstrap(&paths.health_watchdog_plist, &paths.health_watchdog_label)
                    .map_err(BareRestoreApplyError::PreCommit)?;
            }
        }

        ops.checkpoint(AppTxFailurePoint::Commit)
            .map_err(BareRestoreApplyError::PreCommit)?;
        let rollback_reactivated = {
            let mut store = StateStore::open_in_dir(&paths.config_dir, "state")
                .map_err(BareRestoreApplyError::PreCommit)?;
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(current_generation.clone()),
                new_generation: Some(target.bare_generation_id.clone()),
                previous_source_commit: current_source_commit,
                new_source_commit: running_source_commit(paths.port),
                trigger: transition_trigger,
            };
            store
                .commit_cross_layout_bare_restore(
                    &target.source_rollback_id,
                    &current_generation,
                    &target.bare_generation_id,
                    &target.bare_binary_sha256,
                    reactivate_rollback_id.as_deref(),
                    transition.timestamp_ms,
                    &transition,
                    &tx_id,
                )
                .map_err(BareRestoreApplyError::PreCommit)?
        };
        ops.checkpoint(AppTxFailurePoint::AfterDbCommitBeforeJournal)
            .map_err(|journal_error| {
                BareRestoreApplyError::PostDbCommitJournalFailed(format!(
                    "cross-layout bare restore committed in state ledger but failed before terminal journal: {journal_error}"
                ))
            })?;
        Ok((new_pid, rollback_reactivated))
    })();

    let (new_pid, rollback_reactivated) = match apply {
        Ok(ok) => ok,
        Err(BareRestoreApplyError::PreCommit(error)) => {
            recover_pre_commit_from_journal(paths, &mut journal, ops, &error, false, None)?;
            return Err(format!(
                "cross-layout bare restore failed and current App generation was restored: {error}"
            ));
        }
        Err(BareRestoreApplyError::PostDbCommitJournalFailed(error)) => return Err(error),
    };

    // B2(b): Write terminal Committed journal directly (never write intermediate
    // InProgress + cutover_committed=true) so a restored v1.5.1 bare host exits
    // PrecommitHealthOnly cleanly via AdmitCommitted.
    journal.app_bundle.new_owner_pid = new_pid;
    journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
    journal.state = AppTransactionState::Committed;
    journal.cutover_committed = true;
    journal.updated_at_ms = now_ms_u64();
    journal.detail = Some("cross-layout bare restore verified and committed".to_owned());
    persist_terminal_journal(paths, &journal, ops)?;

    let cleanup_error = reap_terminal_artifacts(paths, &journal, ops).err();
    let evidence_recorded = StateStore::open_in_dir(&paths.config_dir, "state")
        .and_then(|store| {
            store.record_service_event(
                "restore_bare",
                "ok",
                Some(&target.bare_generation_id),
                now_ms_i64(),
                Some("single_host_v1"),
            )
        })
        .is_ok();
    if !paths.instance.is_named() {
        let _ = maybe_ensure_user_cli(paths);
    }
    let native_host_sync = if paths.instance.is_named() {
        false
    } else {
        crate::native_host_install::sync_owned_runtime_from_active()
            .map(|value| value.get("synced").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false)
    };

    let mut result = json!({
        "ok": true,
        "action": "restore_bare",
        "from_layout": ServiceLayout::SingleHostAppV1.as_str(),
        "layout": ServiceLayout::SingleHostV1.as_str(),
        "transaction_id": tx_id,
        "from_generation": current_generation,
        "to_generation": target.bare_generation_id,
        "host_pid": new_pid,
        "rollback_ready": rollback_reactivated,
        "evidence_recorded": evidence_recorded,
        "generation_transition_recorded": true,
        "tcc_reauthorization_warning": "Restoring bare single_host_v1 changes the launchd executable back to runtime/current/herdr-mcp; re-verify macOS Full Disk Access permissions if prompted.",
        "native_host_runtime_synced": native_host_sync,
    });
    if let Some(error) = cleanup_error {
        result["cleanup_pending"] = json!(true);
        result["cleanup_error"] = json!(error);
    }
    Ok(result)
}

/// Standalone `candidate` is never the launchd host a signed-App transaction
/// waits for. Refuse known overlapping work before cleanup, SQLite or listeners.
/// This is a point-in-time denial, not a writer lock or an admission certificate.
pub(crate) fn precheck_standalone_candidate(config: &Path, state: &Path) -> Result<(), String> {
    fn check(root: &Path) -> Result<(), String> {
        let txs = root.join("runtime").join(APP_TRANSACTIONS_DIR);
        let snapshot = read_active_app_transaction_snapshot_in(&txs).map_err(|e| {
            format_recovery_blocked_error(
                "journal_corrupt",
                None,
                None,
                &e,
                RECOVERY_FAILED_NEXT_STEP,
            )
        })?;
        let self_env_generation = env::var("HERDR_MCP_RUNTIME_GENERATION").ok();
        let self_pid = u64::from(std::process::id());
        // Do not erase a live, abandoned, failed or post-commit-finalizing transaction.
        // Standalone `candidate` is never the launchd service host (`expected_service_pid = None`).
        match evaluate_host_tx_admission(
            snapshot.as_ref(),
            root,
            self_pid,
            self_env_generation.as_deref(),
            None,
            HostAdmissionContext::Preflight,
        ) {
            HostTxAdmission::NoActiveTransaction | HostTxAdmission::AdmitTerminalCommitted => {
                Ok(())
            }
            HostTxAdmission::Refuse(error) => Err(error),
            HostTxAdmission::AdmitCommitted
            | HostTxAdmission::AdmitOldHost
            | HostTxAdmission::PrecommitHealthOnly { .. }
            | HostTxAdmission::NeedsPostCommitRecovery => Err(format_recovery_blocked_error(
                "precommit_candidate_not_admitted",
                snapshot.as_ref().map(|s| s.journal.transaction_id.as_str()),
                snapshot.as_ref().map(|s| s.journal.app_bundle.rename_stage),
                "standalone candidate is not the transaction's managed host and cannot start on a pending store",
                "leave the serving owner and transaction evidence intact",
            )),
        }
    }
    check(config)?;
    if state != config {
        check(state)?;
    }
    crate::updater::precheck_bridge_owner_takeover_paths(config, state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_signing_identity::app_bundle::{
        ObservedBundleSignature, bundle_code_resources_path, bundle_executable_path,
        executable_sha256, verify_app_bundle_with,
    };
    use crate::tcc_auth;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    include!("app_tx_writer_fence_tests.rs");
    include!("app_tx_auto_bridge_model.rs");
    include!("app_tx_worker_entry_tests.rs");

    static NEXT_TX_TEST: AtomicU64 = AtomicU64::new(0);

    fn isolated_root(tag: &str) -> PathBuf {
        let id = NEXT_TX_TEST.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("herdr-tcc3-{tag}-{}-{id}", std::process::id()))
    }

    fn fake_identity(hex_byte: &str) -> SignedIdentity {
        let fp = hex_byte.repeat(20);
        SignedIdentity {
            certificate_fingerprint: fp.clone(),
            designated_requirement: format!(
                "identifier \"{APP_BUNDLE_IDENTIFIER}\" and certificate leaf = H\"{fp}\""
            ),
            expires_at: u64::MAX,
        }
    }

    fn write_fake_code_resources(bundle_dir: &Path, identity: &SignedIdentity) {
        let sig_dir = bundle_dir.join("Contents").join("_CodeSignature");
        fs::create_dir_all(&sig_dir).unwrap();
        let exec_sha = executable_sha256(&bundle_executable_path(bundle_dir)).unwrap();
        let cdhash = exec_sha[..40].to_owned();
        let payload = format!(
            "fake-sig|{}|{}|{cdhash}",
            identity.certificate_fingerprint, identity.designated_requirement
        );
        fs::write(bundle_code_resources_path(bundle_dir), payload).unwrap();
    }

    fn read_fake_code_resources(bundle_dir: &Path) -> Result<(String, String), String> {
        let path = bundle_code_resources_path(bundle_dir);
        let raw = fs::read_to_string(&path).map_err(|e| format!("missing CodeResources: {e}"))?;
        let mut parts = raw.split('|');
        let tag = parts.next();
        let _fp = parts.next();
        let dr = parts.next();
        let cdhash = parts.next();
        match (tag, dr, cdhash) {
            (Some("fake-sig"), Some(dr), Some(cdhash)) if parts.next().is_none() => {
                Ok((dr.to_owned(), cdhash.to_owned()))
            }
            _ => Err("invalid fake CodeResources".to_owned()),
        }
    }

    struct FakeState {
        expected_identity: SignedIdentity,
        signer_identity: SignedIdentity,
        sign_calls: usize,
        fda: bool,
        loaded: bool,
        pid: Option<u64>,
        next_pid: u64,
        running_generation: Option<String>,
        sidecars_present: bool,
        health_watchdog_loaded: bool,
        health_watchdog_loaded_unknown: bool,
        health_watchdog_stop_error: Option<String>,
        /// Simulates `launchctl print` being unavailable, so the label state is unknown.
        loaded_unknown: bool,
        fail_at: Option<AppTxFailurePoint>,
        stop_calls: Vec<(String, Option<u64>)>,
        bootstrap_calls: Vec<String>,
    }

    struct RealCandidateChild {
        child: std::process::Child,
        stdin: Option<std::process::ChildStdin>,
        expected_db_path: PathBuf,
        expected_ledger_before: std::collections::BTreeMap<String, Option<Vec<u8>>>,
        observed_precommit_503: bool,
        reaped: bool,
    }

    fn wait_child_exit_bounded(
        child: &mut std::process::Child,
        timeout: std::time::Duration,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("poll child pid={} failed: {e}", child.id()))?
            {
                return Ok(Some(status));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn stop_real_candidate_child(active: &mut RealCandidateChild) -> Result<(), String> {
        let pid = active.child.id();
        drop(active.stdin.take());
        if active.reaped {
            return Err(format!("host helper pid={pid} was already reaped"));
        }
        let graceful = std::time::Duration::from_secs(3);
        if let Some(status) = wait_child_exit_bounded(&mut active.child, graceful)? {
            active.reaped = true;
            if !status.success() {
                return Err(format!("host helper pid={pid} failed: {status}"));
            }
            return Ok(());
        }
        let kill_err = active.child.kill().err();
        let kill_wait = std::time::Duration::from_secs(2);
        match wait_child_exit_bounded(&mut active.child, kill_wait) {
            Ok(Some(status)) => {
                active.reaped = true;
                Err(format!(
                    "host helper pid={pid} exceeded graceful shutdown deadline; terminated: {status}"
                ))
            }
            Ok(None) => {
                if let Some(err) = kill_err {
                    Err(format!(
                        "host helper pid={pid} exceeded graceful shutdown deadline and hung after kill error ({err})"
                    ))
                } else {
                    Err(format!(
                        "host helper pid={pid} exceeded graceful shutdown deadline and hung after kill"
                    ))
                }
            }
            Err(poll_err) => Err(format!(
                "host helper pid={pid} exceeded graceful shutdown deadline; {poll_err}"
            )),
        }
    }

    struct RealCandidateConfig {
        home: PathBuf,
        config_dir: PathBuf,
        applications_dir: PathBuf,
        instance: String,
        port: u16,
        expected_ledger_before: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    }

    type CheckpointHook = Box<dyn FnMut(&FakeAppTransactionOps, AppTxFailurePoint) + Send>;

    struct FakeAppTransactionOps {
        state: Mutex<FakeState>,
        fence_probe: Mutex<Option<FenceProbe>>,
        checkpoint_hook: Mutex<Option<CheckpointHook>>,
        extra_inprocess_fault: Mutex<Option<AppTxFailurePoint>>,
        cleanup_sync_fault: Mutex<Option<(AppTransactionKind, AppTransactionState, PathBuf)>>,
        preflight_probe: Mutex<Option<(&'static str, rusqlite::Connection)>>,
        real_candidate_config: Mutex<Option<RealCandidateConfig>>,
        real_candidate_child: Mutex<Option<RealCandidateChild>>,
    }

    impl Drop for FakeAppTransactionOps {
        fn drop(&mut self) {
            let slot = match self.real_candidate_child.get_mut() {
                Ok(slot) => slot,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(active) = slot.as_mut() {
                drop(active.stdin.take());
                if active.reaped {
                    return;
                }
                match active.child.try_wait() {
                    Ok(Some(_)) => {
                        active.reaped = true;
                    }
                    Ok(None) => {
                        let _ = active.child.kill();
                        let timeout = std::time::Duration::from_secs(2);
                        if matches!(
                            wait_child_exit_bounded(&mut active.child, timeout),
                            Ok(Some(_))
                        ) {
                            active.reaped = true;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
    }

    impl FakeAppTransactionOps {
        fn interleave_ledger_writer(&self, point: &str) -> Result<(), String> {
            let guard = self.preflight_probe.lock().unwrap();
            let Some((mode, conn)) = guard.as_ref() else {
                return Ok(());
            };
            let matched = matches!(
                (*mode, point),
                ("update-noop" | "update-reject", "preflight") | ("verify-reject", "verify")
            );
            if matched {
                conn.execute("INSERT INTO h3_external_ack(id) VALUES (42)", [])
                    .unwrap();
                if *mode != "update-noop" {
                    return Err("injected refusal after external commit".to_owned());
                }
            }
            Ok(())
        }

        fn new(identity: SignedIdentity) -> Self {
            Self {
                cleanup_sync_fault: Mutex::new(None),
                preflight_probe: Mutex::new(None),
                fence_probe: Mutex::new(None),
                checkpoint_hook: Mutex::new(None),
                extra_inprocess_fault: Mutex::new(None),
                real_candidate_config: Mutex::new(None),
                real_candidate_child: Mutex::new(None),
                state: Mutex::new(FakeState {
                    expected_identity: identity.clone(),
                    signer_identity: identity,
                    sign_calls: 0,
                    fda: false,
                    loaded: false,
                    pid: None,
                    next_pid: 1000,
                    running_generation: None,
                    sidecars_present: false,
                    health_watchdog_loaded: false,
                    health_watchdog_loaded_unknown: false,
                    health_watchdog_stop_error: None,
                    loaded_unknown: false,
                    fail_at: None,
                    stop_calls: Vec::new(),
                    bootstrap_calls: Vec::new(),
                }),
            }
        }
    }

    impl AppTransactionOps for FakeAppTransactionOps {
        fn first_app_fda(&self, _executable: &Path) -> bool {
            self.state.lock().unwrap().fda
        }
        fn expected_identity(&self, _config_dir: &Path) -> Result<SignedIdentity, String> {
            Ok(self.state.lock().unwrap().expected_identity.clone())
        }

        fn sign_and_verify_bundle(
            &self,
            _config_dir: &Path,
            bundle_dir: &Path,
            expected: &SignedIdentity,
        ) -> Result<VerifiedAppBundle, String> {
            let signer = {
                let mut guard = self.state.lock().unwrap();
                guard.sign_calls += 1;
                guard.signer_identity.clone()
            };
            write_fake_code_resources(bundle_dir, &signer);
            self.verify_bundle(bundle_dir, expected, None, None)
        }

        fn verify_bundle(
            &self,
            bundle_dir: &Path,
            expected: &SignedIdentity,
            expected_manifest_sha256: Option<&str>,
            expected_executable_sha256: Option<&str>,
        ) -> Result<VerifiedAppBundle, String> {
            if expected_manifest_sha256.is_some() {
                self.interleave_ledger_writer("verify")?;
            }
            verify_app_bundle_with(
                bundle_dir,
                expected,
                expected_manifest_sha256,
                expected_executable_sha256,
                |bundle, _expected| {
                    let (dr, cdhash) = read_fake_code_resources(bundle)?;
                    Ok(ObservedBundleSignature {
                        identifier: APP_BUNDLE_IDENTIFIER.to_owned(),
                        executable: bundle_executable_path(bundle),
                        cdhash,
                        designated_requirement: dr,
                        info_plist_bound: true,
                        sealed_resources: true,
                        adhoc: false,
                    })
                },
            )
        }

        fn label_loaded_state(&self, label: &str) -> Option<bool> {
            let guard = self.state.lock().unwrap();
            if label.ends_with(".health-watchdog") {
                if guard.health_watchdog_loaded_unknown {
                    None
                } else {
                    Some(guard.health_watchdog_loaded)
                }
            } else if guard.loaded_unknown {
                None
            } else {
                Some(guard.loaded)
            }
        }

        fn service_pid(&self, label: &str) -> Option<u64> {
            let guard = self.state.lock().unwrap();
            if label.ends_with(".health-watchdog") {
                guard.health_watchdog_loaded.then_some(9001)
            } else {
                guard.pid
            }
        }

        fn stop_and_prove_exit(
            &self,
            label: &str,
            expected_pid: Option<u64>,
        ) -> Result<(), String> {
            if label.ends_with(".health-watchdog") {
                let mut guard = self.state.lock().unwrap();
                guard.stop_calls.push((label.to_owned(), expected_pid));
                if let Some(error) = guard.health_watchdog_stop_error.clone() {
                    return Err(error);
                }
                guard.health_watchdog_loaded = false;
                return Ok(());
            }
            if let Some(p) = self.fence_probe.lock().unwrap().as_mut() {
                p.reach("owner", expected_pid, false);
            }
            {
                let mut child_guard = self.real_candidate_child.lock().unwrap();
                if let Some(active) = child_guard.as_mut() {
                    stop_real_candidate_child(active)?;
                    *child_guard = None;
                }
            }
            let mut guard = self.state.lock().unwrap();
            guard.stop_calls.push((label.to_owned(), expected_pid));
            if expected_pid.is_some() && guard.pid != expected_pid {
                return Err("fake launchd PID mismatch during stop".to_owned());
            }
            guard.loaded = false;
            guard.pid = None;
            guard.running_generation = None;
            Ok(())
        }

        fn bootstrap(&self, plist: &Path, label: &str) -> Result<(), String> {
            let bytes = fs::read(plist).map_err(|e| format!("missing plist: {e}"))?;
            if label.ends_with(".health-watchdog") {
                if !health_watchdog_is_owned(Some(&bytes), label)? {
                    return Err("fake bootstrap rejected unowned health watchdog plist".to_owned());
                }
                let mut guard = self.state.lock().unwrap();
                guard.health_watchdog_loaded = true;
                guard.bootstrap_calls.push(label.to_owned());
                return Ok(());
            }
            let val = PlistValue::from_reader(Cursor::new(&bytes)).map_err(|e| e.to_string())?;
            let dict = val.as_dictionary().ok_or("plist not dict")?;
            let prog = dict
                .get("ProgramArguments")
                .and_then(PlistValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(PlistValue::as_string)
                .ok_or("missing ProgramArguments[0]")?;
            let env_vars = dict
                .get("EnvironmentVariables")
                .and_then(PlistValue::as_dictionary)
                .ok_or("missing EnvironmentVariables in plist")?;
            let gen_id = env_vars
                .get("HERDR_MCP_RUNTIME_GENERATION")
                .and_then(PlistValue::as_string)
                .ok_or("missing generation in plist")?
                .to_owned();
            let service_layout = env_vars
                .get("HERDR_MCP_SERVICE_LAYOUT")
                .and_then(PlistValue::as_string)
                .unwrap_or("single_host_app_v1")
                .to_owned();
            if !Path::new(prog).is_file() {
                return Err(format!("plist target executable missing: {prog}"));
            }
            let real_cfg = self
                .real_candidate_config
                .lock()
                .unwrap()
                .as_ref()
                .map(|c| {
                    (
                        c.home.clone(),
                        c.config_dir.clone(),
                        c.applications_dir.clone(),
                        c.instance.clone(),
                        c.port,
                        c.expected_ledger_before.clone(),
                    )
                });
            if let Some((home, config_dir, apps_dir, instance, port, expected_ledger_before)) =
                real_cfg
            {
                if self.real_candidate_child.lock().unwrap().is_some() {
                    return Err("previous host helper was not reaped".to_owned());
                }
                let tx_dir = config_dir.join("runtime").join(APP_TRANSACTIONS_DIR);
                let journal = read_active_app_transaction_in(&tx_dir)?
                    .ok_or_else(|| "bootstrap missing active app transaction journal".to_owned())?;
                let is_candidate = !journal.cutover_committed
                    && journal.state == AppTransactionState::InProgress
                    && journal.app_bundle.rename_stage == AppBundleRenameStage::Bootstrapped
                    && journal.app_bundle.new_generation_id == gen_id;
                let is_restored_old = !journal.cutover_committed
                    && journal.state == AppTransactionState::RollingBack
                    && journal.app_bundle.old_generation_id.as_deref() == Some(gen_id.as_str())
                    && journal.app_bundle.new_generation_id != gen_id;
                if !is_candidate && !is_restored_old {
                    return Err(format!("bad bootstrap ({gen_id}): {journal:?}"));
                }
                let expect_commit_abort = is_candidate
                    && self.state.lock().unwrap().fail_at == Some(AppTxFailurePoint::Commit);
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "--ignored",
                        "service_manager::macos::app_tx::tests::real_precommit_candidate_host_helper",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &home)
                    .env("TMPDIR", fs::canonicalize(std::env::temp_dir()).unwrap())
                    .env("HERDR_MCP_CONFIG_DIR", &config_dir)
                    .env("HERDR_MCP_STATE_DIR", &config_dir)
                    .env("HERDR_MCP_INSTANCE", &instance)
                    .env("HERDR_MCP_RUNTIME_BACKEND", "none")
                    .env("HERDR_MCP_RUNTIME_GENERATION", &gen_id)
                    .env("HERDR_MCP_SERVICE_LAYOUT", &service_layout)
                    .env("HERDR_MCP_CHILD_REGISTRY", "0")
                    .env("HERDR_MCP_TOKEN", "isolated-precommit-test-only")
                    .env("H3_PRECOMMIT_PORT", port.to_string())
                    .env("H3_PRECOMMIT_LABEL", label)
                    .env("H3_PRECOMMIT_APPS", &apps_dir)
                    .env("H3_PRECOMMIT_TX_ID", &journal.transaction_id)
                    .env(
                        "H3_PRECOMMIT_EXPECT_COMMIT_ABORT",
                        if expect_commit_abort { "1" } else { "0" },
                    )
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                    .map_err(|e| format!("cannot spawn real precommit candidate helper: {e}"))?;
                let pid = u64::from(child.id());
                let stdin = child.stdin.take();
                *self.real_candidate_child.lock().unwrap() = Some(RealCandidateChild {
                    child,
                    stdin,
                    expected_db_path: config_dir.join("state.db"),
                    expected_ledger_before,
                    observed_precommit_503: false,
                    reaped: false,
                });
                let mut guard = self.state.lock().unwrap();
                guard.loaded = true;
                guard.pid = Some(pid);
                guard.running_generation = Some(gen_id);
                guard.bootstrap_calls.push(label.to_owned());
                return Ok(());
            }
            let mut guard = self.state.lock().unwrap();
            guard.loaded = true;
            let pid = guard.next_pid;
            guard.next_pid += 1;
            guard.pid = Some(pid);
            guard.running_generation = Some(gen_id);
            guard.bootstrap_calls.push(label.to_owned());
            Ok(())
        }

        fn verify_running_host(
            &self,
            descriptor: &ServiceDescriptor,
            _port: u16,
            _label: &str,
            expected_generation: &str,
        ) -> Result<u64, String> {
            if descriptor.kind != ServiceKind::Rust
                || !descriptor.layout.is_some_and(ServiceLayout::is_single_host)
            {
                return Err("descriptor is not single_host".to_owned());
            }
            let guard = self.state.lock().unwrap();
            if !guard.loaded {
                return Err("fake host is not loaded".to_owned());
            }
            if guard.running_generation.as_deref() != Some(expected_generation) {
                return Err(format!(
                    "running generation {:?} != expected {expected_generation}",
                    guard.running_generation
                ));
            }
            guard.pid.ok_or_else(|| "fake host PID missing".to_owned())
        }

        fn verify_precommit_candidate_host(
            &self,
            descriptor: &ServiceDescriptor,
            port: u16,
            label: &str,
            expected_generation: &str,
            tx_id: &str,
        ) -> Result<u64, String> {
            let pid = self.verify_running_host(descriptor, port, label, expected_generation)?;
            let mut child_guard = self.real_candidate_child.lock().unwrap();
            let Some(active) = child_guard.as_mut() else {
                return Ok(pid);
            };
            if u64::from(active.child.id()) != pid {
                return Err(format!("child pid {} != {pid}", active.child.id()));
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_millis(800))
                .build()
                .map_err(|e| e.to_string())?;
            while std::time::Instant::now() < deadline {
                if let Some(status) = active
                    .child
                    .try_wait()
                    .map_err(|e| format!("poll child failed: {e}"))?
                {
                    active.reaped = true;
                    return Err(format!(
                        "precommit candidate child exited early with {status}"
                    ));
                }
                if let Some(health) = fetch_health_payload(port)
                    && host_precommit_health_matches(&health, expected_generation, pid, tx_id)
                {
                    let mcp_resp = client
                        .post(format!("http://127.0.0.1:{port}/mcp"))
                        .header("Authorization", "Bearer isolated-precommit-test-only")
                        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
                        .send()
                        .map_err(|e| format!("precommit /mcp probe failed: {e}"))?;
                    if mcp_resp.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE {
                        return Err(format!(
                            "precommit /mcp expected 503, got {}",
                            mcp_resp.status()
                        ));
                    }
                    let body: Value = mcp_resp
                        .json()
                        .map_err(|e| format!("precommit /mcp json parse failed: {e}"))?;
                    if body["error"] != "precommit_business_not_admitted" {
                        return Err(format!("unexpected precommit /mcp body: {body}"));
                    }
                    use std::os::unix::fs::PermissionsExt;
                    let db_mode = fs::symlink_metadata(&active.expected_db_path)
                        .map_err(|e| e.to_string())?
                        .permissions()
                        .mode()
                        & 0o777;
                    if db_mode != 0o640 {
                        return Err(format!(
                            "precommit candidate modified state.db permissions to {db_mode:o}"
                        ));
                    }
                    let db_dir = active.expected_db_path.parent().unwrap();
                    if snapshot_ledger_bytes(db_dir) != active.expected_ledger_before {
                        return Err("precommit candidate mutated state.db before Commit".to_owned());
                    }
                    active.observed_precommit_503 = true;
                    return Ok(pid);
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(format!(
                "real precommit candidate did not reach precommit health-only state on port {port}"
            ))
        }

        fn verify_single_owner_sidecars_absent(&self, _paths: &ServicePaths) -> Result<(), String> {
            self.interleave_ledger_writer("preflight")?;
            let guard = self.state.lock().unwrap();
            if guard.sidecars_present
                || guard.health_watchdog_loaded
                || guard.health_watchdog_loaded_unknown
            {
                return Err("sidecar still loaded".to_owned());
            }
            Ok(())
        }

        fn verify_non_health_watchdog_sidecars_absent(
            &self,
            _paths: &ServicePaths,
        ) -> Result<(), String> {
            self.interleave_ledger_writer("preflight")?;
            if self.state.lock().unwrap().sidecars_present {
                return Err("sidecar still loaded".to_owned());
            }
            Ok(())
        }

        fn sync_cleanup_parent(
            &self,
            journal: &AppTransactionJournal,
            parent: &Path,
        ) -> Result<(), String> {
            if self
                .cleanup_sync_fault
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(k, s, p)| *k == journal.kind && *s == journal.state && p == parent)
            {
                return Err("injected cleanup fsync".to_owned());
            }
            sync_dir(parent)
        }
        fn checkpoint(&self, point: AppTxFailurePoint) -> Result<(), String> {
            if point == AppTxFailurePoint::RenameOldToBackup
                && let Some(p) = self.fence_probe.lock().unwrap().as_mut()
            {
                p.reach("external", None, self.state.lock().unwrap().pid.is_none());
            }
            if point == AppTxFailurePoint::Health
                && let Some(p) = self.fence_probe.lock().unwrap().as_mut()
                && p.role == "candidate"
            {
                let j =
                    read_active_app_transaction(&p.paths)?.ok_or("missing candidate journal")?;
                assert!(
                    !j.cutover_committed
                        && j.app_bundle.rename_stage == AppBundleRenameStage::Bootstrapped
                );
                assert_eq!(
                    self.state.lock().unwrap().running_generation.as_deref(),
                    Some(j.app_bundle.new_generation_id.as_str())
                );
                p.reach("candidate", None, true);
            }
            let maybe_hook = self.checkpoint_hook.lock().unwrap().take();
            if let Some(mut hook) = maybe_hook {
                hook(self, point);
                let mut slot = self.checkpoint_hook.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(hook);
                }
            }
            if self.state.lock().unwrap().fail_at == Some(point)
                || *self.extra_inprocess_fault.lock().unwrap() == Some(point)
            {
                return Err(format!("injected failure at {point:?}"));
            }
            Ok(())
        }
    }

    struct RootCleanup(PathBuf);

    impl Drop for RootCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestEnv {
        root: PathBuf,
        paths: ServicePaths,
        lease: ServiceMutationLease,
        _cleanup: RootCleanup,
        ops: FakeAppTransactionOps,
        bin_b: PathBuf,
        gen_a: String,
        manifest_a: String,
        plist_a: Vec<u8>,
        marker_a: Vec<u8>,
    }

    fn setup_active_app_env(tag: &str) -> TestEnv {
        let root = isolated_root(tag);
        let home = root.join("home");
        let config_dir = root.join("config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
        let bin_a = root.join("source-a");
        let bin_b = root.join("source-b");
        fs::copy("/usr/bin/true", &bin_a).unwrap();
        fs::copy("/usr/bin/false", &bin_b).unwrap();
        fs::set_permissions(&bin_a, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_b, fs::Permissions::from_mode(0o755)).unwrap();

        let seq = NEXT_TX_TEST.fetch_add(1, Ordering::Relaxed);
        let instance = InstanceId::parse(&format!("tcc3s3-{seq}")).unwrap();
        let paths = ServicePaths::for_values(
            instance,
            home,
            config_dir.clone(),
            bin_a.clone(),
            bin_a.clone(),
            root.join("herdr.sock"),
        );
        let identity = fake_identity("AA");
        let ops = FakeAppTransactionOps::new(identity.clone());
        let staged_a = stage_app_bundle_update(&paths, &bin_a, "1.5.0", &ops).unwrap();
        let gen_a = staged_a.generation_id.clone();
        let manifest_a = staged_a.verified.manifest_sha256.clone();
        archive_app_bundle_generation(
            &paths,
            &gen_a,
            &staged_a.staging_bundle_path,
            &staged_a.verified,
            &staged_a.tx_id,
            &ops,
        )
        .unwrap();
        fs::rename(&staged_a.staging_bundle_path, &paths.stable_app_bundle).unwrap();
        switch_current_generation_id(&paths, &gen_a).unwrap();
        let marker = layout_marker_from_verified(&paths, &gen_a, &staged_a.verified);
        write_app_layout_marker(&paths, &marker).unwrap();
        let marker_a = fs::read(app_layout_marker_path(&paths)).unwrap();

        let mut env = BTreeMap::new();
        env.insert(
            "HERDR_MCP_TOKEN".to_owned(),
            "test-token-do-not-leak".to_owned(),
        );
        env.insert("HERDR_MCP_HOST".to_owned(), "127.0.0.1".to_owned());
        env.insert("HERDR_MCP_PORT".to_owned(), paths.port.to_string());
        env.insert("HERDR_MCP_RUNTIME_GENERATION".to_owned(), gen_a.clone());
        env.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
        let plist_a =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostAppV1).unwrap();
        atomic_write_fsynced(&paths.plist, &plist_a, 0o600).unwrap();

        let mut store = StateStore::open_in_dir(&paths.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &gen_a,
                &paths.generation_app_executable(&gen_a).to_string_lossy(),
                &manifest_a,
                "test-seed",
                1000,
            )
            .unwrap();
        store.activate_runtime_generation(&gen_a, 1001).unwrap();
        ops.bootstrap(&paths.plist, &paths.service_label).unwrap();
        ops.state.lock().unwrap().sign_calls = 0;

        let lease = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let cleanup = RootCleanup(root.clone());
        TestEnv {
            root,
            paths,
            lease,
            _cleanup: cleanup,
            ops,
            bin_b,
            gen_a,
            manifest_a,
            plist_a,
            marker_a,
        }
    }

    fn sibling_temp_entries(applications_dir: &Path) -> Vec<String> {
        fs::read_dir(applications_dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                (name.starts_with(&format!(".{APP_BUNDLE_NAME}."))).then_some(name)
            })
            .collect()
    }

    fn snapshot_dir_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let mut entries: Vec<_> = fs::read_dir(cur)
                .unwrap()
                .map(|entry| entry.unwrap())
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                assert!(
                    !meta.file_type().is_symlink(),
                    "unexpected symlink in bundle {}",
                    path.display()
                );
                if meta.is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path.strip_prefix(root).unwrap().to_path_buf();
                    out.insert(rel, fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    fn snapshot_ledger_bytes(config_dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        STATE_LEDGER_FILES
            .iter()
            .map(|name| {
                let path = config_dir.join(name);
                let bytes = match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        assert!(!meta.file_type().is_symlink() && meta.is_file());
                        Some(fs::read(&path).unwrap())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("cannot inspect {}: {error}", path.display()),
                };
                ((*name).to_owned(), bytes)
            })
            .collect()
    }

    struct CrashedUpdateSeed {
        env: TestEnv,
        bundle_a_bytes: BTreeMap<PathBuf, Vec<u8>>,
        ledger_a_bytes: BTreeMap<String, Option<Vec<u8>>>,
        bundle_b_bytes: BTreeMap<PathBuf, Vec<u8>>,
        plist_b: Vec<u8>,
        marker_b: Vec<u8>,
        gen_b: String,
        manifest_b: String,
        tx_id: String,
        fresh_ops: FakeAppTransactionOps,
    }

    /// Execute the real update transaction steps up to `target_stage` (persisting
    /// `active.json` before acting, and optionally executing that stage's action
    /// if `after_action` is true), then abandon the process without running
    /// in-process recovery, returning a fresh `FakeAppTransactionOps` reflecting the
    /// crashed launchd state.
    fn seed_crashed_update(
        tag: &str,
        target_stage: AppBundleRenameStage,
        after_action: bool,
    ) -> CrashedUpdateSeed {
        seed_crashed_update_with_payload(tag, target_stage, after_action, None)
    }

    fn seed_crashed_update_with_payload(
        tag: &str,
        target_stage: AppBundleRenameStage,
        after_action: bool,
        payload: Option<&Path>,
    ) -> CrashedUpdateSeed {
        let env = setup_active_app_env(tag);
        let bundle_a_bytes = snapshot_dir_bytes(&env.paths.stable_app_bundle);
        let ledger_a_bytes = snapshot_ledger_bytes(&env.paths.config_dir);
        let ledger_snapshot = capture_state_ledger_in_memory(&env.paths.config_dir).unwrap();
        let existing_bytes = fs::read(&env.paths.plist).unwrap();
        let existing = describe_service(Some(&existing_bytes), &env.paths).unwrap();
        let previous_current = current_target(&env.paths).unwrap().unwrap();
        let old_pid = env.ops.service_pid(&env.paths.service_label).unwrap();

        let staged =
            stage_app_bundle_update(&env.paths, payload.unwrap_or(&env.bin_b), "1.5.1", &env.ops)
                .unwrap();
        let gen_b = staged.generation_id.clone();
        let manifest_b = staged.verified.manifest_sha256.clone();
        let bundle_b_bytes = snapshot_dir_bytes(&staged.staging_bundle_path);
        archive_app_bundle_generation(
            &env.paths,
            &gen_b,
            &staged.staging_bundle_path,
            &staged.verified,
            &staged.tx_id,
            &env.ops,
        )
        .unwrap();

        let now = now_ms_i64();
        let new_plist = build_updated_app_plist(&env.paths, &existing, &gen_b).unwrap();
        let new_marker = layout_marker_from_verified(&env.paths, &gen_b, &staged.verified);
        let mut marker_b = serde_json::to_vec_pretty(&new_marker).unwrap();
        marker_b.push(b'\n');
        let server_backup = backup_bytes(&env.paths, "rust-server", &existing_bytes).unwrap();
        let server_backup_file = Path::new(&server_backup)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let rollback_id = format!("rb-{now}-rust-crash");
        let recovery = persist_tx_snapshot(
            &env.paths,
            &staged.tx_id,
            &existing_bytes,
            &new_plist,
            Some(&env.marker_a),
            &previous_current,
            true,
            true,
            Some(&ledger_snapshot),
            false,
            &staged.verified.executable_sha256,
            Some(&rollback_id),
            Some(&server_backup_file),
            HealthWatchdogSnapshotInput::default(),
            &env.ops,
        )
        .unwrap();
        {
            let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
            let archived_exec = env.paths.generation_app_executable(&gen_b);
            store
                .stage_runtime_generation(
                    &gen_b,
                    &archived_exec.to_string_lossy(),
                    &manifest_b,
                    "host-app-update",
                    now,
                )
                .unwrap();
            store
                .prepare_service_rollback(&ServiceRollbackRecord {
                    rollback_id: rollback_id.clone(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: gen_b.clone(),
                    server_plist_backup: Some(server_backup),
                    watchdog_plist_backup: None,
                    previous_current_target: Some(previous_current.to_string_lossy().into_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: now,
                    state: "prepared".to_owned(),
                })
                .unwrap();
        }

        let backup_bundle_path = sibling_backup_path(&env.paths, &staged.tx_id);
        let created_ms = now_ms_u64();
        let mut journal = AppTransactionJournal {
            schema_version: APP_METADATA_SCHEMA_VERSION,
            transaction_id: staged.tx_id.clone(),
            kind: AppTransactionKind::Update,
            state: AppTransactionState::InProgress,
            cutover_committed: false,
            from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
            to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
            app_bundle: AppBundleJournalState {
                app_path: env.paths.stable_app_bundle.to_string_lossy().into_owned(),
                staging_path: Some(staged.staging_bundle_path.to_string_lossy().into_owned()),
                backup_path: Some(backup_bundle_path.to_string_lossy().into_owned()),
                old_bundle_sha256: Some(env.manifest_a.clone()),
                new_bundle_sha256: manifest_b.clone(),
                old_generation_id: Some(env.gen_a.clone()),
                new_generation_id: gen_b.clone(),
                signing_certificate_fingerprint: staged
                    .verified
                    .identity
                    .certificate_fingerprint
                    .clone(),
                signing_designated_requirement: staged
                    .verified
                    .identity
                    .designated_requirement
                    .clone(),
                rename_stage: AppBundleRenameStage::Staged,
                previous_owner_pid: Some(old_pid),
                new_owner_pid: None,
                owner_launch_id: Some(env.paths.service_label.clone()),
            },
            recovery: Some(recovery),
            created_at_ms: created_ms,
            updated_at_ms: created_ms,
            detail: Some("simulated crash seed".to_owned()),
            next_step: None,
        };
        write_app_transaction_journal(&env.paths, &journal).unwrap();

        let fresh_ops = FakeAppTransactionOps::new(fake_identity("AA"));
        {
            let mut guard = fresh_ops.state.lock().unwrap();
            guard.loaded = true;
            guard.pid = Some(old_pid);
            guard.next_pid = 2000;
            guard.running_generation = Some(env.gen_a.clone());
        }

        let stop_if_done = |ops: &FakeAppTransactionOps| {
            let mut guard = ops.state.lock().unwrap();
            guard.loaded = false;
            guard.pid = None;
            guard.running_generation = None;
        };

        if target_stage == AppBundleRenameStage::Staged {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if target_stage == AppBundleRenameStage::OldHostStopped {
            if after_action {
                stop_if_done(&fresh_ops);
            }
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }
        stop_if_done(&fresh_ops);

        journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if target_stage == AppBundleRenameStage::OldMovedToBackup && !after_action {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }
        fs::rename(&env.paths.stable_app_bundle, &backup_bundle_path).unwrap();
        if target_stage == AppBundleRenameStage::OldMovedToBackup {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::NewMovedToStable;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if target_stage == AppBundleRenameStage::NewMovedToStable && !after_action {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }
        fs::rename(&staged.staging_bundle_path, &env.paths.stable_app_bundle).unwrap();
        if target_stage == AppBundleRenameStage::NewMovedToStable {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if target_stage == AppBundleRenameStage::PlistAndCurrentUpdated && !after_action {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }
        atomic_write_fsynced(&env.paths.plist, &new_plist, 0o600).unwrap();
        switch_current_generation_id(&env.paths, &gen_b).unwrap();
        write_app_layout_marker(&env.paths, &new_marker).unwrap();
        if target_stage == AppBundleRenameStage::PlistAndCurrentUpdated {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }

        journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if target_stage == AppBundleRenameStage::Bootstrapped && !after_action {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }
        fresh_ops
            .bootstrap(&env.paths.plist, &env.paths.service_label)
            .unwrap();
        if target_stage == AppBundleRenameStage::Bootstrapped {
            return CrashedUpdateSeed {
                env,
                bundle_a_bytes,
                ledger_a_bytes,
                bundle_b_bytes,
                plist_b: new_plist,
                marker_b,
                gen_b,
                manifest_b,
                tx_id: staged.tx_id,
                fresh_ops,
            };
        }

        // Committed (post-commit, before deferred GC & terminal Committed state).
        {
            let mut store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(env.gen_a.clone()),
                new_generation: Some(gen_b.clone()),
                previous_source_commit: None,
                new_source_commit: None,
                trigger: crate::qualification::generation_trigger("service_install"),
            };
            store
                .activate_runtime_generation_with_transition(
                    &gen_b,
                    Some(&rollback_id),
                    transition.timestamp_ms,
                    &transition,
                )
                .unwrap();
            store
                .record_app_tx_commit_ownership_for_test(
                    &crate::state_store::AppTxCommitOwnershipRecord {
                        transaction_id: staged.tx_id.clone(),
                        kind: "update".to_owned(),
                        generation_id: gen_b.clone(),
                        rollback_id: Some(rollback_id.clone()),
                    },
                )
                .unwrap();
        }
        journal.app_bundle.new_owner_pid = fresh_ops.service_pid(&env.paths.service_label);
        journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        journal.state = AppTransactionState::InProgress;
        journal.cutover_committed = true;
        write_app_transaction_journal(&env.paths, &journal).unwrap();
        if !after_action {
            // Simulate host also dying right after commit so recovery must bootstrap B.
            stop_if_done(&fresh_ops);
        }

        CrashedUpdateSeed {
            env,
            bundle_a_bytes,
            ledger_a_bytes,
            bundle_b_bytes,
            plist_b: new_plist,
            marker_b,
            gen_b,
            manifest_b,
            tx_id: staged.tx_id,
            fresh_ops,
        }
    }

    fn setup_first_app_env(tag: &str) -> TestEnv {
        setup_first_app_env_with_layout(tag, ServiceLayout::SingleHostV1)
    }

    fn setup_first_app_env_with_layout(tag: &str, layout: ServiceLayout) -> TestEnv {
        let env = setup_active_app_env(tag);
        let descriptor = describe_service(Some(&env.plist_a), &env.paths).unwrap();
        let bare = encode_service_plist_for_layout(&env.paths, &descriptor.env, layout).unwrap();
        fs::write(&env.paths.plist, bare).unwrap();
        fs::remove_dir_all(&env.paths.stable_app_bundle).unwrap();
        fs::remove_file(app_layout_marker_path(&env.paths)).unwrap();
        env
    }

    #[test]
    fn first_app_tcc_stages_then_switches_after_owner_grant() {
        let env = setup_first_app_env("first-grant");
        let update =
            || run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        assert!(update().unwrap_err().contains("authorization_required"));
        assert!(
            first_grant::pending_first_app_bundle(&env.paths.config_dir, &env.paths.home)
                .unwrap()
                .unwrap()
                .bundle
                .is_dir()
        );
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let result = update().unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["rollback_ready"], false);
        assert_ne!(result["generation"], env.gen_a);
    }

    #[test]
    fn first_app_tcc_denial_or_revocation_preserves_running_generation() {
        let env = setup_first_app_env("first-denied");
        let before = fs::read(&env.paths.plist).unwrap();
        let pointer = current_target(&env.paths).unwrap();
        let pid = env.ops.service_pid(&env.paths.service_label);
        let update =
            || run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        assert!(update().unwrap_err().contains("authorization_required"));
        assert!(first_grant::confirm(&env.paths, &env.ops).is_err());
        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        env.ops.state.lock().unwrap().fda = false;
        assert!(update().unwrap_err().contains("authorization_required"));
        assert_eq!(current_target(&env.paths).unwrap(), pointer);
        assert_eq!(env.ops.service_pid(&env.paths.service_label), pid);
        assert_eq!(fs::read(&env.paths.plist).unwrap(), before);
        assert!(!env.paths.stable_app_bundle.exists());
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
    }

    #[test]
    fn host_migrate_first_split_to_app_pauses_then_switches_after_verified_grant() {
        let env =
            setup_first_app_env_with_layout("migrate-first-grant", ServiceLayout::SplitCandidateV1);
        let before_plist = fs::read(&env.paths.plist).unwrap();
        let before_current = current_target(&env.paths).unwrap();
        let before_pid = env.ops.service_pid(&env.paths.service_label);
        assert!(migrate::should_pause_for_first_app_grant(false, || Ok(true)).unwrap());

        let first = stage_app_bundle_update(&env.paths, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(
            first_grant::require(&env.paths, &env.gen_a, &first, &env.ops).unwrap_err(),
            tcc_auth::FIRST_APP_GRANT_REQUIRED
        );
        first.cleanup();
        assert_eq!(fs::read(&env.paths.plist).unwrap(), before_plist);
        assert_eq!(current_target(&env.paths).unwrap(), before_current);
        assert_eq!(env.ops.service_pid(&env.paths.service_label), before_pid);
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());

        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();

        // The migration executor has already admitted the App transaction by this
        // point. Model its target-layout handoff before invoking the real app
        // transaction with the fake owner operations.
        let staged = stage_app_bundle_update(&env.paths, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let descriptor = describe_service(Some(&before_plist), &env.paths).unwrap();
        let app_plist = encode_service_plist_for_layout(
            &env.paths,
            &descriptor.env,
            ServiceLayout::SingleHostV1,
        )
        .unwrap();
        fs::write(&env.paths.plist, app_plist).unwrap();
        let result = commit_staged_app_bundle_update(&env.paths, &env.lease, staged, &env.ops);
        assert!(
            result.is_ok(),
            "verified first grant must allow App cutover: {result:?}"
        );
        assert_eq!(
            describe_service(Some(&fs::read(&env.paths.plist).unwrap()), &env.paths)
                .unwrap()
                .layout,
            Some(ServiceLayout::SingleHostAppV1)
        );
        assert_ne!(current_target(&env.paths).unwrap(), before_current);
        assert!(!env.ops.state.lock().unwrap().stop_calls.is_empty());
    }

    #[test]
    fn host_migrate_split_first_grant_denial_or_revocation_keeps_old_host() {
        let env = setup_first_app_env_with_layout(
            "migrate-first-denied",
            ServiceLayout::SplitCandidateV1,
        );
        let before_plist = fs::read(&env.paths.plist).unwrap();
        let before_current = current_target(&env.paths).unwrap();
        let before_pid = env.ops.service_pid(&env.paths.service_label);
        assert!(migrate::should_pause_for_first_app_grant(false, || Ok(true)).unwrap());

        let first = stage_app_bundle_update(&env.paths, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(
            first_grant::require(&env.paths, &env.gen_a, &first, &env.ops).unwrap_err(),
            tcc_auth::FIRST_APP_GRANT_REQUIRED
        );
        first.cleanup();
        assert!(first_grant::confirm(&env.paths, &env.ops).is_err());

        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        env.ops.state.lock().unwrap().fda = false;
        let retry = stage_app_bundle_update(&env.paths, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(
            first_grant::require(&env.paths, &env.gen_a, &retry, &env.ops).unwrap_err(),
            tcc_auth::FIRST_APP_GRANT_REQUIRED
        );
        retry.cleanup();

        assert_eq!(fs::read(&env.paths.plist).unwrap(), before_plist);
        assert_eq!(current_target(&env.paths).unwrap(), before_current);
        assert_eq!(env.ops.service_pid(&env.paths.service_label), before_pid);
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        assert!(!env.paths.stable_app_bundle.exists());
    }

    #[test]
    fn ordinary_split_migration_does_not_use_first_app_grant_gate() {
        let env = setup_first_app_env_with_layout(
            "migrate-split-ordinary",
            ServiceLayout::SplitCandidateV1,
        );
        let before = fs::read(&env.paths.plist).unwrap();
        assert!(!migrate::should_pause_for_first_app_grant(false, || Ok(false)).unwrap());
        assert!(
            !migrate::should_pause_for_first_app_grant(true, || Err(
                "malformed retired record".to_owned()
            ))
            .unwrap()
        );
        assert_eq!(fs::read(&env.paths.plist).unwrap(), before);
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        assert_eq!(
            migrate::tcc_next_step_for_target(true),
            tcc_auth::TCC_GRANT_NEXT_STEP
        );
        assert_eq!(
            migrate::tcc_next_step_for_target(false),
            tcc_auth::TCC_REAUTH_NEXT_STEP
        );
    }

    fn setup_bare_single_host_env(tag: &str, with_committed_journal: bool) -> TestEnv {
        let root = isolated_root(tag);
        let home = root.join("home");
        let config_dir = root.join("config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
        let bin_a = root.join("source-a");
        let bin_b = root.join("source-b");
        fs::copy("/usr/bin/true", &bin_a).unwrap();
        fs::copy("/usr/bin/false", &bin_b).unwrap();
        fs::set_permissions(&bin_a, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_b, fs::Permissions::from_mode(0o755)).unwrap();

        let seq = NEXT_TX_TEST.fetch_add(1, Ordering::Relaxed);
        let instance = InstanceId::parse(&format!("tcc3s3-{seq}")).unwrap();
        let mut paths = ServicePaths::for_values(
            instance,
            home,
            config_dir.clone(),
            bin_a.clone(),
            bin_a.clone(),
            root.join("herdr.sock"),
        );
        let prepared = prepare_generation(&paths).unwrap();
        let gen_a = prepared.generation_id.clone();
        switch_current_generation_id(&paths, &gen_a).unwrap();
        paths.orchestrator_binary = prepared.binary.clone();

        let mut env_map = BTreeMap::new();
        env_map.insert(
            "HERDR_MCP_TOKEN".to_owned(),
            "test-token-do-not-leak".to_owned(),
        );
        env_map.insert("HERDR_MCP_HOST".to_owned(), "127.0.0.1".to_owned());
        env_map.insert("HERDR_MCP_PORT".to_owned(), paths.port.to_string());
        env_map.insert("HERDR_MCP_RUNTIME_GENERATION".to_owned(), gen_a.clone());
        env_map.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
        let plist_a =
            encode_service_plist_for_layout(&paths, &env_map, ServiceLayout::SingleHostV1).unwrap();
        atomic_write_fsynced(&paths.plist, &plist_a, 0o600).unwrap();

        let mut store = StateStore::open_in_dir(&paths.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &gen_a,
                &prepared.binary.to_string_lossy(),
                &prepared.sha256,
                "test-seed",
                1000,
            )
            .unwrap();
        store.activate_runtime_generation(&gen_a, 1001).unwrap();

        let lease = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        if with_committed_journal {
            let inv =
                crate::migration_journal::tests::synthetic_valid_inventory("rust-prev000000000001");
            let opened = crate::migration_journal::executor::open_planned(
                &paths.config_dir,
                &lease,
                &gen_a,
                &inv,
                1_700_000_000_001,
            )
            .unwrap();
            let migration_id = opened.journal.migration_id;
            for step in [
                crate::single_host::MigrationStepKind::Inventory,
                crate::single_host::MigrationStepKind::StageGeneration,
                crate::single_host::MigrationStepKind::StageHostService,
                crate::single_host::MigrationStepKind::VerifyTccAuthorization,
                crate::single_host::MigrationStepKind::CutoverServices,
                crate::single_host::MigrationStepKind::VerifyPostCutover,
            ] {
                crate::migration_journal::executor::begin_step(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    step,
                    None,
                    1_700_000_000_002,
                )
                .unwrap();
                crate::migration_journal::executor::complete_step(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    step,
                    None,
                    1_700_000_000_003,
                )
                .unwrap();
            }
        }

        let identity = fake_identity("AA");
        let ops = FakeAppTransactionOps::new(identity);
        ops.bootstrap(&paths.plist, &paths.service_label).unwrap();
        ops.state.lock().unwrap().sign_calls = 0;
        TestEnv {
            root: root.clone(),
            paths,
            lease,
            _cleanup: RootCleanup(root),
            ops,
            bin_b,
            gen_a,
            manifest_a: prepared.sha256,
            plist_a,
            marker_a: Vec::new(),
        }
    }

    #[test]
    fn nonbridge_opt_in_and_explicit_app_branch_guards() {
        // 1. Without --app, read-only TCC / pending status never creates local-signing-identity.json.
        let bare = setup_bare_single_host_env("optin-bare", false);
        let id_path = bare.paths.config_dir.join("local-signing-identity.json");
        assert!(!id_path.exists());
        assert!(
            first_grant::pending_first_app_bundle(&bare.paths.config_dir, &bare.paths.home)
                .unwrap()
                .is_none()
        );
        {
            let _env_guard = crate::test_env::lock();
            let prev_home = std::env::var_os("HOME");
            unsafe { std::env::set_var("HOME", &bare.paths.home) };
            let status =
                tcc_auth::collect_managed_host_tcc_status(&bare.paths.config_dir, bare.paths.port);
            unsafe {
                match prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
            assert_ne!(status.probe, "first_app_awaiting_grant");
        }
        assert!(!id_path.exists());

        // 2. SingleHostAppV1 + --app verifies existing identity and returns already-done without re-sign/switch.
        let app_env = setup_active_app_env("optin-already-app");
        let mut init_called = false;
        let outcome = migrate::execute_app_single_host_branch_with(
            &app_env.paths,
            &app_env.lease,
            &app_env.ops,
            |_| {
                init_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome, Some(ExitCode::SUCCESS));
        assert!(!init_called);
        assert_eq!(app_env.ops.state.lock().unwrap().sign_calls, 0);
        assert!(app_env.ops.state.lock().unwrap().stop_calls.is_empty());

        // 3. Unknown layout, unmanaged source, and bare AwaitingTccAuthorization journal refuse before init_identity.
        let unknown_plist = encode_service_plist(
            &bare.paths,
            &describe_service(Some(&bare.plist_a), &bare.paths)
                .unwrap()
                .env,
        )
        .unwrap();
        let unknown_env = setup_bare_single_host_env("optin-unknown", false);
        atomic_write_fsynced(&unknown_env.paths.plist, &unknown_plist, 0o600).unwrap();
        let mut init_unknown = false;
        assert!(
            migrate::execute_app_single_host_branch_with(
                &unknown_env.paths,
                &unknown_env.lease,
                &unknown_env.ops,
                |_| {
                    init_unknown = true;
                    Ok(())
                },
            )
            .is_err()
        );
        assert!(!init_unknown);

        // Unmanaged runtime/current target escaping generations/
        let unmanaged_env = setup_bare_single_host_env("optin-unmanaged", false);
        let outside_dir = unmanaged_env.root.join("outside-bin");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::copy("/usr/bin/true", outside_dir.join("herdr-mcp")).unwrap();
        fs::remove_file(&unmanaged_env.paths.current_link).unwrap();
        symlink(&outside_dir, &unmanaged_env.paths.current_link).unwrap();
        let mut init_unmanaged = false;
        assert!(
            migrate::execute_app_single_host_branch_with(
                &unmanaged_env.paths,
                &unmanaged_env.lease,
                &unmanaged_env.ops,
                |_| {
                    init_unmanaged = true;
                    Ok(())
                },
            )
            .is_err()
        );
        assert!(!init_unmanaged);

        // Conflicting bare AwaitingTccAuthorization journal must not be retargeted to App.
        let conflict_env = setup_bare_single_host_env("optin-conflict-journal", false);
        let inv =
            crate::migration_journal::tests::synthetic_valid_inventory("rust-prev000000000001");
        let opened = crate::migration_journal::executor::open_planned(
            &conflict_env.paths.config_dir,
            &conflict_env.lease,
            &conflict_env.gen_a,
            &inv,
            1_700_000_000_001,
        )
        .unwrap();
        let mid = opened.journal.migration_id;
        for step in [
            crate::single_host::MigrationStepKind::Inventory,
            crate::single_host::MigrationStepKind::StageGeneration,
            crate::single_host::MigrationStepKind::StageHostService,
        ] {
            crate::migration_journal::executor::begin_step(
                &conflict_env.paths.config_dir,
                &conflict_env.lease,
                &mid,
                step,
                None,
                1_700_000_000_002,
            )
            .unwrap();
            crate::migration_journal::executor::complete_step(
                &conflict_env.paths.config_dir,
                &conflict_env.lease,
                &mid,
                step,
                None,
                1_700_000_000_003,
            )
            .unwrap();
        }
        crate::migration_journal::executor::pause_for_tcc(
            &conflict_env.paths.config_dir,
            &conflict_env.lease,
            &mid,
            "bare_tcc_pause".to_owned(),
            1_700_000_000_004,
        )
        .unwrap();
        let mut init_conflict = false;
        let err = migrate::execute_app_single_host_branch_with(
            &conflict_env.paths,
            &conflict_env.lease,
            &conflict_env.ops,
            |_| {
                init_conflict = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("cannot retarget"));
        assert!(!init_conflict);
    }

    #[test]
    fn bare_single_host_app_switch_pauses_recovers_and_commits_keeping_committed_journal() {
        let env = setup_bare_single_host_env("bare-to-app", true);
        let migration_dir = env.paths.config_dir.join("migration");
        let active_ptr_path = migration_dir.join("active-journal.json");
        let active_ptr_before = fs::read(&active_ptr_path).unwrap();
        let committed_journal_id =
            crate::migration_journal::inspect_resume_state(&env.paths.config_dir)
                .journal
                .unwrap()
                .journal
                .migration_id;
        let committed_journal_path =
            migration_dir.join(format!("migration-journal-{committed_journal_id}.json"));
        let committed_journal_before = fs::read(&committed_journal_path).unwrap();

        let initial_pid = env.ops.service_pid(&env.paths.service_label).unwrap();
        let initial_current = current_target(&env.paths).unwrap();

        // 1. First run pauses at first-grant gate (exit 2), keeping old host/plist/current/ledger/journal intact.
        let pause =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(pause, Some(ExitCode::from(2)));
        assert_eq!(
            env.ops.service_pid(&env.paths.service_label),
            Some(initial_pid)
        );
        assert_eq!(current_target(&env.paths).unwrap(), initial_current);
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
        assert!(!env.paths.stable_app_bundle.exists());
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        assert!(
            first_grant::pending_first_app_bundle(&env.paths.config_dir, &env.paths.home)
                .unwrap()
                .is_some()
        );
        assert_eq!(fs::read(&active_ptr_path).unwrap(), active_ptr_before);
        assert_eq!(
            fs::read(&committed_journal_path).unwrap(),
            committed_journal_before
        );

        // 2. Grant denied / revoked -> still pauses and preserves running bare host.
        assert!(first_grant::confirm(&env.paths, &env.ops).is_err());
        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        env.ops.state.lock().unwrap().fda = false;
        let revoked =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(revoked, Some(ExitCode::from(2)));
        assert_eq!(
            env.ops.service_pid(&env.paths.service_label),
            Some(initial_pid)
        );
        assert_eq!(current_target(&env.paths).unwrap(), initial_current);
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
        assert!(!env.paths.stable_app_bundle.exists());

        // 3. Grant succeeds, pre-commit failure at Health -> restores old bare generation/plist/current/ledger & committed journal.
        env.ops.state.lock().unwrap().fda = true;
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Health);
        let failed =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap_err();
        assert!(failed.contains("previous generation was restored"));
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
        assert_eq!(current_target(&env.paths).unwrap(), initial_current);
        assert!(!env.paths.stable_app_bundle.exists());
        assert_eq!(
            env.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(env.gen_a.as_str())
        );
        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            env.gen_a
        );
        assert_eq!(fs::read(&active_ptr_path).unwrap(), active_ptr_before);
        assert_eq!(
            fs::read(&committed_journal_path).unwrap(),
            committed_journal_before
        );

        // 4. Clear fault, re-stage & confirm first grant, retry -> commits SingleHostAppV1 and preserves committed journal.
        env.ops.state.lock().unwrap().fail_at = None;
        let pause_again =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(pause_again, Some(ExitCode::from(2)));
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let committed =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(committed, Some(ExitCode::SUCCESS));
        assert_eq!(
            describe_service(Some(&fs::read(&env.paths.plist).unwrap()), &env.paths)
                .unwrap()
                .layout,
            Some(ServiceLayout::SingleHostAppV1)
        );
        assert_ne!(current_target(&env.paths).unwrap(), initial_current);
        assert!(env.paths.stable_app_bundle.is_dir());
        assert_eq!(fs::read(&active_ptr_path).unwrap(), active_ptr_before);
        assert_eq!(
            fs::read(&committed_journal_path).unwrap(),
            committed_journal_before
        );
    }

    #[test]
    fn cross_version_app_continuity_requires_same_cert_and_key() {
        let env = setup_active_app_env("continuity");
        let before_plist = fs::read(&env.paths.plist).unwrap();
        let before_current = current_target(&env.paths).unwrap();
        let before_manifest = bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap();

        // Missing signing key / signer failure fails closed before mutating stable bundle or plist.
        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Sign);
        let sign_err = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops)
            .unwrap_err();
        assert!(sign_err.contains("Sign"));
        assert_eq!(fs::read(&env.paths.plist).unwrap(), before_plist);
        assert_eq!(current_target(&env.paths).unwrap(), before_current);
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            before_manifest
        );

        // Same cert & DR with distinct payload (different cdhash) updates without re-entering first grant.
        env.ops.state.lock().unwrap().fail_at = None;
        let updated =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(updated["ok"], json!(true));
        assert_eq!(updated["rollback_ready"], json!(true));
        assert_ne!(updated["generation"], env.gen_a);
        assert!(
            first_grant::pending_first_app_bundle(&env.paths.config_dir, &env.paths.home)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn previous_app_requirement_rejects_candidate_even_when_current_pin_changed() {
        let env = setup_active_app_env("previous-dr");
        {
            let mut state = env.ops.state.lock().unwrap();
            state.expected_identity = fake_identity("BB");
            state.signer_identity = state.expected_identity.clone();
        }
        assert!(
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).is_err()
        );
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
    }

    #[test]
    fn missing_identity_json_with_pending_candidate_refuses_without_creating_cert_or_deleting_candidate()
     {
        let env = setup_bare_single_host_env("missing-id-pending", false);
        let pause =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(pause, Some(ExitCode::from(2)));

        let id_path = env.paths.config_dir.join("local-signing-identity.json");
        assert!(!id_path.exists());
        let pending = first_grant::pending_first_app_bundle(&env.paths.config_dir, &env.paths.home)
            .unwrap()
            .unwrap();
        assert!(pending.bundle.is_dir());
        let candidate_before = snapshot_dir_bytes(&pending.bundle);
        let grant_record_path = env.paths.config_dir.join("first-app-grant.json");
        let grant_record_before = fs::read(&grant_record_path).unwrap();

        let mut create_called = false;
        let err = migrate::execute_app_single_host_branch_with(
            &env.paths,
            &env.lease,
            &env.ops,
            |paths| {
                first_grant::ensure_local_signing_identity_with(
                    paths,
                    "local signing identity bootstrap requires the default slot",
                    crate::local_signing_identity::macos::load_local_signing_config,
                    |_, _| {
                        create_called = true;
                        Ok(fake_identity("CC"))
                    },
                    |_, _| Ok(()),
                )
                .map(|_| ())
            },
        )
        .unwrap_err();
        assert!(err.contains("local signing identity is missing"));
        assert!(err.contains("first-app-grant.json"));
        assert!(!create_called);
        assert!(!id_path.exists());
        assert_eq!(snapshot_dir_bytes(&pending.bundle), candidate_before);
        assert_eq!(fs::read(&grant_record_path).unwrap(), grant_record_before);

        // Mismatched loaded identity also refuses without creating a new cert or deleting candidate.
        let mismatch_err = first_grant::ensure_local_signing_identity_with(
            &env.paths,
            "local signing identity bootstrap requires the default slot",
            |cfg| Ok(Some((cfg.join("login.keychain-db"), fake_identity("DD")))),
            |_, _| {
                create_called = true;
                Ok(fake_identity("EE"))
            },
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(mismatch_err.contains("does not match pending first-App grant record"));
        assert!(!create_called);
        assert_eq!(snapshot_dir_bytes(&pending.bundle), candidate_before);
        assert_eq!(fs::read(&grant_record_path).unwrap(), grant_record_before);

        // Mismatched identity during staging/require also preserves the pending candidate.
        {
            let mut state = env.ops.state.lock().unwrap();
            state.expected_identity = fake_identity("EE");
            state.signer_identity = state.expected_identity.clone();
        }
        assert!(
            run_app_bundle_update(
                &env.paths,
                &env.lease,
                &env.paths.source_binary,
                "1.5.1",
                &env.ops
            )
            .is_err()
        );
        assert_eq!(snapshot_dir_bytes(&pending.bundle), candidate_before);
        assert_eq!(fs::read(&grant_record_path).unwrap(), grant_record_before);
    }

    #[test]
    fn symlinked_or_unverified_generation_source_is_refused_before_identity_creation() {
        let env = setup_bare_single_host_env("unverified-gen-source", false);
        let gen_dir = env.paths.generations_dir.join(&env.gen_a);
        let gen_bin = gen_dir.join("herdr-mcp");
        let external_dir = env.paths.config_dir.parent().unwrap().join("external-gen");
        fs::create_dir_all(&external_dir).unwrap();
        fs::copy(&env.paths.source_binary, external_dir.join("herdr-mcp")).unwrap();
        fs::set_permissions(
            external_dir.join("herdr-mcp"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        // 1. Symlinked generation directory must fail closed before identity creation.
        fs::remove_dir_all(&gen_dir).unwrap();
        symlink(&external_dir, &gen_dir).unwrap();
        let mut init_called = false;
        let dir_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                init_called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(dir_err.contains("installed generation directory must not be a symlink"));
        assert!(!init_called);
        assert!(
            migrate::resolve_split_app_source(&env.paths, &env.gen_a)
                .unwrap_err()
                .contains("installed generation directory must not be a symlink")
        );

        // 2. Symlinked generation binary must fail closed before identity creation.
        fs::remove_file(&gen_dir).unwrap();
        fs::create_dir_all(&gen_dir).unwrap();
        symlink(external_dir.join("herdr-mcp"), &gen_bin).unwrap();
        let bin_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                init_called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(bin_err.contains("installed generation binary must not be a symlink"));
        assert!(!init_called);

        // 3. Ledger SHA-256 mismatch must fail closed before identity creation.
        fs::remove_file(&gen_bin).unwrap();
        fs::copy(&env.bin_b, &gen_bin).unwrap();
        fs::set_permissions(&gen_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let sha_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                init_called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(sha_err.contains("sha256 mismatch"));
        assert!(!init_called);
        assert!(
            migrate::resolve_split_app_source(&env.paths, &env.gen_a)
                .unwrap_err()
                .contains("sha256 mismatch")
        );
    }

    #[test]
    fn swapped_payload_after_verification_is_refused_and_cleans_up_staged_candidate() {
        let env = setup_bare_single_host_env("swapped-payload", false);
        let gen_bin = env.paths.generations_dir.join(&env.gen_a).join("herdr-mcp");

        // 1. SingleHostV1 --app: payload swapped after verification (inside identity init) is refused and staged candidate removed.
        let single_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                fs::copy(&env.bin_b, &gen_bin).unwrap();
                fs::set_permissions(&gen_bin, fs::Permissions::from_mode(0o755)).unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(single_err.contains("sha256 mismatch"));
        assert_eq!(env.ops.state.lock().unwrap().sign_calls, 0);
        assert!(env.ops.state.lock().unwrap().stop_calls.is_empty());
        assert!(!env.paths.config_dir.join("first-app-grant.json").exists());
        let remaining_candidates = fs::read_dir(&env.paths.applications_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.starts_with(".Herdr MCP.app.") || name.starts_with("Herdr MCP Staging ")
            })
            .collect::<Vec<_>>();
        assert!(
            remaining_candidates.is_empty(),
            "unexpected staged candidates after refusal: {remaining_candidates:?}"
        );

        // 2. Split --app: payload swapped after resolve_split_app_source is refused during staging and candidate is cleaned up.
        fs::copy(&env.paths.source_binary, &gen_bin).unwrap();
        fs::set_permissions(&gen_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut split_env = describe_service(Some(&env.plist_a), &env.paths)
            .unwrap()
            .env;
        split_env.remove(SERVICE_LAYOUT_ENV_KEY);
        let split_plist = encode_service_plist_for_layout(
            &env.paths,
            &split_env,
            ServiceLayout::SplitCandidateV1,
        )
        .unwrap();
        atomic_write_fsynced(&env.paths.plist, &split_plist, 0o600).unwrap();

        let verified = migrate::resolve_split_app_source(&env.paths, &env.gen_a).unwrap();
        fs::copy(&env.bin_b, &verified.path).unwrap();
        fs::set_permissions(&verified.path, fs::Permissions::from_mode(0o755)).unwrap();
        let split_err = stage_app_bundle_update_with_expected_sha256(
            &env.paths,
            &verified.path,
            Some(&verified.sha256),
            env!("CARGO_PKG_VERSION"),
            &env.ops,
        )
        .unwrap_err();
        assert!(split_err.contains("sha256 mismatch"));
        assert_eq!(env.ops.state.lock().unwrap().sign_calls, 0);
        let remaining_after_split = fs::read_dir(&env.paths.applications_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.starts_with(".Herdr MCP.app.") || name.starts_with("Herdr MCP Staging ")
            })
            .collect::<Vec<_>>();
        assert!(
            remaining_after_split.is_empty(),
            "unexpected staged candidates after split refusal: {remaining_after_split:?}"
        );
    }

    #[test]
    fn non_self_caller_for_app_migration_is_refused_before_identity_creation() {
        let mut env = setup_bare_single_host_env("non-self-caller-app", false);
        let id_path = env.paths.config_dir.join("local-signing-identity.json");
        let grant_path = env.paths.config_dir.join("first-app-grant.json");
        let assert_nothing_staged = |applications_dir: &Path| {
            let remaining = fs::read_dir(applications_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    name.starts_with(".Herdr MCP.app.") || name.starts_with("Herdr MCP Staging ")
                })
                .collect::<Vec<_>>();
            assert!(
                remaining.is_empty(),
                "unexpected staged candidates after refusal: {remaining:?}"
            );
            assert!(!id_path.exists());
            assert!(!grant_path.exists());
        };
        let expected_cmd_hint = format!(
            "{} host migrate --execute --app",
            env.paths.current_binary.display()
        );

        // 1. SingleHostV1 + --app: non-self caller refused before identity creation, nothing staged.
        env.paths.orchestrator_binary = env.bin_b.clone();
        let mut init_called = false;
        let single_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                init_called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(single_err.contains(&expected_cmd_hint));
        assert!(!init_called);
        assert_eq!(env.ops.state.lock().unwrap().sign_calls, 0);
        assert_nothing_staged(&env.paths.applications_dir);

        // 2. SingleHostV1 + --app: uncanonicalizable/missing caller also refused before identity creation.
        env.paths.orchestrator_binary = env.root.join("missing-caller");
        let missing_single_err =
            migrate::execute_app_single_host_branch_with(&env.paths, &env.lease, &env.ops, |_| {
                init_called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(missing_single_err.contains(&expected_cmd_hint));
        assert!(!init_called);
        assert_nothing_staged(&env.paths.applications_dir);

        // 3. SplitCandidateV1 + --app: non-self and uncanonicalizable callers refused before identity creation.
        let mut split_env = describe_service(Some(&env.plist_a), &env.paths)
            .unwrap()
            .env;
        split_env.remove(SERVICE_LAYOUT_ENV_KEY);
        let split_plist = encode_service_plist_for_layout(
            &env.paths,
            &split_env,
            ServiceLayout::SplitCandidateV1,
        )
        .unwrap();
        atomic_write_fsynced(&env.paths.plist, &split_plist, 0o600).unwrap();

        env.paths.orchestrator_binary = env.bin_b.clone();
        let split_err = migrate::resolve_split_app_source(&env.paths, &env.gen_a).unwrap_err();
        assert!(split_err.contains(&expected_cmd_hint));
        assert_nothing_staged(&env.paths.applications_dir);

        env.paths.orchestrator_binary = env.root.join("missing-caller");
        let missing_split_err =
            migrate::resolve_split_app_source(&env.paths, &env.gen_a).unwrap_err();
        assert!(missing_split_err.contains(&expected_cmd_hint));
        assert_nothing_staged(&env.paths.applications_dir);

        // Positive control: caller invoked via runtime/current symlink canonicalizes to installed payload and succeeds.
        env.paths.orchestrator_binary = env.paths.current_binary.clone();
        let verified = migrate::resolve_split_app_source(&env.paths, &env.gen_a).unwrap();
        assert_eq!(
            fs::canonicalize(&verified.path).unwrap(),
            fs::canonicalize(env.paths.generations_dir.join(&env.gen_a).join("herdr-mcp")).unwrap()
        );
    }

    #[test]
    fn user_updates_stable_app_bundle_a_to_b_and_rolls_back_to_a_without_resigning() {
        let env = setup_active_app_env("main");
        let initial_pid = env.ops.service_pid(&env.paths.service_label).unwrap();

        let update_res =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(update_res["ok"], json!(true));
        let gen_b = update_res["generation"].as_str().unwrap().to_owned();
        assert_ne!(gen_b, env.gen_a);
        let manifest_b = update_res["sha256"].as_str().unwrap().to_owned();
        assert_ne!(manifest_b, env.manifest_a);
        assert_eq!(env.ops.state.lock().unwrap().sign_calls, 1);

        // Old host was stopped and exited before cutover; new PID differs.
        let new_pid = env.ops.service_pid(&env.paths.service_label).unwrap();
        assert_ne!(new_pid, initial_pid);
        assert_eq!(
            env.ops.state.lock().unwrap().stop_calls,
            vec![(env.paths.service_label.clone(), Some(initial_pid))]
        );
        assert_eq!(
            env.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(gen_b.as_str())
        );

        // Stable bundle, plist, runtime/current, app-layout.json, and StateStore all match B.
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            manifest_b
        );
        assert_eq!(
            current_target(&env.paths).unwrap().unwrap(),
            PathBuf::from("generations").join(&gen_b)
        );
        let desc_b =
            describe_service(Some(&fs::read(&env.paths.plist).unwrap()), &env.paths).unwrap();
        assert_eq!(desc_b.layout, Some(ServiceLayout::SingleHostAppV1));
        assert_eq!(
            desc_b
                .env
                .get("HERDR_MCP_RUNTIME_GENERATION")
                .map(String::as_str),
            Some(gen_b.as_str())
        );
        let marker_b = read_app_layout_marker(&env.paths).unwrap().unwrap();
        assert_eq!(marker_b.generation_id, gen_b);
        assert_eq!(marker_b.manifest_sha256, manifest_b);
        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            gen_b
        );

        // Journal recorded commit fields and deferred GC left zero temp sibling bundles.
        let journal_b = read_active_app_transaction(&env.paths).unwrap().unwrap();
        assert_eq!(journal_b.kind, AppTransactionKind::Update);
        assert_eq!(journal_b.state, AppTransactionState::Committed);
        assert!(journal_b.cutover_committed);
        assert_eq!(
            journal_b.app_bundle.rename_stage,
            AppBundleRenameStage::Committed
        );
        assert_eq!(
            journal_b.app_bundle.old_bundle_sha256.as_deref(),
            Some(env.manifest_a.as_str())
        );
        assert_eq!(journal_b.app_bundle.new_bundle_sha256, manifest_b);
        assert_eq!(
            journal_b.app_bundle.old_generation_id.as_deref(),
            Some(env.gen_a.as_str())
        );
        assert_eq!(journal_b.app_bundle.new_generation_id, gen_b);
        assert_eq!(journal_b.app_bundle.previous_owner_pid, Some(initial_pid));
        assert_eq!(journal_b.app_bundle.new_owner_pid, Some(new_pid));
        assert!(sibling_temp_entries(&env.paths.applications_dir).is_empty());

        // Rollback B -> A restores exact A without any rebuild or re-sign.
        let rollback_res = rollback_app_bundle(&env.paths, &env.lease, &env.ops).unwrap();
        assert_eq!(rollback_res["ok"], json!(true));
        assert_eq!(rollback_res["to_generation"], json!(env.gen_a));
        assert_eq!(
            env.ops.state.lock().unwrap().sign_calls,
            1,
            "rollback must never rebuild or re-sign"
        );
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            env.manifest_a
        );
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
        assert_eq!(
            fs::read(app_layout_marker_path(&env.paths)).unwrap(),
            env.marker_a
        );
        assert_eq!(
            current_target(&env.paths).unwrap().unwrap(),
            PathBuf::from("generations").join(&env.gen_a)
        );
        assert_eq!(
            env.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(env.gen_a.as_str())
        );
        let rollback_journal = read_active_app_transaction(&env.paths).unwrap().unwrap();
        assert_eq!(rollback_journal.kind, AppTransactionKind::Rollback);
        assert_eq!(rollback_journal.state, AppTransactionState::Committed);
        assert!(rollback_journal.cutover_committed);
        assert!(sibling_temp_entries(&env.paths.applications_dir).is_empty());

        // Refuses implicit rollback into a split topology plist backup.
        let mut split_env = desc_b.env.clone();
        split_env.remove(SERVICE_LAYOUT_ENV_KEY);
        let split_plist = encode_service_plist(&env.paths, &split_env).unwrap();
        let split_backup = backup_bytes(&env.paths, "rust-server-split", &split_plist).unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-refuse-split".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: env.gen_a.clone(),
                server_plist_backup: Some(split_backup),
                watchdog_plist_backup: None,
                previous_current_target: Some(format!("generations/{gen_b}")),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: now_ms_i64(),
                state: "prepared".to_owned(),
            })
            .unwrap();
        let mut mut_store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        mut_store
            .mark_service_rollback_ready("rb-refuse-split")
            .unwrap();
        let split_err = rollback_app_bundle(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(split_err.contains("explicit migration"));
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            env.manifest_a
        );
    }

    #[test]
    fn user_rejects_foreign_signer_quarantine_and_tampered_rollback_archive() {
        let env = setup_active_app_env("security");
        let pid_a = env.ops.service_pid(&env.paths.service_label).unwrap();

        // 1. Foreign-signer candidate refused at signing stage; old generation stays active.
        env.ops.state.lock().unwrap().signer_identity = fake_identity("BB");
        let foreign_err =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops)
                .unwrap_err();
        assert!(
            foreign_err.contains("foreign") || foreign_err.contains("does not match"),
            "unexpected foreign signer error: {foreign_err}"
        );
        assert_eq!(env.ops.service_pid(&env.paths.service_label), Some(pid_a));
        assert_eq!(fs::read(&env.paths.plist).unwrap(), env.plist_a);
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            env.manifest_a
        );
        assert!(sibling_temp_entries(&env.paths.applications_dir).is_empty());

        // 2. Quarantine xattr on source binary is refused cleanly without mutating A.
        env.ops.state.lock().unwrap().signer_identity = fake_identity("AA");
        let quarantined = env.root.join("quarantined-bin");
        fs::copy(&env.bin_b, &quarantined).unwrap();
        fs::set_permissions(&quarantined, fs::Permissions::from_mode(0o755)).unwrap();
        let c_path = CString::new(quarantined.as_os_str().as_bytes()).unwrap();
        let c_attr = CString::new("com.apple.quarantine").unwrap();
        let val = b"0081;65f00000;Safari;0000";
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_attr.as_ptr(),
                val.as_ptr().cast(),
                val.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0);
        let q_err = run_app_bundle_update(&env.paths, &env.lease, &quarantined, "1.5.1", &env.ops)
            .unwrap_err();
        assert!(q_err.contains("com.apple.quarantine"));
        assert_eq!(env.ops.service_pid(&env.paths.service_label), Some(pid_a));
        assert!(sibling_temp_entries(&env.paths.applications_dir).is_empty());

        // 3. Tampered archived generation fails hash verification before claiming rollback.
        let update_res =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let gen_b = update_res["generation"].as_str().unwrap().to_owned();
        let manifest_b = update_res["sha256"].as_str().unwrap().to_owned();
        let pid_b = env.ops.service_pid(&env.paths.service_label).unwrap();
        let archived_info = env
            .paths
            .generation_app_bundle(&env.gen_a)
            .join("Contents/Info.plist");
        fs::write(&archived_info, b"tampered-info-plist").unwrap();

        let rb_err = rollback_app_bundle(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(
            rb_err.contains("Info.plist") || rb_err.contains("hash") || rb_err.contains("mismatch"),
            "unexpected tampered archive error: {rb_err}"
        );
        assert_eq!(env.ops.service_pid(&env.paths.service_label), Some(pid_b));
        assert_eq!(
            env.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(gen_b.as_str())
        );
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            manifest_b
        );
        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .state,
            "ready"
        );
    }

    #[test]
    fn user_recovers_byte_identical_layout_on_every_update_and_rollback_failure_point() {
        let all_points = [
            AppTxFailurePoint::Staging,
            AppTxFailurePoint::Sign,
            AppTxFailurePoint::RenameOldToBackup,
            AppTxFailurePoint::RenameNewToStable,
            AppTxFailurePoint::Plist,
            AppTxFailurePoint::Start,
            AppTxFailurePoint::Health,
            AppTxFailurePoint::Commit,
        ];
        for point in all_points {
            let env = setup_active_app_env(&format!("fail-{point:?}"));
            let bundle_a_bytes = snapshot_dir_bytes(&env.paths.stable_app_bundle);
            let ledger_a_bytes = snapshot_ledger_bytes(&env.paths.config_dir);
            env.ops.state.lock().unwrap().fail_at = Some(point);
            let err = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops)
                .unwrap_err();
            assert!(
                err.contains(&format!("{point:?}")),
                "missing checkpoint {point:?} in error: {err}"
            );
            assert_eq!(
                bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
                env.manifest_a,
                "bundle mismatch after failure at {point:?}"
            );
            assert_eq!(
                snapshot_dir_bytes(&env.paths.stable_app_bundle),
                bundle_a_bytes,
                "full app bundle bytes mismatch after failure at {point:?}"
            );
            assert_eq!(
                snapshot_ledger_bytes(&env.paths.config_dir),
                ledger_a_bytes,
                "state ledger bytes mismatch after failure at {point:?}"
            );
            assert_eq!(
                fs::read(&env.paths.plist).unwrap(),
                env.plist_a,
                "plist mismatch after failure at {point:?}"
            );
            assert_eq!(
                fs::read(app_layout_marker_path(&env.paths)).unwrap(),
                env.marker_a,
                "app-layout.json mismatch after failure at {point:?}"
            );
            assert_eq!(
                current_target(&env.paths).unwrap().unwrap(),
                PathBuf::from("generations").join(&env.gen_a)
            );
            let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
            assert_eq!(
                store
                    .active_runtime_generation()
                    .unwrap()
                    .unwrap()
                    .generation_id,
                env.gen_a
            );
            assert!(env.ops.state.lock().unwrap().loaded);
            assert_eq!(
                env.ops.state.lock().unwrap().running_generation.as_deref(),
                Some(env.gen_a.as_str())
            );
            assert!(
                sibling_temp_entries(&env.paths.applications_dir).is_empty(),
                "leftover temp sibling bundles after {point:?}"
            );
            if !matches!(point, AppTxFailurePoint::Staging | AppTxFailurePoint::Sign) {
                let journal = read_active_app_transaction(&env.paths).unwrap().unwrap();
                assert!(!journal.cutover_committed);
                assert_eq!(journal.state, AppTransactionState::RolledBack);
                assert_eq!(
                    journal.app_bundle.rename_stage,
                    AppBundleRenameStage::RestoredOld
                );
            }
        }

        // Failure during B -> A rollback restores exact B and leaves rollback ready.
        let env = setup_active_app_env("rb-fail-health");
        let update_res =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let gen_b = update_res["generation"].as_str().unwrap().to_owned();
        let manifest_b = update_res["sha256"].as_str().unwrap().to_owned();
        let plist_b = fs::read(&env.paths.plist).unwrap();
        let bundle_b_bytes = snapshot_dir_bytes(&env.paths.stable_app_bundle);
        let ledger_b_bytes = snapshot_ledger_bytes(&env.paths.config_dir);

        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Health);
        let rb_err = rollback_app_bundle(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(rb_err.contains("Health"));
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            manifest_b
        );
        assert_eq!(
            snapshot_dir_bytes(&env.paths.stable_app_bundle),
            bundle_b_bytes,
            "full app bundle bytes mismatch after rollback failure"
        );
        assert_eq!(
            snapshot_ledger_bytes(&env.paths.config_dir),
            ledger_b_bytes,
            "state ledger bytes mismatch after rollback failure"
        );
        assert_eq!(fs::read(&env.paths.plist).unwrap(), plist_b);
        assert_eq!(
            current_target(&env.paths).unwrap().unwrap(),
            PathBuf::from("generations").join(&gen_b)
        );
        assert_eq!(
            env.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(gen_b.as_str())
        );
        assert!(sibling_temp_entries(&env.paths.applications_dir).is_empty());
        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .state,
            "ready"
        );
        let journal = read_active_app_transaction(&env.paths).unwrap().unwrap();
        assert!(!journal.cutover_committed);
        assert_eq!(journal.state, AppTransactionState::RolledBack);
        assert_eq!(
            journal.app_bundle.rename_stage,
            AppBundleRenameStage::RestoredOld
        );
    }

    #[test]
    fn user_recovers_crashed_app_transaction_at_every_rename_stage() {
        let pre_commit_cases = [
            ("staged", AppBundleRenameStage::Staged, false),
            (
                "stopped-before",
                AppBundleRenameStage::OldHostStopped,
                false,
            ),
            ("stopped-after", AppBundleRenameStage::OldHostStopped, true),
            (
                "oldbak-before",
                AppBundleRenameStage::OldMovedToBackup,
                false,
            ),
            ("oldbak-after", AppBundleRenameStage::OldMovedToBackup, true),
            (
                "newstable-before",
                AppBundleRenameStage::NewMovedToStable,
                false,
            ),
            (
                "newstable-after",
                AppBundleRenameStage::NewMovedToStable,
                true,
            ),
            (
                "plist-before",
                AppBundleRenameStage::PlistAndCurrentUpdated,
                false,
            ),
            (
                "plist-after",
                AppBundleRenameStage::PlistAndCurrentUpdated,
                true,
            ),
            ("boot-before", AppBundleRenameStage::Bootstrapped, false),
            ("boot-after", AppBundleRenameStage::Bootstrapped, true),
        ];

        for (label, stage, after_action) in pre_commit_cases {
            let seed = seed_crashed_update(&format!("crash-{label}"), stage, after_action);
            let online_err = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(
                online_err.contains("offline_maintenance_required"),
                "online recovery must refuse orphan at {label}: {online_err}"
            );

            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            let outcome = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance recovery test",
                false,
                Some(&fence),
            )
            .unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::RestoredOld {
                    transaction_id: seed.tx_id.clone(),
                    restored_generation: Some(seed.env.gen_a.clone()),
                },
                "unexpected outcome at {label}"
            );
            assert_eq!(
                snapshot_dir_bytes(&seed.env.paths.stable_app_bundle),
                seed.bundle_a_bytes,
                "stable bundle bytes not identical after crash recovery at {label}"
            );
            assert_eq!(
                snapshot_ledger_bytes(&seed.env.paths.config_dir),
                seed.ledger_a_bytes,
                "state ledger bytes not identical after crash recovery at {label}"
            );
            assert_eq!(fs::read(&seed.env.paths.plist).unwrap(), seed.env.plist_a);
            assert_eq!(
                fs::read(app_layout_marker_path(&seed.env.paths)).unwrap(),
                seed.env.marker_a
            );
            assert_eq!(
                current_target(&seed.env.paths).unwrap().unwrap(),
                PathBuf::from("generations").join(&seed.env.gen_a)
            );
            assert_eq!(
                seed.fresh_ops
                    .state
                    .lock()
                    .unwrap()
                    .running_generation
                    .as_deref(),
                Some(seed.env.gen_a.as_str())
            );
            assert!(sibling_temp_entries(&seed.env.paths.applications_dir).is_empty());
            assert!(
                !app_transactions_dir(&seed.env.paths)
                    .join(tx_snapshot_dir_name(&seed.tx_id))
                    .exists()
            );
            let journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            assert_eq!(journal.state, AppTransactionState::RolledBack);
            assert_eq!(
                journal.app_bundle.rename_stage,
                AppBundleRenameStage::RestoredOld
            );
            assert!(!journal.cutover_committed);
        }

        // Crashed mid-recovery (`RollingBack`) is refused online and resumes via offline maintenance to restore byte-identical A.
        {
            let seed = seed_crashed_update(
                "crash-rolling-back",
                AppBundleRenameStage::NewMovedToStable,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.state = AppTransactionState::RollingBack;
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
            fs::rename(
                &seed.env.paths.stable_app_bundle,
                sibling_staging_path(&seed.env.paths, &seed.tx_id),
            )
            .unwrap();
            let online_err = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(
                online_err.contains("offline_maintenance_required"),
                "{online_err}"
            );
            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            let outcome = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance resume RollingBack",
                false,
                Some(&fence),
            )
            .unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::RestoredOld {
                    transaction_id: seed.tx_id.clone(),
                    restored_generation: Some(seed.env.gen_a.clone()),
                }
            );
            assert_eq!(
                snapshot_dir_bytes(&seed.env.paths.stable_app_bundle),
                seed.bundle_a_bytes
            );
            assert_eq!(
                snapshot_ledger_bytes(&seed.env.paths.config_dir),
                seed.ledger_a_bytes
            );
        }

        // Crashed right after durable commit (`cutover_committed = true`) finishes forward
        // with zero return to A or split topology.
        {
            let seed =
                seed_crashed_update("crash-committed", AppBundleRenameStage::Committed, false);
            let outcome = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::CompletedForward {
                    transaction_id: seed.tx_id.clone(),
                    active_generation: seed.gen_b.clone(),
                }
            );
            assert_eq!(
                snapshot_dir_bytes(&seed.env.paths.stable_app_bundle),
                seed.bundle_b_bytes
            );
            assert_eq!(fs::read(&seed.env.paths.plist).unwrap(), seed.plist_b);
            assert_eq!(
                fs::read(app_layout_marker_path(&seed.env.paths)).unwrap(),
                seed.marker_b
            );
            assert_eq!(
                current_target(&seed.env.paths).unwrap().unwrap(),
                PathBuf::from("generations").join(&seed.gen_b)
            );
            assert_eq!(
                seed.fresh_ops
                    .state
                    .lock()
                    .unwrap()
                    .running_generation
                    .as_deref(),
                Some(seed.gen_b.as_str())
            );
            assert!(sibling_temp_entries(&seed.env.paths.applications_dir).is_empty());
            let store = StateStore::open_in_dir(&seed.env.paths.config_dir, "state").unwrap();
            assert_eq!(
                store
                    .active_runtime_generation()
                    .unwrap()
                    .unwrap()
                    .generation_id,
                seed.gen_b
            );
            let journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            assert_eq!(journal.state, AppTransactionState::Committed);
            assert!(journal.cutover_committed);
        }

        // Host start recovery scenarios:
        // 1. Live lease held at Bootstrapped -> PrecommitHealthOnly for the transaction's own candidate.
        {
            let seed =
                seed_crashed_update("host-live-lease", AppBundleRenameStage::Bootstrapped, true);
            let action = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                seed.fresh_ops
                    .service_pid(&seed.env.paths.service_label)
                    .unwrap(),
                Some(&seed.gen_b),
            )
            .unwrap();
            assert_eq!(
                action,
                HostStartRecoveryAction::PrecommitHealthOnly {
                    transaction_id: seed.tx_id.clone(),
                    generation_id: seed.gen_b.clone(),
                    config_dir: seed.env.paths.config_dir.clone(),
                }
            );
        }

        // 2. External host start after pre-commit crash (lease dropped) quarantines online;
        //    offline maintenance recovers A cleanly.
        {
            let seed = seed_crashed_update(
                "host-external-precommit",
                AppBundleRenameStage::PlistAndCurrentUpdated,
                true,
            );
            drop(seed.env.lease);
            let err = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                999_999,
                None,
            )
            .unwrap_err();
            assert!(err.contains("offline_maintenance_required"), "{err}");

            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            let outcome = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance after host-external precommit crash",
                false,
                Some(&fence),
            )
            .unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::RestoredOld {
                    transaction_id: seed.tx_id.clone(),
                    restored_generation: Some(seed.env.gen_a.clone()),
                }
            );
            assert_eq!(
                snapshot_dir_bytes(&seed.env.paths.stable_app_bundle),
                seed.bundle_a_bytes
            );
            assert_eq!(
                snapshot_ledger_bytes(&seed.env.paths.config_dir),
                seed.ledger_a_bytes
            );
            let _lease = ServiceMutationLease::acquire(&seed.env.paths.config_dir).unwrap();
            let _ = seed.manifest_b;
        }

        // 3. Launchd owner starting under post-commit new generation finishes forward -> Proceed.
        {
            let seed = seed_crashed_update(
                "host-launchd-postcommit",
                AppBundleRenameStage::Committed,
                true,
            );
            drop(seed.env.lease);
            let pid_b = seed
                .fresh_ops
                .service_pid(&seed.env.paths.service_label)
                .unwrap();
            let action = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                pid_b,
                Some(&seed.gen_b),
            )
            .unwrap();
            assert_eq!(action, HostStartRecoveryAction::Proceed);
            assert!(sibling_temp_entries(&seed.env.paths.applications_dir).is_empty());
            let journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            assert_eq!(journal.state, AppTransactionState::Committed);
        }

        // 4. Launchd owner starting under uncommitted new generation after crash refuses online;
        //    offline maintenance restores A, then a subsequent update completes cleanly.
        {
            let seed = seed_crashed_update(
                "host-launchd-wrong-gen",
                AppBundleRenameStage::Bootstrapped,
                true,
            );
            drop(seed.env.lease);
            let pid_b = seed
                .fresh_ops
                .service_pid(&seed.env.paths.service_label)
                .unwrap();
            let err = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                pid_b,
                Some(&seed.gen_b),
            )
            .unwrap_err();
            assert!(err.contains("offline_maintenance_required"), "{err}");
            assert!(err.contains("next_step="), "{err}");

            let online_err = ServiceMutationLease::acquire(&seed.env.paths.config_dir)
                .err()
                .expect("ServiceMutationLease::acquire must refuse orphan online");
            assert!(
                online_err.contains("offline_maintenance_required"),
                "{online_err}"
            );
            assert!(online_err.contains("next_step="), "{online_err}");

            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance before retry",
                false,
                Some(&fence),
            )
            .unwrap();

            let lease = ServiceMutationLease::acquire(&seed.env.paths.config_dir).unwrap();
            let res = run_app_bundle_update(
                &seed.env.paths,
                &lease,
                &seed.env.bin_b,
                "1.5.1",
                &seed.fresh_ops,
            )
            .unwrap();
            assert_eq!(res["ok"], json!(true));
            assert_eq!(res["generation"], json!(seed.gen_b));
        }
    }

    #[test]
    fn user_fails_closed_when_app_transaction_recovery_cannot_be_proven() {
        // Case 1: Missing backup makes pre-commit recovery unprovable -> RecoveryFailed + clear next_step.
        {
            let seed = seed_crashed_update(
                "unprovable-missing-backup",
                AppBundleRenameStage::NewMovedToStable,
                true,
            );
            fs::remove_dir_all(sibling_backup_path(&seed.env.paths, &seed.tx_id)).unwrap();
            let online_err = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(
                online_err.contains("offline_maintenance_required"),
                "{online_err}"
            );

            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            let err = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance missing backup",
                false,
                None,
            )
            .unwrap_err();
            assert!(err.contains("status=recovery_failed"), "{err}");
            assert!(err.contains("next_step="), "{err}");

            let journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            assert_eq!(journal.state, AppTransactionState::RecoveryFailed);
            assert!(journal.next_step.is_some());

            // Subsequent host start, update, and rollback all refuse safely; status reports it.
            let start_err = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                999_999,
                None,
            )
            .unwrap_err();
            assert!(start_err.contains("status=recovery_failed"), "{start_err}");
            assert!(start_err.contains("next_step="), "{start_err}");

            let update_err = run_app_bundle_update(
                &seed.env.paths,
                &seed.env.lease,
                &seed.env.bin_b,
                "1.5.1",
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(
                update_err.contains("status=recovery_failed"),
                "{update_err}"
            );

            let rb_err =
                rollback_app_bundle(&seed.env.paths, &seed.env.lease, &seed.fresh_ops).unwrap_err();
            assert!(rb_err.contains("status=recovery_failed"), "{rb_err}");

            let status = status_with(
                &seed.env.paths,
                || false,
                || false,
                || false,
                |_desc, _loaded| false,
            )
            .unwrap();
            assert_eq!(status["ok"], json!(false));
            assert_eq!(
                status["app_transaction"]["status"],
                json!("recovery_failed")
            );
            assert!(status["app_transaction"]["next_step"].is_string());
        }

        // Case 2: Corrupted ledger snapshot fails pre-validation before touching live files.
        {
            let seed = seed_crashed_update(
                "unprovable-corrupt-ledger-snap",
                AppBundleRenameStage::NewMovedToStable,
                true,
            );
            let snap_db = app_transactions_dir(&seed.env.paths)
                .join(tx_snapshot_dir_name(&seed.tx_id))
                .join("ledger")
                .join("state.db");
            fs::write(&snap_db, b"corrupted-snapshot-bytes").unwrap();
            let online_err = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(
                online_err.contains("offline_maintenance_required"),
                "{online_err}"
            );

            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            let err = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "offline maintenance corrupt ledger snapshot",
                false,
                Some(&fence),
            )
            .unwrap_err();
            assert!(err.contains("status=recovery_failed"), "{err}");
            assert!(err.contains("sha256 mismatch"), "{err}");
            assert!(!seed.fresh_ops.state.lock().unwrap().loaded);
        }
    }
    fn verify_terminal_boundary(
        paths: &ServicePaths,
        lease: &ServiceMutationLease,
        ops: &FakeAppTransactionOps,
        result: Result<(), String>,
        expected: AppTransactionState,
    ) {
        let journal = read_active_app_transaction(paths).unwrap().unwrap();
        let evidence =
            app_transactions_dir(paths).join(tx_snapshot_dir_name(&journal.transaction_id));
        assert!(
            evidence.is_dir(),
            "recovery snapshot was removed before terminal journal write"
        );
        assert!(result.unwrap_err().contains("TerminalJournal"));
        assert_ne!(journal.state, expected);
        ops.state.lock().unwrap().fail_at = None;
        recover_unfinished_app_transaction_if_needed(paths, lease, ops).unwrap();
        assert_eq!(
            read_active_app_transaction(paths).unwrap().unwrap().state,
            expected
        );
        assert!(!evidence.exists());
    }

    #[test]
    fn terminal_journal_update_preserves_recovery_on_write_failure() {
        let e = setup_active_app_env("terminal-update");
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalJournal);
        let result =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).map(|_| ());
        verify_terminal_boundary(
            &e.paths,
            &e.lease,
            &e.ops,
            result,
            AppTransactionState::Committed,
        );
    }

    #[test]
    fn terminal_journal_rollback_preserves_recovery_on_write_failure() {
        let e = setup_active_app_env("terminal-rollback");
        run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalJournal);
        let result = rollback_app_bundle(&e.paths, &e.lease, &e.ops).map(|_| ());
        verify_terminal_boundary(
            &e.paths,
            &e.lease,
            &e.ops,
            result,
            AppTransactionState::Committed,
        );
    }

    #[test]
    fn terminal_journal_forward_preserves_recovery_on_write_failure() {
        let s = seed_crashed_update("terminal-forward", AppBundleRenameStage::Committed, true);
        s.fresh_ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalJournal);
        let result =
            recover_unfinished_app_transaction_if_needed(&s.env.paths, &s.env.lease, &s.fresh_ops)
                .map(|_| ());
        verify_terminal_boundary(
            &s.env.paths,
            &s.env.lease,
            &s.fresh_ops,
            result,
            AppTransactionState::Committed,
        );
    }

    #[test]
    fn terminal_journal_precommit_preserves_recovery_on_write_failure() {
        let e = setup_active_app_env("terminal-precommit");
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
        *e.ops.extra_inprocess_fault.lock().unwrap() = Some(AppTxFailurePoint::TerminalJournal);
        let result = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops);
        let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        let evidence =
            app_transactions_dir(&e.paths).join(tx_snapshot_dir_name(&journal.transaction_id));
        assert!(
            evidence.is_dir(),
            "recovery snapshot was removed before terminal journal write"
        );
        assert!(result.unwrap_err().contains("TerminalJournal"));
        assert_eq!(journal.state, AppTransactionState::RollingBack);
        assert_ne!(journal.state, AppTransactionState::RolledBack);

        e.ops.state.lock().unwrap().fail_at = None;
        *e.ops.extra_inprocess_fault.lock().unwrap() = None;
        let online_err =
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(
            online_err.contains("offline_maintenance_required"),
            "{online_err}"
        );
        assert!(evidence.is_dir());

        let mut journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        recover_pre_commit_from_journal(
            &e.paths,
            &mut journal,
            &e.ops,
            "offline maintenance retry after TerminalJournal",
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            read_active_app_transaction(&e.paths)
                .unwrap()
                .unwrap()
                .state,
            AppTransactionState::RolledBack
        );
        assert!(!evidence.exists());
    }

    #[test]
    fn terminal_journal_reaps_idempotently_after_terminal_write_but_before_cleanup() {
        let s = seed_crashed_update("terminal-gc", AppBundleRenameStage::Committed, true);
        let ops = &s.fresh_ops;
        let p = &s.env.paths;
        ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalWritten);
        let err = recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap_err();
        assert!(err.contains("TerminalWritten"), "{err}");
        let durable = read_active_app_transaction(p).unwrap().unwrap();
        assert_eq!(durable.state, AppTransactionState::Committed);
        let evidence = app_transactions_dir(p).join(tx_snapshot_dir_name(&s.tx_id));
        assert!(evidence.is_dir());
        let unrelated = app_transactions_dir(p).join("aptx-unrelated.snapshot");
        fs::create_dir(&unrelated).unwrap();
        ops.state.lock().unwrap().fail_at = None;
        let boot_count = ops.state.lock().unwrap().bootstrap_calls.len();
        for _ in 0..2 {
            assert_eq!(
                recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap(),
                AppTxRecoveryOutcome::Clean
            );
            assert!(!evidence.exists());
            assert!(unrelated.is_dir());
            assert_eq!(ops.state.lock().unwrap().bootstrap_calls.len(), boot_count);
        }
    }
    fn set_terminal_sync_fault(
        ops: &FakeAppTransactionOps,
        kind: AppTransactionKind,
        state: AppTransactionState,
        parent: &Path,
    ) {
        *ops.cleanup_sync_fault.lock().unwrap() = Some((kind, state, parent.to_owned()));
    }

    #[test]
    fn journal2_committed_rollback_reports_cleanup_pending_and_records_event() {
        let e = setup_active_app_env("journal2-rollback-result");
        run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        set_terminal_sync_fault(
            &e.ops,
            AppTransactionKind::Rollback,
            AppTransactionState::Committed,
            &app_transactions_dir(&e.paths),
        );
        let r = rollback_app_bundle(&e.paths, &e.lease, &e.ops)
            .expect("already committed rollback must return the committed result");
        assert_eq!(r["ok"], true);
        assert!(
            r["cleanup_error"]
                .as_str()
                .unwrap()
                .contains("injected cleanup fsync")
        );
        assert_eq!(r["evidence_recorded"], true);
        assert_eq!(r["cleanup_pending"], true);
        let db = rusqlite::Connection::open(e.paths.config_dir.join("state.db")).unwrap();
        let n: i64 = db.query_row("SELECT count(*) FROM service_events WHERE action='rollback' AND detail='restored-single_host_app_v1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            read_active_app_transaction(&e.paths)
                .unwrap()
                .unwrap()
                .state,
            AppTransactionState::Committed
        );
        *e.ops.cleanup_sync_fault.lock().unwrap() = None;
        assert_eq!(
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap(),
            AppTxRecoveryOutcome::Clean
        );
    }

    fn assert_cleanup_retries_absent_snapshot(
        tag: &str,
        stage: AppBundleRenameStage,
        terminal: AppTransactionState,
    ) {
        let s = seed_crashed_update(tag, stage, true);
        let (p, ops) = (&s.env.paths, &s.fresh_ops);
        let parent = app_transactions_dir(p);
        let snapshot = parent.join(tx_snapshot_dir_name(&s.tx_id));
        assert!(snapshot.is_dir());
        set_terminal_sync_fault(ops, AppTransactionKind::Update, terminal, &parent);
        let e1 = recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap_err();
        assert!(e1.contains("injected cleanup fsync"), "{e1}");
        assert!(
            !snapshot.exists(),
            "fault must occur after directory removal"
        );
        assert_eq!(
            read_active_app_transaction(p).unwrap().unwrap().state,
            terminal
        );
        let boots = ops.state.lock().unwrap().bootstrap_calls.len();
        let e2 = recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops)
            .expect_err("absent artifact does not establish parent fsync");
        assert!(e2.contains("injected cleanup fsync"), "{e2}");
        *ops.cleanup_sync_fault.lock().unwrap() = None;
        assert_eq!(
            recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap(),
            AppTxRecoveryOutcome::Clean
        );
        assert_eq!(ops.state.lock().unwrap().bootstrap_calls.len(), boots);
    }

    #[test]
    fn journal2_committed_retries_parent_fsync_for_already_absent_snapshot() {
        assert_cleanup_retries_absent_snapshot(
            "journal2-committed",
            AppBundleRenameStage::Committed,
            AppTransactionState::Committed,
        );
    }

    #[test]
    fn journal2_rolled_back_retries_parent_fsync_for_already_absent_snapshot() {
        let e = setup_active_app_env("journal2-rolledback");
        let parent = app_transactions_dir(&e.paths);
        let saw_snapshot_precondition =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let hook_paths = e.paths.clone();
            let hook_parent = parent.clone();
            let saw_flag = saw_snapshot_precondition.clone();
            *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| {
                if point == AppTxFailurePoint::RenameOldToBackup {
                    let j = read_active_app_transaction(&hook_paths).unwrap().unwrap();
                    let snapshot = hook_parent.join(tx_snapshot_dir_name(&j.transaction_id));
                    assert!(
                        snapshot.is_dir(),
                        "snapshot directory must exist before cleanup sync fault"
                    );
                    saw_flag.store(true, Ordering::SeqCst);
                }
            }));
        }
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
        set_terminal_sync_fault(
            &e.ops,
            AppTransactionKind::Update,
            AppTransactionState::RolledBack,
            &parent,
        );
        let e1 = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(e1.contains("injected cleanup fsync"), "{e1}");
        assert!(
            saw_snapshot_precondition.load(Ordering::SeqCst),
            "precondition snapshot.is_dir() must be observed before fault"
        );
        let j = read_active_app_transaction(&e.paths).unwrap().unwrap();
        let snapshot = parent.join(tx_snapshot_dir_name(&j.transaction_id));
        assert!(
            !snapshot.exists(),
            "fault must occur after directory removal"
        );
        assert_eq!(j.state, AppTransactionState::RolledBack);
        *e.ops.checkpoint_hook.lock().unwrap() = None;
        e.ops.state.lock().unwrap().fail_at = None;
        let boots = e.ops.state.lock().unwrap().bootstrap_calls.len();
        let e2 =
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(e2.contains("injected cleanup fsync"), "{e2}");
        *e.ops.cleanup_sync_fault.lock().unwrap() = None;
        assert_eq!(
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap(),
            AppTxRecoveryOutcome::Clean
        );
        assert_eq!(e.ops.state.lock().unwrap().bootstrap_calls.len(), boots);
    }

    #[test]
    fn journal2_boundary_between_journal_and_active_pointer_preserves_evidence() {
        {
            let s = seed_crashed_update(
                "journal2-pointer-committed",
                AppBundleRenameStage::Committed,
                true,
            );
            let (p, ops) = (&s.env.paths, &s.fresh_ops);
            let parent = app_transactions_dir(p);
            let snapshot = parent.join(tx_snapshot_dir_name(&s.tx_id));
            let old_ptr = fs::read(parent.join(ACTIVE_APP_TX_FILE)).unwrap();
            ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalBeforePointer);
            let err =
                recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap_err();
            assert!(err.contains("TerminalBeforePointer"), "{err}");
            assert_eq!(fs::read(parent.join(ACTIVE_APP_TX_FILE)).unwrap(), old_ptr);
            let j = read_active_app_transaction(p).unwrap().unwrap();
            assert_eq!(j.transaction_id, s.tx_id);
            assert_eq!(j.state, AppTransactionState::Committed);
            assert!(snapshot.is_dir());
            ops.state.lock().unwrap().fail_at = None;
            let boots = ops.state.lock().unwrap().bootstrap_calls.len();
            assert_eq!(
                recover_unfinished_app_transaction_if_needed(p, &s.env.lease, ops).unwrap(),
                AppTxRecoveryOutcome::Clean
            );
            assert!(!snapshot.exists());
            assert_eq!(ops.state.lock().unwrap().bootstrap_calls.len(), boots);
        }

        {
            let e = setup_active_app_env("journal2-pointer-rollback");
            let parent = app_transactions_dir(&e.paths);
            let pre_fault_state = std::sync::Arc::new(Mutex::new(None::<(String, Vec<u8>)>));
            {
                let hook_paths = e.paths.clone();
                let hook_parent = parent.clone();
                let slot = pre_fault_state.clone();
                *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| {
                    if point == AppTxFailurePoint::RenameOldToBackup {
                        let ptr_bytes = fs::read(hook_parent.join(ACTIVE_APP_TX_FILE)).unwrap();
                        let j = read_active_app_transaction(&hook_paths).unwrap().unwrap();
                        *slot.lock().unwrap() = Some((j.transaction_id, ptr_bytes));
                    }
                }));
            }
            e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
            *e.ops.extra_inprocess_fault.lock().unwrap() =
                Some(AppTxFailurePoint::TerminalBeforePointer);
            let err =
                run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
            assert!(err.contains("TerminalBeforePointer"), "{err}");
            let (failing_tx_id, old_ptr) = pre_fault_state
                .lock()
                .unwrap()
                .take()
                .expect("pre-fault pointer and tx id must be captured before fault");
            let j = read_active_app_transaction(&e.paths).unwrap().unwrap();
            assert_eq!(j.transaction_id, failing_tx_id);
            assert_eq!(j.state, AppTransactionState::RolledBack);
            let snapshot = parent.join(tx_snapshot_dir_name(&j.transaction_id));
            assert!(snapshot.is_dir());
            assert_eq!(fs::read(parent.join(ACTIVE_APP_TX_FILE)).unwrap(), old_ptr);
            *e.ops.checkpoint_hook.lock().unwrap() = None;
            e.ops.state.lock().unwrap().fail_at = None;
            *e.ops.extra_inprocess_fault.lock().unwrap() = None;
            let boots = e.ops.state.lock().unwrap().bootstrap_calls.len();
            assert_eq!(
                recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap(),
                AppTxRecoveryOutcome::Clean
            );
            assert!(!snapshot.exists());
            assert_eq!(e.ops.state.lock().unwrap().bootstrap_calls.len(), boots);
        }
    }

    fn monitor_preflight(e: &TestEnv, mode: &'static str) {
        let writer = rusqlite::Connection::open(e.paths.config_dir.join("state.db")).unwrap();
        writer
            .execute("CREATE TABLE h3_external_ack(id INTEGER PRIMARY KEY)", [])
            .unwrap();
        *e.ops.preflight_probe.lock().unwrap() = Some((mode, writer));
    }

    fn verify_ack(e: &TestEnv, before: usize) {
        assert_eq!(e.ops.state.lock().unwrap().stop_calls.len(), before);
        let reader = rusqlite::Connection::open(e.paths.config_dir.join("state.db")).unwrap();
        let count: i64 = reader
            .query_row(
                "SELECT count(*) FROM h3_external_ack WHERE id=42",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "preflight lost an acknowledged unrelated commit");
        assert_eq!(
            reader
                .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn live_ledger_update_refusal_retains_external_commit() {
        let e = setup_active_app_env("ack-update-refusal");
        monitor_preflight(&e, "update-reject");
        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(
            err.contains("injected refusal after external commit"),
            "{err}"
        );
        verify_ack(&e, 0);
    }

    #[test]
    fn live_ledger_update_noop_retains_external_commit() {
        let e = setup_active_app_env("ack-update-noop");
        monitor_preflight(&e, "update-noop");
        let result = run_app_bundle_update(
            &e.paths,
            &e.lease,
            &e.root.join("source-a"),
            "1.5.0",
            &e.ops,
        )
        .unwrap();
        assert_eq!(result["unchanged"], true);
        verify_ack(&e, 0);
    }

    #[test]
    fn live_ledger_update_signature_refusal_retains_external_commit() {
        let e = setup_active_app_env("ack-update-sig");
        monitor_preflight(&e, "verify-reject");
        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(
            err.contains("injected refusal after external commit"),
            "{err}"
        );
        verify_ack(&e, 0);
    }

    #[test]
    fn live_ledger_rollback_signature_refusal_retains_external_commit() {
        let e = setup_active_app_env("ack-rollback-sig");
        run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        let before = e.ops.state.lock().unwrap().stop_calls.len();
        monitor_preflight(&e, "verify-reject");
        let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(
            err.contains("injected refusal after external commit"),
            "{err}"
        );
        verify_ack(&e, before);
    }

    #[test]
    fn live_ledger_preflight_opens_only_existing_schema_without_migration() {
        let parent = isolated_root("preflight-no-migrate");
        let _cleanup = RootCleanup(parent.clone());
        let dir = parent.join("state");
        assert!(StateStore::open_existing_for_service_preflight(&dir).is_err());
        assert!(!dir.exists());
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");
        assert!(StateStore::open_existing_for_service_preflight(&dir).is_err());
        assert!(!db.exists());
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer
            .execute("CREATE TABLE legacy_marker (id INTEGER)", [])
            .unwrap();
        drop(writer);
        let before = fs::read(&db).unwrap();
        let reader = StateStore::open_existing_for_service_preflight(&dir).unwrap();
        assert!(reader.active_runtime_generation().is_err());
        assert!(
            reader
                .execute("CREATE TABLE forbidden(id INTEGER)")
                .is_err()
        );
        drop(reader);
        assert_eq!(fs::read(&db).unwrap(), before);
    }

    #[test]
    fn fenced_precommit_recovery_restores_ledger_snapshot_and_mismatched_fence_fails_closed() {
        // Main path: proven snapshot + matching ContinuousLedgerFence restores state.db* bytes.
        {
            let seed = seed_crashed_update(
                "fenced-restore-ok",
                AppBundleRenameStage::OldHostStopped,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.recovery.as_mut().unwrap().ledger_restore_proven = true;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();

            let db = StateStore::open_in_dir(&seed.env.paths.config_dir, "state").unwrap();
            db.record_service_event("fenced_test", "ok", None, now_ms_i64(), Some("mutated"))
                .unwrap();
            drop(db);
            assert_ne!(
                snapshot_ledger_bytes(&seed.env.paths.config_dir),
                seed.ledger_a_bytes
            );

            let fence =
                ContinuousLedgerFence::new_for_test(&seed.tx_id, &seed.env.paths.config_dir);
            let outcome = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "fenced test failure",
                false,
                Some(&fence),
            )
            .unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::RestoredOld {
                    transaction_id: seed.tx_id.clone(),
                    restored_generation: Some(seed.env.gen_a.clone()),
                }
            );
            assert_eq!(
                snapshot_ledger_bytes(&seed.env.paths.config_dir),
                seed.ledger_a_bytes
            );
        }

        // Failure path: missing ledger_restore_proven or mismatched fence fails closed
        // and leaves state.db and snapshot intact.
        {
            let seed = seed_crashed_update(
                "fenced-restore-mismatch",
                AppBundleRenameStage::OldHostStopped,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            let before = snapshot_ledger_bytes(&seed.env.paths.config_dir);
            let wrong_fence = ContinuousLedgerFence::new_for_test(
                "aptx-wrong-tx-000",
                &seed.env.paths.config_dir,
            );
            let err = recover_pre_commit_from_journal(
                &seed.env.paths,
                &mut journal,
                &seed.fresh_ops,
                "fenced test mismatch",
                false,
                Some(&wrong_fence),
            )
            .unwrap_err();
            assert!(err.contains("status=recovery_failed"), "{err}");
            assert!(err.contains("continuous writer fence"), "{err}");
            assert_eq!(snapshot_ledger_bytes(&seed.env.paths.config_dir), before);
            assert!(
                app_transactions_dir(&seed.env.paths)
                    .join(tx_snapshot_dir_name(&seed.tx_id))
                    .is_dir()
            );
        }
    }

    #[test]
    fn initial_journal_write_failure_preserves_evidence_and_leaves_db_untouched() {
        // Update path: failure at InitialJournal preserves snapshot, plist backup, and staging bundle.
        {
            let e = setup_active_app_env("initial-journal-update");
            let ledger_before = snapshot_ledger_bytes(&e.paths.config_dir);
            e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::InitialJournal);
            let err =
                run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
            assert!(err.contains("InitialJournal"), "{err}");
            assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);
            let tx_dir = app_transactions_dir(&e.paths);
            assert!(
                fs::read_dir(&tx_dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".snapshot")),
                "snapshot directory must be preserved when InitialJournal fails"
            );
            assert!(
                fs::read_dir(&e.paths.backups_dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .contains(".rust-server.")),
                "plist backup must be preserved when InitialJournal fails"
            );
            assert!(
                !sibling_temp_entries(&e.paths.applications_dir).is_empty(),
                "staging bundle must be preserved when InitialJournal fails"
            );
        }

        // Rollback path: failure at InitialJournal preserves snapshot and staging bundle.
        {
            let e = setup_active_app_env("initial-journal-rollback");
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
            let ledger_before = snapshot_ledger_bytes(&e.paths.config_dir);
            e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::InitialJournal);
            let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
            assert!(err.contains("InitialJournal"), "{err}");
            assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);
            assert!(
                !sibling_temp_entries(&e.paths.applications_dir).is_empty(),
                "rollback staging bundle must be preserved when InitialJournal fails"
            );
        }
    }

    #[test]
    fn initial_journal_before_pointer_preserves_evidence_and_surfaces_unpointed_journal() {
        let e = setup_active_app_env("initial-before-pointer");
        let ledger_before = snapshot_ledger_bytes(&e.paths.config_dir);
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::InitialBeforePointer);
        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(err.contains("InitialBeforePointer"), "{err}");
        assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);

        let tx_dir = app_transactions_dir(&e.paths);
        assert!(!tx_dir.join(ACTIVE_APP_TX_FILE).exists());
        assert!(has_active_app_transaction_file(&e.paths.config_dir).unwrap());
        let unpointed = read_active_app_transaction(&e.paths)
            .unwrap()
            .expect("unpointed InProgress journal must be discovered");
        assert_eq!(unpointed.state, AppTransactionState::InProgress);
        assert!(!unpointed.cutover_committed);
        assert!(
            tx_dir
                .join(tx_snapshot_dir_name(&unpointed.transaction_id))
                .is_dir()
        );
        assert!(!sibling_temp_entries(&e.paths.applications_dir).is_empty());

        e.ops.state.lock().unwrap().fail_at = None;
        let rec_err =
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(
            rec_err.contains("offline_maintenance_required"),
            "{rec_err}"
        );
        assert!(rec_err.contains(&unpointed.transaction_id), "{rec_err}");
        assert!(
            tx_dir
                .join(tx_snapshot_dir_name(&unpointed.transaction_id))
                .is_dir()
        );
    }

    #[test]
    fn snapshot_midwrite_failure_preserves_fsynced_evidence_dir() {
        for (fault_point, label) in [
            (
                AppTxFailurePoint::SnapshotFirstFileParentSync,
                "SnapshotFirstFileParentSync",
            ),
            (
                AppTxFailurePoint::SnapshotAfterFirstFile,
                "SnapshotAfterFirstFile",
            ),
        ] {
            // Update path: failure after plist.bak rename leaves snapshot dir intact.
            {
                let e = setup_active_app_env(&format!("snapshot-midwrite-update-{label}"));
                e.ops.state.lock().unwrap().fail_at = Some(fault_point);
                let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops)
                    .unwrap_err();
                assert!(err.contains(label), "{err}");
                let tx_dir = app_transactions_dir(&e.paths);
                let snap_dirs: Vec<_> = fs::read_dir(&tx_dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".snapshot"))
                    .collect();
                assert_eq!(snap_dirs.len(), 1);
                assert!(snap_dirs[0].path().join("plist.bak").is_file());
            }

            // Rollback path: failure after plist.bak rename leaves snapshot dir and staging intact.
            {
                let e = setup_active_app_env(&format!("snapshot-midwrite-rollback-{label}"));
                run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
                e.ops.state.lock().unwrap().fail_at = Some(fault_point);
                let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
                assert!(err.contains(label), "{err}");
                let tx_dir = app_transactions_dir(&e.paths);
                let snap_dirs: Vec<_> = fs::read_dir(&tx_dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".snapshot"))
                    .collect();
                assert_eq!(snap_dirs.len(), 1);
                assert!(snap_dirs[0].path().join("plist.bak").is_file());
                assert!(!sibling_temp_entries(&e.paths.applications_dir).is_empty());
            }
        }
    }

    #[test]
    fn rolling_back_exemption_refuses_new_generation_and_wrong_pid_before_state_open() {
        // Unit boundary checks on RollingBack + cutover_committed=false + held lock.
        {
            let seed = seed_crashed_update(
                "rolling-back-binding",
                AppBundleRenameStage::NewMovedToStable,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.state = AppTransactionState::RollingBack;
            journal.cutover_committed = false;
            write_app_transaction_journal(&seed.env.paths, &journal).unwrap();

            let expected_pid = 4242;
            seed.fresh_ops.state.lock().unwrap().pid = Some(expected_pid);
            // New generation with matching PID must be refused.
            let new_gen_err = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                expected_pid,
                Some(&seed.gen_b),
            )
            .unwrap_err();
            assert!(
                new_gen_err.contains("precommit_candidate_not_admitted"),
                "{new_gen_err}"
            );
            // Old generation with wrong PID must be refused.
            let wrong_pid_err = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                expected_pid + 123,
                Some(&seed.env.gen_a),
            )
            .unwrap_err();
            assert!(
                wrong_pid_err.contains("precommit_candidate_not_admitted"),
                "{wrong_pid_err}"
            );
            // Only old generation + matching PID is admitted.
            let ok = recover_app_transaction_on_host_start_in(
                &seed.env.paths,
                &seed.fresh_ops,
                expected_pid,
                Some(&seed.env.gen_a),
            )
            .unwrap();
            assert_eq!(ok, HostStartRecoveryAction::Proceed);
        }

        // Real subprocess host run under RollingBack + cutover_committed=false + new generation
        // must be refused before opening StateStore.
        {
            use std::os::unix::fs::PermissionsExt;
            let s = seed_crashed_update(
                "real-boot-rolling-back",
                AppBundleRenameStage::Bootstrapped,
                true,
            );
            let mut journal = read_active_app_transaction(&s.env.paths).unwrap().unwrap();
            journal.state = AppTransactionState::RollingBack;
            journal.cutover_committed = false;
            write_app_transaction_journal(&s.env.paths, &journal).unwrap();

            let p = &s.env.paths;
            let db = p.config_dir.join("state.db");
            fs::set_permissions(&db, fs::Permissions::from_mode(0o640)).unwrap();
            let before = snapshot_ledger_bytes(&p.config_dir);
            let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = occupied.local_addr().unwrap().port().to_string();

            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "--ignored",
                    "service_manager::macos::app_tx::tests::actual_boot_precommit_helper",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &p.home)
                .env("TMPDIR", fs::canonicalize(std::env::temp_dir()).unwrap())
                .env(
                    "HERDR_MCP_CONFIG_DIR",
                    fs::canonicalize(&p.config_dir).unwrap(),
                )
                .env(
                    "HERDR_MCP_STATE_DIR",
                    fs::canonicalize(&p.config_dir).unwrap(),
                )
                .env("HERDR_MCP_INSTANCE", p.instance.name().unwrap())
                .env("HERDR_MCP_RUNTIME_BACKEND", "none")
                .env("HERDR_MCP_RUNTIME_GENERATION", &s.gen_b)
                .env("HERDR_MCP_CHILD_REGISTRY", "0")
                .env("HERDR_MCP_TOKEN", "isolated-test-only")
                .env("H3_BOOT_ROLE", "host")
                .env("H3_OCCUPIED_PORT", port)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let detail = String::from_utf8_lossy(&out.stderr);
            assert!(
                detail.contains("precommit_candidate_not_admitted"),
                "{detail}"
            );
            let mode = fs::symlink_metadata(&db).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
            assert_eq!(snapshot_ledger_bytes(&p.config_dir), before);
        }
    }

    #[test]
    fn commit_journal_write_failure_surfaces_first_error_and_recovers_forward_from_db_generation() {
        // Update path: failure after DB commit surfaces first error and recovers forward.
        {
            let e = setup_active_app_env("commit-split-update");
            e.ops.state.lock().unwrap().fail_at =
                Some(AppTxFailurePoint::AfterDbCommitBeforeJournal);
            let err =
                run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
            assert!(
                err.contains("AfterDbCommitBeforeJournal"),
                "must surface first journal error without masking: {err}"
            );
            assert!(
                !err.contains("refusing pre-commit recovery"),
                "must not pass mutated committed journal to pre-commit recovery: {err}"
            );

            let disk_journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
            assert!(!disk_journal.cutover_committed);
            assert_eq!(
                disk_journal.app_bundle.rename_stage,
                AppBundleRenameStage::Bootstrapped
            );
            let gen_b = disk_journal.app_bundle.new_generation_id.clone();

            e.ops.state.lock().unwrap().fail_at = None;
            let outcome =
                recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap();
            assert_eq!(
                outcome,
                AppTxRecoveryOutcome::CompletedForward {
                    transaction_id: disk_journal.transaction_id,
                    active_generation: gen_b,
                }
            );
            assert_eq!(
                read_active_app_transaction(&e.paths)
                    .unwrap()
                    .unwrap()
                    .state,
                AppTransactionState::Committed
            );
        }

        // Rollback path: failure after DB commit surfaces first error and recovers forward on host start.
        {
            let e = setup_active_app_env("commit-split-rollback");
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
            e.ops.state.lock().unwrap().fail_at =
                Some(AppTxFailurePoint::AfterDbCommitBeforeJournal);
            let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
            assert!(
                err.contains("AfterDbCommitBeforeJournal"),
                "must surface first journal error without masking: {err}"
            );
            assert!(!err.contains("refusing pre-commit recovery"), "{err}");
            let disk_journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
            assert!(!disk_journal.cutover_committed);
            e.ops.state.lock().unwrap().fail_at = None;
            let pid_a = e.ops.service_pid(&e.paths.service_label).unwrap();
            drop(e.lease);
            let action =
                recover_app_transaction_on_host_start_in(&e.paths, &e.ops, pid_a, Some(&e.gen_a))
                    .unwrap();
            assert_eq!(action, HostStartRecoveryAction::Proceed);
            let _lease = ServiceMutationLease::acquire(&e.paths.config_dir).unwrap();
            assert_eq!(
                read_active_app_transaction(&e.paths)
                    .unwrap()
                    .unwrap()
                    .state,
                AppTransactionState::Committed
            );
        }
    }

    struct HelperPrecommitOps(u64);
    impl AppTransactionOps for HelperPrecommitOps {
        fn expected_identity(&self, _: &Path) -> Result<SignedIdentity, String> {
            unreachable!("not used in precommit startup helper")
        }
        fn sign_and_verify_bundle(
            &self,
            _: &Path,
            _: &Path,
            _: &SignedIdentity,
        ) -> Result<VerifiedAppBundle, String> {
            unreachable!("not used in precommit startup helper")
        }
        fn verify_bundle(
            &self,
            _: &Path,
            _: &SignedIdentity,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<VerifiedAppBundle, String> {
            unreachable!("not used in precommit startup helper")
        }
        fn label_loaded_state(&self, _: &str) -> Option<bool> {
            Some(true)
        }
        fn service_pid(&self, _: &str) -> Option<u64> {
            Some(self.0)
        }
        fn stop_and_prove_exit(&self, _: &str, _: Option<u64>) -> Result<(), String> {
            unreachable!("not used in precommit startup helper")
        }
        fn bootstrap(&self, _: &Path, _: &str) -> Result<(), String> {
            unreachable!("not used in precommit startup helper")
        }
        fn verify_running_host(
            &self,
            _: &ServiceDescriptor,
            _: u16,
            _: &str,
            _: &str,
        ) -> Result<u64, String> {
            unreachable!("not used in precommit startup helper")
        }
        fn verify_single_owner_sidecars_absent(&self, _: &ServicePaths) -> Result<(), String> {
            unreachable!("not used in precommit startup helper")
        }
        fn verify_non_health_watchdog_sidecars_absent(
            &self,
            _: &ServicePaths,
        ) -> Result<(), String> {
            unreachable!("not used in precommit startup helper")
        }
    }

    #[test]
    #[ignore = "private subprocess helper for real precommit candidate order test"]
    fn real_precommit_candidate_host_helper() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let config_dir = PathBuf::from(std::env::var_os("HERDR_MCP_CONFIG_DIR").unwrap());
        let apps_dir = PathBuf::from(std::env::var_os("H3_PRECOMMIT_APPS").unwrap());
        let instance = InstanceId::parse(&std::env::var("HERDR_MCP_INSTANCE").unwrap()).unwrap();
        let port: u16 = std::env::var("H3_PRECOMMIT_PORT").unwrap().parse().unwrap();
        let label = std::env::var("H3_PRECOMMIT_LABEL").unwrap();
        let generation = std::env::var("HERDR_MCP_RUNTIME_GENERATION").unwrap();
        let expected_tx_id = std::env::var("H3_PRECOMMIT_TX_ID").unwrap();
        let expect_commit_abort =
            std::env::var("H3_PRECOMMIT_EXPECT_COMMIT_ABORT").as_deref() == Ok("1");
        let mut paths = ServicePaths::for_values(
            instance,
            home.clone(),
            config_dir,
            home.join("unused-src"),
            home.join("unused-orch"),
            home.join("unused-sock"),
        );
        paths.applications_dir = apps_dir;
        paths.service_label = label;
        paths.port = port;

        let self_pid = u64::from(std::process::id());
        let action = recover_app_transaction_on_host_start_in(
            &paths,
            &HelperPrecommitOps(self_pid),
            self_pid,
            Some(&generation),
        )
        .expect("real host helper startup admission failed");
        let journal = read_active_app_transaction(&paths).unwrap().unwrap();
        assert_eq!(journal.transaction_id, expected_tx_id);
        assert!(!journal.cutover_committed);
        if journal.app_bundle.new_generation_id == generation {
            assert_eq!(journal.state, AppTransactionState::InProgress);
            assert_eq!(
                journal.app_bundle.rename_stage,
                AppBundleRenameStage::Bootstrapped
            );
            assert_eq!(
                action,
                HostStartRecoveryAction::PrecommitHealthOnly {
                    transaction_id: expected_tx_id.clone(),
                    generation_id: generation.clone(),
                    config_dir: paths.config_dir.clone(),
                }
            );
        } else {
            assert!(!expect_commit_abort);
            assert_eq!(
                journal.app_bundle.old_generation_id.as_deref(),
                Some(generation.as_str())
            );
            assert!(
                journal.state == AppTransactionState::RollingBack
                    || (journal.state == AppTransactionState::RolledBack
                        && journal.app_bundle.rename_stage == AppBundleRenameStage::RestoredOld),
                "unexpected restored old host journal: {journal:?}"
            );
            assert_eq!(action, HostStartRecoveryAction::Proceed);
        }

        let (stdin_tx, stdin_rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 8];
            let _ = std::io::stdin().read(&mut buf);
            let _ = stdin_tx.send(());
        });

        let _env_guard = crate::test_env::lock();
        let lock_token = crate::test_env::lock_token_if_owned();
        assert!(lock_token.is_some(), "test_env::lock must mint a token");
        thread_local! {
            static ADOPTED_LOCK: std::cell::RefCell<Option<crate::test_env::AdoptedLock>> =
                const { std::cell::RefCell::new(None) };
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .on_thread_start(move || {
                let adopted = crate::test_env::adopt_lock_token(lock_token);
                ADOPTED_LOCK.with(|slot| {
                    *slot.borrow_mut() = adopted;
                });
            })
            .on_thread_stop(|| {
                let _ = ADOPTED_LOCK.try_with(|slot| {
                    *slot.borrow_mut() = None;
                });
            })
            .enable_all()
            .build()
            .unwrap();
        let run_result = rt.block_on(crate::host::run_host_for_precommit_test(
            port,
            crate::runtime_adapter::RuntimeBackendSelection {
                backend: crate::runtime_adapter::RuntimeBackend::None,
                source: "test",
                herdr_core_socket: None,
            },
            action,
            async move {
                let _ = stdin_rx.await;
            },
        ));
        let expected_abort = expect_commit_abort.then(|| {
            format!(
                "precommit candidate aborted before commit: {}",
                format_recovery_blocked_error(
                    "precommit_candidate_not_admitted",
                    Some(&expected_tx_id),
                    Some(AppBundleRenameStage::Bootstrapped),
                    "host does not match expected old generation or service PID during rollback",
                    "leave the active rollback intact; do not admit an unauthorized host",
                )
            )
        });
        match run_result {
            Ok(exit) => assert_eq!(exit, std::process::ExitCode::SUCCESS),
            Err(error) if expected_abort.as_deref() == Some(error.as_str()) => {
                let aborted = read_active_app_transaction(&paths).unwrap().unwrap();
                assert_eq!(aborted.transaction_id, expected_tx_id);
                assert!(!aborted.cutover_committed);
                assert_eq!(aborted.state, AppTransactionState::RollingBack);
            }
            Err(error) => panic!("real host helper failed unexpectedly: {error}"),
        }
    }

    fn wait_for_real_business_admission(
        ops: &FakeAppTransactionOps,
        port: u16,
        expected_generation: &str,
        pid: u64,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(800))
            .build()
            .unwrap();
        while std::time::Instant::now() < deadline {
            {
                let st = ops.state.lock().unwrap();
                assert_eq!(st.pid, Some(pid));
                let expected_gen = Some(expected_generation);
                assert_eq!(st.running_generation.as_deref(), expected_gen);
            }
            {
                let mut guard = ops.real_candidate_child.lock().unwrap();
                let active = guard.as_mut().expect("missing real host helper");
                assert_eq!(u64::from(active.child.id()), pid);
                if let Some(status) = active.child.try_wait().unwrap() {
                    active.reaped = true;
                    panic!("real host helper pid={pid} gen={expected_generation} exited: {status}");
                }
            }
            if let Some(health) = fetch_health_payload(port)
                && host_health_matches(&health, expected_generation, pid)
            {
                let resp = client
                    .post(format!("http://127.0.0.1:{port}/mcp"))
                    .header("Authorization", "Bearer isolated-precommit-test-only")
                    .header("Accept", "application/json, text/event-stream")
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "clientInfo": { "name": "precommit-e2e", "version": "1.0" }
                        }
                    }))
                    .send()
                    .unwrap();
                assert_eq!(resp.status(), reqwest::StatusCode::OK);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        panic!(
            "candidate pid={pid} generation={expected_generation} never transitioned to business admission on port {port}"
        );
    }

    #[test]
    fn real_app_tx_precommit_candidate_serves_health_only_until_commit_for_update_and_rollback() {
        use std::os::unix::fs::PermissionsExt;

        let mut e = setup_active_app_env("real-precommit-order");
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        e.paths.port = port;
        let updated_plist = build_updated_app_plist(
            &e.paths,
            &describe_service(Some(&e.plist_a), &e.paths).unwrap(),
            &e.gen_a,
        )
        .unwrap();
        fs::write(&e.paths.plist, &updated_plist).unwrap();
        e.plist_a = updated_plist;

        let db_path = e.paths.config_dir.join("state.db");
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
        let ledger_before_update = snapshot_ledger_bytes(&e.paths.config_dir);

        *e.ops.real_candidate_config.lock().unwrap() = Some(RealCandidateConfig {
            home: e.paths.home.clone(),
            config_dir: e.paths.config_dir.clone(),
            applications_dir: e.paths.applications_dir.clone(),
            instance: e.paths.instance.name().unwrap().to_owned(),
            port,
            expected_ledger_before: ledger_before_update,
        });

        // 1. Update path: Bootstrapped -> real precommit /health (503 /mcp, state.db untouched) -> Commit -> business /health + 200 /mcp.
        let update_res =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        let gen_b = update_res["generation"].as_str().unwrap().to_owned();
        let update_pid = update_res["host_pid"].as_u64().unwrap();
        {
            let guard = e.ops.real_candidate_child.lock().unwrap();
            assert!(guard.as_ref().unwrap().observed_precommit_503);
        }
        wait_for_real_business_admission(&e.ops, port, &gen_b, update_pid);
        // Stop the candidate before initiating rollback (simulating next lifecycle transition).
        e.ops
            .stop_and_prove_exit(&e.paths.service_label, Some(update_pid))
            .unwrap();
        // Re-arm running state for rollback preflight.
        {
            let mut st = e.ops.state.lock().unwrap();
            st.loaded = true;
            st.pid = Some(update_pid);
            st.running_generation = Some(gen_b.clone());
        }

        // 2. Rollback/downgrade path: Bootstrapped -> real precommit /health (503 /mcp, state.db untouched) -> Commit -> business /health + 200 /mcp.
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
        let ledger_before_rollback = snapshot_ledger_bytes(&e.paths.config_dir);
        e.ops
            .real_candidate_config
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .expected_ledger_before = ledger_before_rollback;

        let rb_res = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap();
        let rb_pid = rb_res["host_pid"].as_u64().unwrap();
        assert_eq!(rb_res["to_generation"], e.gen_a);
        {
            let guard = e.ops.real_candidate_child.lock().unwrap();
            assert!(guard.as_ref().unwrap().observed_precommit_503);
        }
        wait_for_real_business_admission(&e.ops, port, &e.gen_a, rb_pid);
        e.ops
            .stop_and_prove_exit(&e.paths.service_label, Some(rb_pid))
            .unwrap();

        // 3. Abort at Commit before journal commit: candidate never opens business StateStore,
        //    and pre-commit recovery restores old generation cleanly.
        {
            let mut st = e.ops.state.lock().unwrap();
            st.loaded = true;
            st.pid = Some(rb_pid);
            st.running_generation = Some(e.gen_a.clone());
            st.fail_at = Some(AppTxFailurePoint::Commit);
        }
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
        let ledger_before_abort = snapshot_ledger_bytes(&e.paths.config_dir);
        e.ops
            .real_candidate_config
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .expected_ledger_before = ledger_before_abort;
        let abort_err =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(abort_err.contains("Commit"), "{abort_err}");
        assert_eq!(
            current_target(&e.paths).unwrap().unwrap(),
            PathBuf::from("generations").join(&e.gen_a)
        );
        let aborted_journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert_eq!(aborted_journal.state, AppTransactionState::RolledBack);
        assert_eq!(
            aborted_journal.app_bundle.rename_stage,
            AppBundleRenameStage::RestoredOld
        );
        assert!(!aborted_journal.cutover_committed);
        assert_eq!(
            aborted_journal.app_bundle.old_generation_id.as_deref(),
            Some(e.gen_a.as_str())
        );
        assert_eq!(aborted_journal.app_bundle.new_generation_id, gen_b);

        let restored_old_pid = {
            let st = e.ops.state.lock().unwrap();
            assert!(st.loaded, "restored old host not loaded");
            assert_eq!(st.running_generation.as_deref(), Some(e.gen_a.as_str()));
            let state_pid = st.pid.expect("restored old host pid missing");
            assert_ne!(state_pid, rb_pid);
            state_pid
        };
        {
            let guard = e.ops.real_candidate_child.lock().unwrap();
            let active = guard.as_ref().expect("missing restored old host helper");
            assert_eq!(u64::from(active.child.id()), restored_old_pid);
            assert!(!active.observed_precommit_503);
        }
        wait_for_real_business_admission(&e.ops, port, &e.gen_a, restored_old_pid);
        e.ops
            .stop_and_prove_exit(&e.paths.service_label, Some(restored_old_pid))
            .unwrap();
        assert!(e.ops.real_candidate_child.lock().unwrap().is_none());
    }

    #[test]
    fn hung_real_candidate_child_returns_err_preserves_slot_and_drop_reaps_on_poison() {
        let spawn_hung_child = || -> RealCandidateChild {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("10")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn /bin/sleep fixture");
            let stdin = child.stdin.take();
            RealCandidateChild {
                child,
                stdin,
                expected_db_path: PathBuf::new(),
                expected_ledger_before: std::collections::BTreeMap::new(),
                observed_precommit_503: false,
                reaped: false,
            }
        };

        // 1. Deadline exceeded must always return Err (even when SIGKILL + reap succeeds),
        //    keep the slot populated with `reaped = true`, and avoid clearing state.
        let ops = FakeAppTransactionOps::new(fake_identity("AA"));
        let hung = spawn_hung_child();
        let hung_pid = hung.child.id();
        *ops.real_candidate_child.lock().unwrap() = Some(hung);
        {
            let mut st = ops.state.lock().unwrap();
            st.loaded = true;
            st.pid = Some(u64::from(hung_pid));
        }
        let err = ops
            .stop_and_prove_exit("dev.herdr-mcp.hung-test", Some(u64::from(hung_pid)))
            .expect_err("hung helper exceeding graceful shutdown deadline must return Err");
        assert!(
            err.contains("exceeded graceful shutdown deadline"),
            "unexpected error: {err}"
        );
        {
            let guard = ops.real_candidate_child.lock().unwrap();
            let active = guard.as_ref().expect("slot must remain populated on Err");
            assert_eq!(active.child.id(), hung_pid);
            assert!(active.reaped);
        }
        assert!(ops.state.lock().unwrap().loaded);
        let hung_os_pid = libc::pid_t::try_from(hung_pid).unwrap();
        assert_eq!(unsafe { libc::kill(hung_os_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        drop(ops);

        // 2. Poisoned mutex must still be cleaned up in Drop via get_mut() + into_inner().
        let ops_poison = FakeAppTransactionOps::new(fake_identity("AA"));
        let poison_child = spawn_hung_child();
        let poison_pid = poison_child.child.id();
        *ops_poison.real_candidate_child.lock().unwrap() = Some(poison_child);
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ops_poison.real_candidate_child.lock().unwrap();
            std::panic::resume_unwind(Box::new("simulated mutex poison"));
        }));
        assert!(unwind.is_err());
        assert!(ops_poison.real_candidate_child.is_poisoned());
        drop(ops_poison);

        let poison_os_pid = libc::pid_t::try_from(poison_pid).unwrap();
        assert_eq!(unsafe { libc::kill(poison_os_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn precommit_poll_requires_matching_pid_and_post_fsync_pointer_marker() {
        let seed = seed_crashed_update("poll-post-fsync", AppBundleRenameStage::Bootstrapped, true);
        let self_pid = 4242u64;
        let mut journal = read_active_app_transaction(&seed.env.paths)
            .unwrap()
            .unwrap();
        let tx_dir = app_transactions_dir(&seed.env.paths);
        let journal_path = tx_dir.join(app_tx_journal_filename(&journal.transaction_id));

        // Missing new_owner_pid must abort even when cutover_committed=true.
        journal.cutover_committed = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        journal.app_bundle.new_owner_pid = None;
        atomic_write_fsynced(&journal_path, &serde_json::to_vec(&journal).unwrap(), 0o600).unwrap();
        assert!(matches!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Aborted(_)
        ));

        // Matching new_owner_pid in <tx>.json while active.json still lacks
        // post-fsync cutover_committed=true must Wait while lock is held, then Abort if dropped.
        journal.app_bundle.new_owner_pid = Some(self_pid);
        atomic_write_fsynced(&journal_path, &serde_json::to_vec(&journal).unwrap(), 0o600).unwrap();
        assert_eq!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Wait
        );

        let lease = seed.env.lease;
        drop(lease);
        assert!(matches!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Aborted(_)
        ));

        // Once write_app_transaction_journal syncs <tx>.json + dir and writes active.json,
        // poll_precommit_candidate_status returns Committed.
        write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
        assert_eq!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Committed
        );

        // RecoveryFailed must NEVER write cutover_committed=true into active.json and
        // poll_precommit_candidate_status must NEVER yield Committed even if PID/pointer match.
        journal.state = AppTransactionState::RecoveryFailed;
        write_app_transaction_journal(&seed.env.paths, &journal).unwrap();
        let ptr_bytes = fs::read(tx_dir.join(ACTIVE_APP_TX_FILE)).unwrap();
        let ptr: ActiveAppTransactionPointer = serde_json::from_slice(&ptr_bytes).unwrap();
        assert!(!ptr.cutover_committed);
        assert_eq!(ptr.committed_owner_pid, None);
        assert!(matches!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Aborted(reason) if reason.contains("recovery_failed")
        ));
        let tampered_ptr = ActiveAppTransactionPointer {
            schema_version: APP_METADATA_SCHEMA_VERSION,
            transaction_id: journal.transaction_id.clone(),
            journal_file: app_tx_journal_filename(&journal.transaction_id),
            cutover_committed: true,
            committed_owner_pid: Some(self_pid),
        };
        atomic_write_fsynced(
            &tx_dir.join(ACTIVE_APP_TX_FILE),
            &serde_json::to_vec(&tampered_ptr).unwrap(),
            0o600,
        )
        .unwrap();
        assert!(matches!(
            poll_precommit_candidate_status(
                &seed.env.paths.config_dir,
                &seed.tx_id,
                &seed.gen_b,
                self_pid,
            ),
            PrecommitPollOutcome::Aborted(reason) if reason.contains("recovery_failed")
        ));
    }

    #[test]
    fn host_start_and_precheck_in_after_db_commit_before_journal_never_proceed_while_locked() {
        let e = setup_active_app_env("after-db-before-journal-host");
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::AfterDbCommitBeforeJournal);
        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(err.contains("AfterDbCommitBeforeJournal"), "{err}");

        let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert!(!journal.cutover_committed);
        assert_eq!(
            journal.app_bundle.rename_stage,
            AppBundleRenameStage::Bootstrapped
        );
        let tx_id = journal.transaction_id.clone();
        let gen_b = journal.app_bundle.new_generation_id.clone();
        let self_pid = e.ops.service_pid(&e.paths.service_label).unwrap();
        let tx_dir = app_transactions_dir(&e.paths);

        e.ops.state.lock().unwrap().fail_at = None;

        // Coordinator still holds `e.lease`: neither precheck nor host start may Proceed!
        let precheck = precheck_app_journal_before_host_reap_disposition_in(
            &e.paths.config_dir,
            self_pid,
            Some(&gen_b),
            |_| Some(self_pid),
        )
        .unwrap();
        assert_eq!(
            precheck,
            Some(PrecommitHostDisposition::PrecommitHealthOnly {
                transaction_id: tx_id.clone(),
                generation_id: gen_b.clone(),
            })
        );
        let action =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, self_pid, Some(&gen_b))
                .unwrap();
        assert_eq!(
            action,
            HostStartRecoveryAction::PrecommitHealthOnly {
                transaction_id: tx_id.clone(),
                generation_id: gen_b.clone(),
                config_dir: e.paths.config_dir.clone(),
            }
        );

        // Wrong generation or wrong PID must be refused while coordinator holds lock.
        let wrong_gen_err =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, self_pid, Some(&e.gen_a))
                .unwrap_err();
        assert!(
            wrong_gen_err.contains("precommit_candidate_not_admitted"),
            "{wrong_gen_err}"
        );

        // Post-journal, pre-pointer window (journal flipped to cutover_committed=true
        // with new_owner_pid=Some(self_pid), active.json pointer still has cutover_committed=false)
        // must STILL enter PrecommitHealthOnly.
        let mut half_journal = journal.clone();
        half_journal.cutover_committed = true;
        half_journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        half_journal.app_bundle.new_owner_pid = Some(self_pid);
        atomic_write_fsynced(
            &tx_dir.join(app_tx_journal_filename(&tx_id)),
            &serde_json::to_vec(&half_journal).unwrap(),
            0o600,
        )
        .unwrap();
        let half_action =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, self_pid, Some(&gen_b))
                .unwrap();
        assert_eq!(
            half_action,
            HostStartRecoveryAction::PrecommitHealthOnly {
                transaction_id: tx_id.clone(),
                generation_id: gen_b.clone(),
                config_dir: e.paths.config_dir.clone(),
            }
        );

        // Restore unflipped journal on disk and release coordinator lock ->
        // restarted host acquires lease, completes forward recovery, and Proceeds.
        write_app_transaction_journal(&e.paths, &journal).unwrap();
        drop(e.lease);
        let recovered =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, self_pid, Some(&gen_b))
                .unwrap();
        assert_eq!(recovered, HostStartRecoveryAction::Proceed);
        let final_ptr: ActiveAppTransactionPointer =
            serde_json::from_slice(&fs::read(tx_dir.join(ACTIVE_APP_TX_FILE)).unwrap()).unwrap();
        assert!(final_ptr.cutover_committed);
        assert_eq!(final_ptr.committed_owner_pid, Some(self_pid));
    }

    /// Crash a rollback whose recorded `server_was_loaded` is `false` right after the
    /// state ledger commit, so the on-disk journal is uncommitted but the DB proves the
    /// commit and forward recovery never starts a host of its own.
    fn seed_crashed_unloaded_rollback(tag: &str) -> TestEnv {
        let e = setup_active_app_env(tag);
        let updated = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        let gen_b = updated["generation"].as_str().unwrap().to_owned();
        let server_backup = backup_bytes(&e.paths, "rust-server", &e.plist_a).unwrap();
        let rollback_id = "rb-unloaded-rollback".to_owned();
        let mut store = StateStore::open_in_dir(&e.paths.config_dir, "state").unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: rollback_id.clone(),
                source_kind: "rust".to_owned(),
                activated_generation_id: gen_b,
                server_plist_backup: Some(server_backup),
                watchdog_plist_backup: None,
                previous_current_target: Some(format!("generations/{}", e.gen_a)),
                server_was_loaded: false,
                watchdog_was_loaded: false,
                created_at: now_ms_i64(),
                state: "prepared".to_owned(),
            })
            .unwrap();
        store.mark_service_rollback_ready(&rollback_id).unwrap();
        {
            let mut guard = e.ops.state.lock().unwrap();
            guard.loaded = false;
            guard.pid = None;
            guard.running_generation = None;
            guard.fail_at = Some(AppTxFailurePoint::AfterDbCommitBeforeJournal);
        }
        let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(err.contains("AfterDbCommitBeforeJournal"), "{err}");
        e.ops.state.lock().unwrap().fail_at = None;
        let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert_eq!(journal.kind, AppTransactionKind::Rollback);
        assert!(!journal.cutover_committed);
        assert_eq!(
            journal.app_bundle.rename_stage,
            AppBundleRenameStage::PlistAndCurrentUpdated
        );
        assert!(!journal.recovery.as_ref().unwrap().new_was_loaded);
        e
    }

    #[test]
    fn user_hands_off_when_launchd_label_state_is_unknown_after_forward_recovery() {
        // The recovered transaction recorded that no host was loaded, so forward
        // recovery finishes the cutover without starting one and only the launchd
        // label can prove whether an owner now serves the recovered generation.
        {
            let e = seed_crashed_unloaded_rollback("forward-unknown-label");
            e.ops.state.lock().unwrap().loaded_unknown = true;
            drop(e.lease);
            let action =
                recover_app_transaction_on_host_start_in(&e.paths, &e.ops, 999_999, Some(&e.gen_a))
                    .unwrap();
            assert_eq!(action, HostStartRecoveryAction::HandedOffToService);
            // The cutover itself did complete forward; only business serving was withheld.
            let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
            assert_eq!(journal.state, AppTransactionState::Committed);
            assert!(journal.cutover_committed);
        }

        // A confirmed absent label is the only proof that no owner took over.
        {
            let e = seed_crashed_unloaded_rollback("forward-absent-label");
            drop(e.lease);
            let action =
                recover_app_transaction_on_host_start_in(&e.paths, &e.ops, 999_999, Some(&e.gen_a))
                    .unwrap();
            assert_eq!(action, HostStartRecoveryAction::Proceed);
        }
    }

    #[test]
    fn user_fails_closed_when_app_transactions_directory_cannot_be_proven_clean() {
        let clean = isolated_root("tx-dir-clean");
        fs::create_dir_all(clean.join("runtime").join(APP_TRANSACTIONS_DIR)).unwrap();
        // A provably clean transactions directory still admits the host.
        assert!(!has_active_app_transaction_file(&clean).unwrap());
        assert_eq!(
            crate::service_manager::macos::recover_app_transaction_on_host_start_for(&clean)
                .unwrap(),
            HostStartRecoveryAction::Proceed
        );
        let _ = fs::remove_dir_all(&clean);

        // A path that is not a real directory can never be proven clean.
        let not_dir = isolated_root("tx-dir-not-dir");
        let file_tx_dir = not_dir.join("runtime").join(APP_TRANSACTIONS_DIR);
        fs::create_dir_all(file_tx_dir.parent().unwrap()).unwrap();
        fs::write(&file_tx_dir, b"not-a-directory").unwrap();
        let err = has_active_app_transaction_file(&not_dir).unwrap_err();
        assert!(err.contains("app-transactions"), "{err}");
        let host_err =
            crate::service_manager::macos::recover_app_transaction_on_host_start_for(&not_dir)
                .unwrap_err();
        assert!(host_err.contains("app-transactions"), "{host_err}");
        let _ = fs::remove_dir_all(&not_dir);

        // An unlistable directory is an error rather than "no transaction found".
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = isolated_root("tx-dir-unreadable");
            let tx_dir = unreadable.join("runtime").join(APP_TRANSACTIONS_DIR);
            fs::create_dir_all(&tx_dir).unwrap();
            fs::set_permissions(&tx_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let listing_failed = fs::read_dir(&tx_dir).is_err();
            let probed = has_active_app_transaction_file(&unreadable);
            let host = crate::service_manager::macos::recover_app_transaction_on_host_start_for(
                &unreadable,
            );
            fs::set_permissions(&tx_dir, fs::Permissions::from_mode(0o700)).unwrap();
            let _ = fs::remove_dir_all(&unreadable);
            assert!(
                listing_failed,
                "this case requires a directory whose entries cannot be listed forever"
            );
            let err = probed.unwrap_err();
            assert!(err.contains("app-transactions"), "{err}");
            assert!(
                host.is_err(),
                "host start must refuse an unreadable transactions directory: {host:?}"
            );
        }
    }

    #[test]
    fn rolled_back_admission_binds_old_generation_and_expected_pid_across_entries() {
        let e = setup_active_app_env("rolledback-binding");
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);
        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(err.contains("Commit"), "{err}");
        e.ops.state.lock().unwrap().fail_at = None;

        let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert_eq!(journal.state, AppTransactionState::RolledBack);
        assert!(!journal.cutover_committed);
        assert_eq!(
            journal.app_bundle.rename_stage,
            AppBundleRenameStage::RestoredOld
        );
        let gen_b = journal.app_bundle.new_generation_id.clone();
        let expected_pid = e.ops.service_pid(&e.paths.service_label).unwrap();

        // 1. New generation with expected PID must be refused.
        let new_gen_err =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, expected_pid, Some(&gen_b))
                .unwrap_err();
        assert!(
            new_gen_err.contains("precommit_candidate_not_admitted"),
            "{new_gen_err}"
        );

        // 2. Old generation with wrong PID must be refused.
        let wrong_pid_err = recover_app_transaction_on_host_start_in(
            &e.paths,
            &e.ops,
            expected_pid + 77,
            Some(&e.gen_a),
        )
        .unwrap_err();
        assert!(
            wrong_pid_err.contains("precommit_candidate_not_admitted"),
            "{wrong_pid_err}"
        );

        // 3. Missing generation env must be refused.
        let missing_gen_err =
            recover_app_transaction_on_host_start_in(&e.paths, &e.ops, expected_pid, None)
                .unwrap_err();
        assert!(
            missing_gen_err.contains("precommit_candidate_not_admitted"),
            "{missing_gen_err}"
        );

        // 4. Standalone candidate is never the launchd old host and must be refused while RolledBack remains active.
        let standalone_err =
            precheck_standalone_candidate(&e.paths.config_dir, &e.paths.config_dir).unwrap_err();
        assert!(
            standalone_err.contains("precommit_candidate_not_admitted"),
            "{standalone_err}"
        );

        // 5. Reap precheck refuses wrong generation/PID as well.
        let precheck_err = precheck_app_journal_before_host_reap_disposition_in(
            &e.paths.config_dir,
            expected_pid,
            Some(&gen_b),
            |_| Some(expected_pid),
        )
        .unwrap_err();
        assert!(
            precheck_err.contains("precommit_candidate_not_admitted"),
            "{precheck_err}"
        );

        // 6. Only the old generation + expected service PID is admitted.
        assert_eq!(
            recover_app_transaction_on_host_start_in(
                &e.paths,
                &e.ops,
                expected_pid,
                Some(&e.gen_a),
            )
            .unwrap(),
            HostStartRecoveryAction::Proceed
        );
        assert_eq!(
            precheck_app_journal_before_host_reap_disposition_in(
                &e.paths.config_dir,
                expected_pid,
                Some(&e.gen_a),
                |_| Some(expected_pid),
            )
            .unwrap(),
            None
        );

        // 7. RolledBack with wrong rename_stage must be refused even for old gen + PID.
        let mut bad_stage_journal = journal;
        bad_stage_journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        write_app_transaction_journal(&e.paths, &bad_stage_journal).unwrap();
        let bad_stage_err = recover_app_transaction_on_host_start_in(
            &e.paths,
            &e.ops,
            expected_pid,
            Some(&e.gen_a),
        )
        .unwrap_err();
        assert!(
            bad_stage_err.contains("precommit_candidate_not_admitted"),
            "{bad_stage_err}"
        );
    }

    #[test]
    fn host_start_re_evaluates_under_own_lease_and_refuses_vanished_record_after_lease_failure() {
        // 1. After lease acquisition succeeds, admission re-evaluates fresh snapshot under UnderOwnLease:
        //    Committed without durable pointer is NOT Proceed (it needs post-commit recovery),
        //    and RolledBack with new generation is refused.
        {
            let seed = seed_crashed_update(
                "under-own-lease-eval",
                AppBundleRenameStage::Committed,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            journal.state = AppTransactionState::Committed;
            journal.cutover_committed = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
            let tx_dir = app_transactions_dir(&seed.env.paths);
            atomic_write_fsynced(
                &tx_dir.join(app_tx_journal_filename(&journal.transaction_id)),
                &serde_json::to_vec(&journal).unwrap(),
                0o600,
            )
            .unwrap();
            let unsynced_ptr = ActiveAppTransactionPointer {
                schema_version: APP_METADATA_SCHEMA_VERSION,
                transaction_id: journal.transaction_id.clone(),
                journal_file: app_tx_journal_filename(&journal.transaction_id),
                cutover_committed: false,
                committed_owner_pid: None,
            };
            atomic_write_fsynced(
                &tx_dir.join(ACTIVE_APP_TX_FILE),
                &serde_json::to_vec(&unsynced_ptr).unwrap(),
                0o600,
            )
            .unwrap();

            let fresh_snapshot = read_active_app_transaction_snapshot(&seed.env.paths).unwrap();
            let expected_pid = seed.fresh_ops.service_pid(&seed.env.paths.service_label);
            assert_eq!(
                evaluate_host_tx_admission(
                    fresh_snapshot.as_ref(),
                    &seed.env.paths.config_dir,
                    expected_pid.unwrap(),
                    Some(&seed.gen_b),
                    expected_pid,
                    HostAdmissionContext::UnderOwnLease,
                ),
                HostTxAdmission::NeedsPostCommitRecovery
            );

            // End-to-end host start after dropping the external lease completes forward
            // recovery and writes durable cutover_committed=true in active.json.
            drop(seed.env.lease);
            assert_eq!(
                recover_app_transaction_on_host_start_in(
                    &seed.env.paths,
                    &seed.fresh_ops,
                    expected_pid.unwrap(),
                    Some(&seed.gen_b),
                )
                .unwrap(),
                HostStartRecoveryAction::Proceed
            );
            let synced_ptr: ActiveAppTransactionPointer =
                serde_json::from_slice(&fs::read(tx_dir.join(ACTIVE_APP_TX_FILE)).unwrap())
                    .unwrap();
            assert!(synced_ptr.cutover_committed);
            assert_eq!(synced_ptr.committed_owner_pid, expected_pid);
        }

        // 2. After lease acquisition fails, a vanished active pointer/record must refuse (never Proceed).
        {
            let e = setup_active_app_env("after-lease-failure-vanished");
            let err = decide_host_start_after_lease_failure(
                &e.paths,
                &e.ops,
                u64::from(std::process::id()),
                Some(&e.gen_a),
                "busy lease".to_owned(),
            )
            .unwrap_err();
            assert!(err.contains("transaction_in_progress"), "{err}");
        }
    }

    #[test]
    fn commit_ownership_proof_and_forward_recovery_fail_closed() {
        // 1. Missing rollback_id or mismatched transaction_id must NOT prove commit.
        {
            let seed = seed_crashed_update(
                "ownership-mismatch",
                AppBundleRenameStage::Bootstrapped,
                true,
            );
            let mut journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            let rb_id = journal
                .recovery
                .as_ref()
                .unwrap()
                .rollback_id
                .clone()
                .unwrap();

            // Flip DB generation under a DIFFERENT transaction id.
            let mut store = StateStore::open_in_dir(&seed.env.paths.config_dir, "state").unwrap();
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(seed.env.gen_a.clone()),
                new_generation: Some(seed.gen_b.clone()),
                previous_source_commit: None,
                new_source_commit: None,
                trigger: crate::qualification::generation_trigger("service_install"),
            };
            store
                .activate_runtime_generation_with_transition(
                    &seed.gen_b,
                    Some(&rb_id),
                    transition.timestamp_ms,
                    &transition,
                )
                .unwrap();
            store
                .record_app_tx_commit_ownership_for_test(
                    &crate::state_store::AppTxCommitOwnershipRecord {
                        transaction_id: "aptx-other-tx-999".to_owned(),
                        kind: "update".to_owned(),
                        generation_id: seed.gen_b.clone(),
                        rollback_id: Some(rb_id.clone()),
                    },
                )
                .unwrap();
            drop(store);

            assert!(!db_proves_bootstrapped_commit(&seed.env.paths.config_dir, &journal).unwrap());

            // Missing rollback_id on journal must also return false (never true).
            let mut missing_rb = journal.clone();
            missing_rb.recovery.as_mut().unwrap().rollback_id = None;
            assert!(
                !db_proves_bootstrapped_commit(&seed.env.paths.config_dir, &missing_rb).unwrap()
            );

            // Forward recovery with mismatched tx id must fail BEFORE touching plist/current/marker.
            let plist_before = fs::read(&seed.env.paths.plist).unwrap();
            let current_before = current_target(&seed.env.paths).unwrap();
            let marker_before = fs::read(app_layout_marker_path(&seed.env.paths)).unwrap();
            fs::write(&seed.env.paths.plist, b"sentinel-plist-untouched").unwrap();
            let plist_sentinel = fs::read(&seed.env.paths.plist).unwrap();
            journal.cutover_committed = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
            let err =
                recover_post_commit_forward(&seed.env.paths, &mut journal, &seed.fresh_ops, None)
                    .unwrap_err();
            assert!(err.contains("status=recovery_failed"), "{err}");
            assert_eq!(fs::read(&seed.env.paths.plist).unwrap(), plist_sentinel);
            assert_eq!(current_target(&seed.env.paths).unwrap(), current_before);
            assert_eq!(
                fs::read(app_layout_marker_path(&seed.env.paths)).unwrap(),
                marker_before
            );
            let _ = plist_before;
        }

        // 2. Corrupt DB / ownership JSON must stop recovery with an error (never ok().flatten()).
        {
            let seed = seed_crashed_update(
                "ownership-corrupt-read",
                AppBundleRenameStage::Bootstrapped,
                true,
            );
            let mut store = StateStore::open_in_dir(&seed.env.paths.config_dir, "state").unwrap();
            let rb_id = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap()
                .recovery
                .unwrap()
                .rollback_id
                .unwrap();
            let transition = GenerationTransitionRecord {
                timestamp_ms: now_ms_i64(),
                previous_generation: Some(seed.env.gen_a.clone()),
                new_generation: Some(seed.gen_b.clone()),
                previous_source_commit: None,
                new_source_commit: None,
                trigger: crate::qualification::generation_trigger("service_install"),
            };
            store
                .activate_runtime_generation_with_transition(
                    &seed.gen_b,
                    Some(&rb_id),
                    transition.timestamp_ms,
                    &transition,
                )
                .unwrap();
            drop(store);
            let conn =
                rusqlite::Connection::open(seed.env.paths.config_dir.join("state.db")).unwrap();
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('app_tx_commit_ownership', '{corrupt-json')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
            drop(conn);
            let journal = read_active_app_transaction(&seed.env.paths)
                .unwrap()
                .unwrap();
            assert!(db_proves_bootstrapped_commit(&seed.env.paths.config_dir, &journal).is_err());
            let err = recover_unfinished_app_transaction_if_needed(
                &seed.env.paths,
                &seed.env.lease,
                &seed.fresh_ops,
            )
            .unwrap_err();
            assert!(err.contains("status=recovery_failed"), "{err}");
        }
    }

    #[test]
    fn ensure_no_conflicting_app_transaction_checks_runtime_store_strictly() {
        let make_journal = |tx_id: &str,
                            state: AppTransactionState,
                            cutover_committed: bool,
                            rename_stage: AppBundleRenameStage| {
            AppTransactionJournal {
                schema_version: APP_METADATA_SCHEMA_VERSION,
                transaction_id: tx_id.to_owned(),
                kind: AppTransactionKind::Update,
                state,
                cutover_committed,
                from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
                to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
                app_bundle: AppBundleJournalState {
                    app_path: "/tmp/Herdr MCP.app".to_owned(),
                    staging_path: None,
                    backup_path: None,
                    old_bundle_sha256: None,
                    new_bundle_sha256: "a".repeat(64),
                    old_generation_id: Some("rust-bbbbbbbbbbbbbbbb".to_owned()),
                    new_generation_id: "rust-aaaaaaaaaaaaaaaa".to_owned(),
                    signing_certificate_fingerprint: "b".repeat(64),
                    signing_designated_requirement: "identifier \"dev.herdr.mcp\"".to_owned(),
                    rename_stage,
                    previous_owner_pid: None,
                    new_owner_pid: None,
                    owner_launch_id: None,
                },
                recovery: None,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
                detail: None,
                next_step: None,
            }
        };
        let write_entry =
            |tx_dir: &Path, journal: &AppTransactionJournal, pointer_cutover: Option<bool>| {
                fs::create_dir_all(tx_dir).unwrap();
                let jfile = app_tx_journal_filename(&journal.transaction_id);
                fs::write(
                    tx_dir.join(&jfile),
                    serde_json::to_vec_pretty(journal).unwrap(),
                )
                .unwrap();
                if let Some(cutover_committed) = pointer_cutover {
                    let ptr = ActiveAppTransactionPointer {
                        schema_version: APP_METADATA_SCHEMA_VERSION,
                        transaction_id: journal.transaction_id.clone(),
                        journal_file: jfile,
                        cutover_committed,
                        committed_owner_pid: None,
                    };
                    fs::write(
                        tx_dir.join(ACTIVE_APP_TX_FILE),
                        serde_json::to_vec_pretty(&ptr).unwrap(),
                    )
                    .unwrap();
                }
            };

        // Absent runtime/, absent app-transactions/, empty app-transactions/, and stray old config/app-transactions/active.json -> Ok.
        {
            let cfg = isolated_root("conflict-check-clean");
            fs::create_dir_all(&cfg).unwrap();
            ensure_no_conflicting_app_transaction(&cfg).unwrap();

            fs::create_dir_all(cfg.join("runtime")).unwrap();
            ensure_no_conflicting_app_transaction(&cfg).unwrap();

            fs::create_dir_all(cfg.join("runtime").join(APP_TRANSACTIONS_DIR)).unwrap();
            ensure_no_conflicting_app_transaction(&cfg).unwrap();

            let stray = make_journal(
                "aptx-1700000000-0001",
                AppTransactionState::InProgress,
                false,
                AppBundleRenameStage::Bootstrapped,
            );
            write_entry(&cfg.join(APP_TRANSACTIONS_DIR), &stray, Some(false));
            ensure_no_conflicting_app_transaction(&cfg).unwrap();
            let _ = fs::remove_dir_all(&cfg);
        }

        // Clean terminal Committed and RolledBack -> Ok.
        {
            let cfg = isolated_root("conflict-check-terminal");
            let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
            let committed = make_journal(
                "aptx-1700000000-0002",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::Committed,
            );
            write_entry(&tx_dir, &committed, Some(true));
            ensure_no_conflicting_app_transaction(&cfg).unwrap();

            fs::remove_dir_all(&tx_dir).unwrap();
            let rolled_back = make_journal(
                "aptx-1700000000-0003",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::RestoredOld,
            );
            write_entry(&tx_dir, &rolled_back, Some(false));
            ensure_no_conflicting_app_transaction(&cfg).unwrap();

            // Host admission cannot identify any old host without the recorded
            // old generation, so the bridge must not treat it as clean either.
            fs::remove_dir_all(&tx_dir).unwrap();
            let mut rolled_back_no_gen = rolled_back.clone();
            rolled_back_no_gen.app_bundle.old_generation_id = None;
            write_entry(&tx_dir, &rolled_back_no_gen, Some(false));
            let err = ensure_no_conflicting_app_transaction(&cfg).unwrap_err();
            assert!(err.contains("status=journal_corrupt"), "{err}");
            let _ = fs::remove_dir_all(&cfg);
        }

        // Pointered Staged, InProgress, RollingBack, RecoveryFailed, and pointer-less InProgress/RecoveryFailed -> Err.
        for (idx, (state, pointer_cutover)) in [
            (AppTransactionState::Staged, Some(false)),
            (AppTransactionState::InProgress, Some(false)),
            (AppTransactionState::RollingBack, Some(false)),
            (AppTransactionState::RecoveryFailed, Some(false)),
            (AppTransactionState::InProgress, None),
            (AppTransactionState::RecoveryFailed, None),
        ]
        .into_iter()
        .enumerate()
        {
            let cfg = isolated_root(&format!("conflict-check-nonterm-{idx}"));
            let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
            let j = make_journal(
                &format!("aptx-1700000000-100{idx}"),
                state,
                false,
                AppBundleRenameStage::Bootstrapped,
            );
            write_entry(&tx_dir, &j, pointer_cutover);
            assert!(
                ensure_no_conflicting_app_transaction(&cfg).is_err(),
                "expected refusal for {state:?} (pointer={pointer_cutover:?})"
            );
            let _ = fs::remove_dir_all(&cfg);
        }

        // Committed with unsynced pointer or wrong stage, and contradictory terminal flags -> Err.
        {
            let cfg = isolated_root("conflict-check-contradictory");
            let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
            let cases = [
                (
                    make_journal(
                        "aptx-1700000000-2001",
                        AppTransactionState::Committed,
                        true,
                        AppBundleRenameStage::Committed,
                    ),
                    Some(false),
                ),
                (
                    make_journal(
                        "aptx-1700000000-2002",
                        AppTransactionState::Committed,
                        false,
                        AppBundleRenameStage::Committed,
                    ),
                    Some(false),
                ),
                (
                    make_journal(
                        "aptx-1700000000-2003",
                        AppTransactionState::RolledBack,
                        true,
                        AppBundleRenameStage::RestoredOld,
                    ),
                    Some(true),
                ),
                (
                    make_journal(
                        "aptx-1700000000-2004",
                        AppTransactionState::RolledBack,
                        false,
                        AppBundleRenameStage::RestoredOld,
                    ),
                    Some(true),
                ),
            ];
            for (j, ptr) in cases {
                let _ = fs::remove_dir_all(&tx_dir);
                write_entry(&tx_dir, &j, ptr);
                assert!(
                    ensure_no_conflicting_app_transaction(&cfg).is_err(),
                    "expected refusal for {}",
                    j.transaction_id
                );
            }
            let _ = fs::remove_dir_all(&cfg);
        }

        // Corrupt active.json, symlinked app-transactions, and symlinked runtime -> Err.
        {
            let cfg = isolated_root("conflict-check-corrupt");
            let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
            fs::create_dir_all(&tx_dir).unwrap();
            fs::write(tx_dir.join(ACTIVE_APP_TX_FILE), b"{corrupt").unwrap();
            assert!(ensure_no_conflicting_app_transaction(&cfg).is_err());
            let _ = fs::remove_dir_all(&cfg);

            let cfg_sym_tx = isolated_root("conflict-check-sym-tx");
            let real_dir = cfg_sym_tx.join("target");
            fs::create_dir_all(&real_dir).unwrap();
            fs::create_dir_all(cfg_sym_tx.join("runtime")).unwrap();
            symlink(
                &real_dir,
                cfg_sym_tx.join("runtime").join(APP_TRANSACTIONS_DIR),
            )
            .unwrap();
            assert!(ensure_no_conflicting_app_transaction(&cfg_sym_tx).is_err());
            let _ = fs::remove_dir_all(&cfg_sym_tx);

            let cfg_sym_rt = isolated_root("conflict-check-sym-rt");
            let real_rt = cfg_sym_rt.join("target-rt");
            fs::create_dir_all(&real_rt).unwrap();
            symlink(&real_rt, cfg_sym_rt.join("runtime")).unwrap();
            assert!(ensure_no_conflicting_app_transaction(&cfg_sym_rt).is_err());
            let _ = fs::remove_dir_all(&cfg_sym_rt);
        }
    }

    #[test]
    fn rolled_back_wrong_rename_stage_refused_by_both_host_admission_and_bridge() {
        let cfg = isolated_root("rolledback-wrong-stage-drift");
        let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
        fs::create_dir_all(&tx_dir).unwrap();
        let old_gen = "rust-bbbbbbbbbbbbbbbb";
        let tx_id = "aptx-1700000000-3001";
        let journal = AppTransactionJournal {
            schema_version: APP_METADATA_SCHEMA_VERSION,
            transaction_id: tx_id.to_owned(),
            kind: AppTransactionKind::Update,
            state: AppTransactionState::RolledBack,
            cutover_committed: false,
            from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
            to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
            app_bundle: AppBundleJournalState {
                app_path: "/tmp/Herdr MCP.app".to_owned(),
                staging_path: None,
                backup_path: None,
                old_bundle_sha256: None,
                new_bundle_sha256: "a".repeat(64),
                old_generation_id: Some(old_gen.to_owned()),
                new_generation_id: "rust-aaaaaaaaaaaaaaaa".to_owned(),
                signing_certificate_fingerprint: "b".repeat(64),
                signing_designated_requirement: "identifier \"dev.herdr.mcp\"".to_owned(),
                rename_stage: AppBundleRenameStage::Bootstrapped,
                previous_owner_pid: None,
                new_owner_pid: None,
                owner_launch_id: None,
            },
            recovery: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            detail: None,
            next_step: None,
        };
        let jfile = app_tx_journal_filename(tx_id);
        fs::write(
            tx_dir.join(&jfile),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
        let ptr = ActiveAppTransactionPointer {
            schema_version: APP_METADATA_SCHEMA_VERSION,
            transaction_id: tx_id.to_owned(),
            journal_file: jfile,
            cutover_committed: false,
            committed_owner_pid: None,
        };
        fs::write(
            tx_dir.join(ACTIVE_APP_TX_FILE),
            serde_json::to_vec_pretty(&ptr).unwrap(),
        )
        .unwrap();

        let snapshot = read_active_app_transaction_snapshot_in(&tx_dir)
            .unwrap()
            .unwrap();
        let admission = evaluate_host_tx_admission(
            Some(&snapshot),
            &cfg,
            42,
            Some(old_gen),
            Some(42),
            HostAdmissionContext::UnderOwnLease,
        );
        assert!(
            matches!(admission, HostTxAdmission::Refuse(_)),
            "expected host admission refusal, got {admission:?}"
        );

        let err = ensure_no_conflicting_app_transaction(&cfg).unwrap_err();
        assert!(
            err.contains("status=journal_corrupt"),
            "expected status=journal_corrupt, got: {err}"
        );
        let _ = fs::remove_dir_all(&cfg);
    }

    #[test]
    fn bridge_terminal_check_never_looser_than_host_admission() {
        struct Case(
            &'static str,
            AppTransactionState,
            bool,
            AppBundleRenameStage,
            Option<bool>,
            bool,
        );
        let old_gen = "rust-bbbbbbbbbbbbbbbb";
        let new_gen = "rust-aaaaaaaaaaaaaaaa";
        let cases = [
            // Clean terminals
            Case(
                "clean_committed",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::Committed,
                Some(true),
                true,
            ),
            Case(
                "clean_rolled_back",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::RestoredOld,
                Some(false),
                true,
            ),
            // Committed non-clean
            Case(
                "committed_unsynced_pointer",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::Committed,
                Some(false),
                false,
            ),
            Case(
                "committed_contradictory_flag",
                AppTransactionState::Committed,
                false,
                AppBundleRenameStage::Committed,
                Some(false),
                false,
            ),
            Case(
                "committed_contradictory_flag_and_stage",
                AppTransactionState::Committed,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            Case(
                "committed_contradictory_stage_bootstrapped",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::Bootstrapped,
                Some(true),
                false,
            ),
            Case(
                "committed_contradictory_stage_restored_old",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::RestoredOld,
                Some(true),
                false,
            ),
            Case(
                "committed_contradictory_stage_unsynced_pointer",
                AppTransactionState::Committed,
                true,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            // RolledBack non-clean
            Case(
                "rolled_back_bootstrapped_drift",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            Case(
                "rolled_back_committed_stage",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::Committed,
                Some(false),
                false,
            ),
            Case(
                "rolled_back_staged_stage",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::Staged,
                Some(false),
                false,
            ),
            Case(
                "rolled_back_contradictory_flag_ptr_true",
                AppTransactionState::RolledBack,
                true,
                AppBundleRenameStage::RestoredOld,
                Some(true),
                false,
            ),
            Case(
                "rolled_back_contradictory_flag_ptr_false",
                AppTransactionState::RolledBack,
                true,
                AppBundleRenameStage::RestoredOld,
                Some(false),
                false,
            ),
            Case(
                "rolled_back_contradictory_flag_and_stage",
                AppTransactionState::RolledBack,
                true,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            Case(
                "rolled_back_contradictory_pointer",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::RestoredOld,
                Some(true),
                false,
            ),
            Case(
                "rolled_back_contradictory_pointer_and_stage",
                AppTransactionState::RolledBack,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(true),
                false,
            ),
            // Non-terminal pointered & pointer-less
            Case(
                "staged_pointered",
                AppTransactionState::Staged,
                false,
                AppBundleRenameStage::Staged,
                Some(false),
                false,
            ),
            Case(
                "in_progress_precommit_pointered",
                AppTransactionState::InProgress,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            Case(
                "in_progress_postcommit_pointered",
                AppTransactionState::InProgress,
                true,
                AppBundleRenameStage::Committed,
                Some(true),
                false,
            ),
            Case(
                "rolling_back_pointered",
                AppTransactionState::RollingBack,
                false,
                AppBundleRenameStage::OldMovedToBackup,
                Some(false),
                false,
            ),
            Case(
                "recovery_failed_ptr_false",
                AppTransactionState::RecoveryFailed,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(false),
                false,
            ),
            Case(
                "recovery_failed_ptr_true",
                AppTransactionState::RecoveryFailed,
                false,
                AppBundleRenameStage::Bootstrapped,
                Some(true),
                false,
            ),
            Case(
                "in_progress_pointerless",
                AppTransactionState::InProgress,
                false,
                AppBundleRenameStage::Bootstrapped,
                None,
                false,
            ),
            Case(
                "recovery_failed_pointerless",
                AppTransactionState::RecoveryFailed,
                false,
                AppBundleRenameStage::Bootstrapped,
                None,
                false,
            ),
            Case(
                "committed_contradictory_pointerless",
                AppTransactionState::Committed,
                false,
                AppBundleRenameStage::Committed,
                None,
                false,
            ),
            Case(
                "rolled_back_contradictory_pointerless",
                AppTransactionState::RolledBack,
                true,
                AppBundleRenameStage::RestoredOld,
                None,
                false,
            ),
        ];

        for (
            idx,
            Case(label, state, cutover_committed, rename_stage, pointer_cutover, expected_clean),
        ) in cases.into_iter().enumerate()
        {
            let cfg = isolated_root(&format!("terminal-table-{idx}"));
            let tx_dir = cfg.join("runtime").join(APP_TRANSACTIONS_DIR);
            fs::create_dir_all(&tx_dir).unwrap();
            let tx_id = format!("aptx-1700000000-4{idx:03}");
            let jfile = app_tx_journal_filename(&tx_id);
            let journal = AppTransactionJournal {
                schema_version: APP_METADATA_SCHEMA_VERSION,
                transaction_id: tx_id.clone(),
                kind: AppTransactionKind::Update,
                state,
                cutover_committed,
                from_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
                to_layout: ServiceLayout::SingleHostAppV1.as_str().to_owned(),
                app_bundle: AppBundleJournalState {
                    app_path: "/tmp/Herdr MCP.app".to_owned(),
                    staging_path: None,
                    backup_path: None,
                    old_bundle_sha256: None,
                    new_bundle_sha256: "a".repeat(64),
                    old_generation_id: Some(old_gen.to_owned()),
                    new_generation_id: new_gen.to_owned(),
                    signing_certificate_fingerprint: "b".repeat(64),
                    signing_designated_requirement: "identifier \"dev.herdr.mcp\"".to_owned(),
                    rename_stage,
                    previous_owner_pid: None,
                    new_owner_pid: None,
                    owner_launch_id: None,
                },
                recovery: None,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_001_000,
                detail: None,
                next_step: None,
            };
            fs::write(
                tx_dir.join(&jfile),
                serde_json::to_vec_pretty(&journal).unwrap(),
            )
            .unwrap();
            if let Some(ptr_committed) = pointer_cutover {
                let ptr = ActiveAppTransactionPointer {
                    schema_version: APP_METADATA_SCHEMA_VERSION,
                    transaction_id: tx_id,
                    journal_file: jfile,
                    cutover_committed: ptr_committed,
                    committed_owner_pid: None,
                };
                fs::write(
                    tx_dir.join(ACTIVE_APP_TX_FILE),
                    serde_json::to_vec_pretty(&ptr).unwrap(),
                )
                .unwrap();
            }

            let snapshot = read_active_app_transaction_snapshot_in(&tx_dir).unwrap();
            let host_gen = if state == AppTransactionState::RolledBack {
                old_gen
            } else {
                new_gen
            };
            let bridge_clean = ensure_no_conflicting_app_transaction(&cfg).is_ok();
            assert_eq!(
                bridge_clean, expected_clean,
                "bridge cleanliness mismatch for row {label}"
            );

            for context in [
                HostAdmissionContext::Preflight,
                HostAdmissionContext::UnderOwnLease,
            ] {
                let admission = evaluate_host_tx_admission(
                    snapshot.as_ref(),
                    &cfg,
                    42,
                    Some(host_gen),
                    Some(42),
                    context,
                );
                let host_clean = matches!(
                    admission,
                    HostTxAdmission::NoActiveTransaction
                        | HostTxAdmission::AdmitTerminalCommitted
                        | HostTxAdmission::AdmitOldHost
                );
                // Host admission is intentionally unchanged; the bridge may be
                // stricter (refuse contradictory journals the host tolerates)
                // but must never admit a store the host refuses.
                assert!(
                    !bridge_clean || host_clean,
                    "bridge looser than host admission for row {label} ({context:?}): admission={admission:?}"
                );
            }

            let _ = fs::remove_dir_all(&cfg);
        }
    }

    #[test]
    fn rolling_back_host_precheck_still_runs_bridge_precheck_before_reaper() {
        let e = setup_active_app_env("rolling-back-bridge-precheck");
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);
        let _ = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        e.ops.state.lock().unwrap().fail_at = None;

        let mut journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        journal.state = AppTransactionState::RollingBack;
        journal.cutover_committed = false;
        let tx_dir = app_transactions_dir(&e.paths);
        atomic_write_fsynced(
            &tx_dir.join(app_tx_journal_filename(&journal.transaction_id)),
            &serde_json::to_vec(&journal).unwrap(),
            0o600,
        )
        .unwrap();

        let state_dir = e.root.join("separate-state");
        fs::create_dir_all(state_dir.join("update/bridge-tx")).unwrap();
        fs::write(state_dir.join("update/bridge-tx/active.json"), b"{bad-json").unwrap();

        let self_pid = e.ops.service_pid(&e.paths.service_label).unwrap();
        let err = precheck_app_journal_before_host_reap_disposition_with(
            &e.paths.config_dir,
            &state_dir,
            self_pid,
            Some(&e.gen_a),
            |_| Some(self_pid),
        )
        .unwrap_err();
        assert!(
            err.contains("bridge_owner_takeover_refused:corrupt_journal"),
            "{err}"
        );
    }

    #[test]
    fn user_converges_single_host_app_update_with_loaded_health_watchdog_and_restores_on_rollback()
    {
        let e = setup_active_app_env("health-watchdog-converge");
        let hw_bytes = super::super::tests::watchdog_plist_bytes(
            &e.paths.health_watchdog_label,
            &e.paths
                .config_dir
                .join("health-watchdog.sh")
                .to_string_lossy(),
        );
        fs::create_dir_all(e.paths.health_watchdog_plist.parent().unwrap()).unwrap();
        atomic_write_fsynced(&e.paths.health_watchdog_plist, &hw_bytes, 0o600).unwrap();
        e.ops.state.lock().unwrap().health_watchdog_loaded = true;

        // 1. Pre-commit failure during update restores old host AND health-watchdog byte-for-byte.
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Start);
        let pre_err =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(pre_err.contains("injected failure at Start"), "{pre_err}");
        e.ops.state.lock().unwrap().fail_at = None;
        assert_eq!(
            fs::read(&e.paths.health_watchdog_plist).unwrap(),
            hw_bytes,
            "health-watchdog plist must be restored after pre-commit abort"
        );
        assert!(e.ops.state.lock().unwrap().health_watchdog_loaded);
        assert_eq!(
            bundle_manifest_sha256(&e.paths.stable_app_bundle).unwrap(),
            e.manifest_a
        );
        let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert_eq!(journal.state, AppTransactionState::RolledBack);
        assert!(!journal.cutover_committed);
        assert_eq!(
            journal.app_bundle.rename_stage,
            AppBundleRenameStage::RestoredOld
        );
        assert!(inspect_app_transaction_status(&e.paths).is_none());
        let leftover_hw_backups = fs::read_dir(&e.paths.backups_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".health-watchdog.")
            })
            .count();
        assert_eq!(
            leftover_hw_backups, 0,
            "unused health-watchdog backup must be reaped after pre-commit rollback"
        );

        // 2. Unattended App update converges by retiring health-watchdog before stopping host.
        e.ops.state.lock().unwrap().stop_calls.clear();
        e.ops.state.lock().unwrap().bootstrap_calls.clear();
        let updated = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        assert_eq!(updated["ok"], true);
        assert_eq!(updated["retired_health_watchdog"], true);
        assert!(!e.paths.health_watchdog_plist.exists());
        assert!(!e.ops.state.lock().unwrap().health_watchdog_loaded);
        let new_gen = updated["generation"].as_str().unwrap().to_owned();
        assert_ne!(new_gen, e.gen_a);

        let stop_calls = e.ops.state.lock().unwrap().stop_calls.clone();
        let hw_stop_idx = stop_calls
            .iter()
            .position(|(label, _)| label == &e.paths.health_watchdog_label)
            .expect("health-watchdog must be stopped during update");
        let host_stop_idx = stop_calls
            .iter()
            .position(|(label, _)| label == &e.paths.service_label)
            .expect("host must be stopped during update");
        assert!(
            hw_stop_idx < host_stop_idx,
            "health-watchdog must stop before host service"
        );

        let store = StateStore::open_in_dir(&e.paths.config_dir, "state").unwrap();
        let rb = store.latest_ready_service_rollback().unwrap().unwrap();
        assert!(rb.watchdog_plist_backup.is_some());
        assert!(rb.watchdog_was_loaded);

        // 3. Rollback restores previous generation AND health-watchdog plist + loaded state.
        e.ops.state.lock().unwrap().bootstrap_calls.clear();
        let rolled = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap();
        assert_eq!(rolled["ok"], true);
        assert_eq!(rolled["restored_health_watchdog"], true);
        assert_eq!(rolled["to_generation"], e.gen_a);
        assert_eq!(fs::read(&e.paths.health_watchdog_plist).unwrap(), hw_bytes);
        assert!(e.ops.state.lock().unwrap().health_watchdog_loaded);
        assert!(
            e.ops
                .state
                .lock()
                .unwrap()
                .bootstrap_calls
                .contains(&e.paths.health_watchdog_label)
        );
        assert_eq!(
            bundle_manifest_sha256(&e.paths.stable_app_bundle).unwrap(),
            e.manifest_a
        );

        // 4. Pre-commit failure of rollback cleans up health-watchdog and keeps post-update state intact.
        let _ = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
        assert!(!e.paths.health_watchdog_plist.exists());
        assert!(!e.ops.state.lock().unwrap().health_watchdog_loaded);
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);
        let rb_err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(rb_err.contains("injected failure at Commit"), "{rb_err}");
        e.ops.state.lock().unwrap().fail_at = None;
        assert!(!e.paths.health_watchdog_plist.exists());
        assert!(!e.ops.state.lock().unwrap().health_watchdog_loaded);
        assert_eq!(
            e.ops.state.lock().unwrap().running_generation.as_deref(),
            Some(new_gen.as_str())
        );
    }

    #[test]
    fn user_aborts_single_host_app_update_without_changes_when_health_watchdog_stop_fails() {
        let e = setup_active_app_env("health-watchdog-stop-fail");
        let hw_bytes = super::super::tests::watchdog_plist_bytes(
            &e.paths.health_watchdog_label,
            &e.paths
                .config_dir
                .join("health-watchdog.sh")
                .to_string_lossy(),
        );
        fs::create_dir_all(e.paths.health_watchdog_plist.parent().unwrap()).unwrap();
        atomic_write_fsynced(&e.paths.health_watchdog_plist, &hw_bytes, 0o600).unwrap();

        {
            let mut guard = e.ops.state.lock().unwrap();
            guard.stop_calls.clear();
            guard.bootstrap_calls.clear();
            guard.health_watchdog_loaded = true;
            guard.health_watchdog_stop_error =
                Some("injected health watchdog bootout failure".to_owned());
        }

        let pid_before = e.ops.service_pid(&e.paths.service_label).unwrap();
        let bundle_before = snapshot_dir_bytes(&e.paths.stable_app_bundle);
        let plist_before = fs::read(&e.paths.plist).unwrap();
        let current_before = current_target(&e.paths).unwrap();
        let marker_before = fs::read(app_layout_marker_path(&e.paths)).unwrap();
        let ledger_before = snapshot_ledger_bytes(&e.paths.config_dir);

        let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(err.contains("aborted before host cutover"), "{err}");
        assert!(
            err.contains("injected health watchdog bootout failure"),
            "{err}"
        );

        assert_eq!(e.ops.service_pid(&e.paths.service_label), Some(pid_before));
        assert_eq!(
            snapshot_dir_bytes(&e.paths.stable_app_bundle),
            bundle_before
        );
        assert_eq!(fs::read(&e.paths.plist).unwrap(), plist_before);
        assert_eq!(current_target(&e.paths).unwrap(), current_before);
        assert_eq!(
            fs::read(app_layout_marker_path(&e.paths)).unwrap(),
            marker_before
        );
        assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);
        assert_eq!(fs::read(&e.paths.health_watchdog_plist).unwrap(), hw_bytes);
        let aborted_journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
        assert_eq!(aborted_journal.state, AppTransactionState::RolledBack);
        assert!(!aborted_journal.cutover_committed);
        assert_eq!(
            aborted_journal.app_bundle.rename_stage,
            AppBundleRenameStage::RestoredOld
        );
        assert!(inspect_app_transaction_status(&e.paths).is_none());
        assert!(sibling_temp_entries(&e.paths.applications_dir).is_empty());

        let guard = e.ops.state.lock().unwrap();
        assert!(guard.health_watchdog_loaded);
        assert!(guard.bootstrap_calls.is_empty());
        assert_eq!(
            guard.stop_calls,
            vec![(e.paths.health_watchdog_label.clone(), Some(9001))]
        );
        drop(guard);

        // Non-health-watchdog sidecars, loaded-without-plist, and unowned plists fail closed with zero mutations.
        {
            let mut guard = e.ops.state.lock().unwrap();
            guard.health_watchdog_stop_error = None;
            guard.sidecars_present = true;
            guard.stop_calls.clear();
        }
        let sidecar_err =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(
            sidecar_err.contains("sidecar still loaded"),
            "{sidecar_err}"
        );
        assert!(e.ops.state.lock().unwrap().stop_calls.is_empty());
        assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);

        e.ops.state.lock().unwrap().sidecars_present = false;
        let foreign_hw = super::super::tests::watchdog_plist_bytes(
            &e.paths.health_watchdog_label,
            "/tmp/foreign-health-watchdog.sh",
        );
        atomic_write_fsynced(&e.paths.health_watchdog_plist, &foreign_hw, 0o600).unwrap();
        let foreign_err =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(
            foreign_err.contains("not owned by herdr-mcp"),
            "{foreign_err}"
        );
        assert!(e.ops.state.lock().unwrap().stop_calls.is_empty());
        assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);

        fs::remove_file(&e.paths.health_watchdog_plist).unwrap();
        let missing_plist_err =
            run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
        assert!(
            missing_plist_err.contains("without an inspectable plist"),
            "{missing_plist_err}"
        );
        assert!(e.ops.state.lock().unwrap().stop_calls.is_empty());
        assert_eq!(snapshot_ledger_bytes(&e.paths.config_dir), ledger_before);
    }

    fn setup_real_bare_env(tag: &str) -> TestEnv {
        let root = isolated_root(tag);
        let home = root.join("home");
        let config_dir = root.join("config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
        let bin_a = root.join("source-a");
        let bin_b = root.join("source-b");
        fs::copy("/usr/bin/true", &bin_a).unwrap();
        fs::copy("/usr/bin/false", &bin_b).unwrap();
        fs::set_permissions(&bin_a, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bin_b, fs::Permissions::from_mode(0o755)).unwrap();

        let seq = NEXT_TX_TEST.fetch_add(1, Ordering::Relaxed);
        let instance = InstanceId::parse(&format!("tcc3bare-{seq}")).unwrap();
        let paths = ServicePaths::for_values(
            instance,
            home,
            config_dir.clone(),
            bin_a.clone(),
            bin_a.clone(),
            root.join("herdr.sock"),
        );
        let bare_sha = file_sha256(&bin_a).unwrap();
        let bare_gen = format!("rust-{}", &bare_sha[..16]);
        let gen_dir = paths.generation_dir(&bare_gen);
        fs::create_dir_all(&gen_dir).unwrap();
        let installed_bare = gen_dir.join("herdr-mcp");
        fs::copy(&bin_a, &installed_bare).unwrap();
        fs::set_permissions(&installed_bare, fs::Permissions::from_mode(0o755)).unwrap();
        switch_current_generation_id(&paths, &bare_gen).unwrap();

        let mut env_map = BTreeMap::new();
        env_map.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
        env_map.insert("HERDR_MCP_TCC_BROKER".to_owned(), "1".to_owned());
        env_map.insert("HERDR_MCP_RUNTIME_GENERATION".to_owned(), bare_gen.clone());
        env_map.insert("HERDR_MCP_TOKEN".to_owned(), "tok".to_owned());
        let bare_plist =
            encode_service_plist_for_layout(&paths, &env_map, ServiceLayout::SingleHostV1).unwrap();
        atomic_write_fsynced(&paths.plist, &bare_plist, 0o600).unwrap();

        let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &bare_gen,
                &installed_bare.to_string_lossy(),
                &bare_sha,
                "prod",
                1,
            )
            .unwrap();
        store.activate_runtime_generation(&bare_gen, 2).unwrap();
        drop(store);

        let identity = fake_identity("AA");
        let signer_cfg = json!({
            "schema_version": 1,
            "certificate_fingerprint": identity.certificate_fingerprint,
            "designated_requirement": identity.designated_requirement,
        });
        atomic_write_fsynced(
            &config_dir.join("local-signing-identity.json"),
            &serde_json::to_vec(&signer_cfg).unwrap(),
            0o600,
        )
        .unwrap();

        let ops = FakeAppTransactionOps::new(identity);
        {
            let mut guard = ops.state.lock().unwrap();
            guard.loaded = true;
            guard.pid = Some(900);
            guard.running_generation = Some(bare_gen.clone());
        }
        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();
        TestEnv {
            root: root.clone(),
            paths,
            lease,
            _cleanup: RootCleanup(root),
            ops,
            bin_b,
            gen_a: bare_gen,
            manifest_a: bare_sha,
            plist_a: bare_plist,
            marker_a: Vec::new(),
        }
    }

    #[test]
    fn single_host_app_dev_activation_passes_payload_version_and_records_source_commit() {
        let env = setup_active_app_env("app-dev-meta");
        env.ops.state.lock().unwrap().fda = true;
        let updated = crate::service_manager::macos::activate_single_host_dev_payload_with_ops(
            &env.paths,
            &env.bin_b,
            "1.5.1-dev",
            Some("0123456789abcdef0123456789abcdef01234567"),
            "dev_sync",
            &env.lease,
            &env.ops,
        )
        .unwrap();
        assert_eq!(updated["ok"], json!(true));
        let info_plist = fs::read_to_string(
            env.paths
                .stable_app_bundle
                .join("Contents")
                .join("Info.plist"),
        )
        .unwrap();
        assert!(info_plist.contains("1.5.1-dev"), "{info_plist}");
        let detail: String = crate::state_store::read_existing_service_preflight(
            &env.paths.config_dir,
            |tx| {
                tx.query_row(
                    "SELECT detail FROM service_events WHERE action = 'generation_transition' ORDER BY event_id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["trigger"], json!("dev_sync"));
        assert_eq!(
            parsed["new_source_commit"],
            json!("0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn first_bare_to_app_commit_writes_pre_app_bare_anchor_and_survives_subsequent_app_update() {
        let env = setup_real_bare_env("bare-anchor");
        env.ops.state.lock().unwrap().fda = true;
        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        assert_eq!(first["rollback_ready"], json!(false));
        assert_eq!(first["bare_restore_ready"], json!(true));
        let anchor_path = env.paths.runtime_root.join("pre-app-bare-restore.json");
        assert!(anchor_path.is_file());
        let anchor_before = fs::read(&anchor_path).unwrap();

        let second =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.2", &env.ops).unwrap();
        assert_eq!(second["rollback_ready"], json!(true));
        assert_eq!(fs::read(&anchor_path).unwrap(), anchor_before);
    }

    #[test]
    fn restore_pre_app_bare_host_succeeds_zero_rebuild_writes_terminal_directly_and_admits_v151_poll()
     {
        let env = setup_real_bare_env("restore-bare-ok");
        env.ops.state.lock().unwrap().fda = true;
        // Seed a valid prior SingleHostV1 bare->bare superseded rollback to verify reactivation.
        let bare_gen = env.gen_a.clone();
        let prev_bare_gen = "rust-prevbare0000001";
        let prev_dir = env.paths.generation_dir(prev_bare_gen);
        fs::create_dir_all(&prev_dir).unwrap();
        let prev_bin = prev_dir.join("herdr-mcp");
        fs::copy("/usr/bin/true", &prev_bin).unwrap();
        fs::set_permissions(&prev_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let prev_sha = file_sha256(&prev_bin).unwrap();
        let mut prev_env = BTreeMap::new();
        prev_env.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
        prev_env.insert("HERDR_MCP_TCC_BROKER".to_owned(), "1".to_owned());
        prev_env.insert(
            "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
            prev_bare_gen.to_owned(),
        );
        prev_env.insert("HERDR_MCP_TOKEN".to_owned(), "tok".to_owned());
        let prev_plist =
            encode_service_plist_for_layout(&env.paths, &prev_env, ServiceLayout::SingleHostV1)
                .unwrap();
        let prev_backup = backup_bytes(&env.paths, "rust-server", &prev_plist).unwrap();
        {
            let mut store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
            store
                .stage_runtime_generation(
                    prev_bare_gen,
                    &prev_bin.to_string_lossy(),
                    &prev_sha,
                    "prod",
                    0,
                )
                .unwrap();
            store
                .prepare_service_rollback(&ServiceRollbackRecord {
                    rollback_id: "rb-bare-0".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: bare_gen.clone(),
                    server_plist_backup: Some(prev_backup),
                    watchdog_plist_backup: None,
                    previous_current_target: Some(format!("generations/{prev_bare_gen}")),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 1,
                    state: "prepared".to_owned(),
                })
                .unwrap();
            store.mark_service_rollback_ready("rb-bare-0").unwrap();
        }

        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let _second =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.2", &env.ops).unwrap();

        assert_eq!(
            inspect_pre_app_bare_restore_status(&env.paths),
            (true, Some(bare_gen.clone()))
        );

        let restored = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap();
        assert_eq!(restored["ok"], json!(true));
        assert_eq!(restored["action"], json!("restore_bare"));
        assert_eq!(restored["layout"], json!("single_host_v1"));
        assert_eq!(restored["to_generation"], json!(bare_gen));
        assert_eq!(restored["rollback_ready"], json!(true));
        assert!(!env.paths.stable_app_bundle.exists());
        assert!(!app_layout_marker_path(&env.paths).exists());
        assert!(
            !env.paths
                .runtime_root
                .join("pre-app-bare-restore.json")
                .exists()
        );
        assert!(
            env.paths
                .config_dir
                .join("local-signing-identity.json")
                .is_file()
        );

        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-bare-0"
        );

        let journal = read_active_app_transaction(&env.paths).unwrap().unwrap();
        assert_eq!(journal.kind, AppTransactionKind::Rollback);
        assert_eq!(journal.state, AppTransactionState::Committed);
        assert!(journal.cutover_committed);
        let pid = restored["host_pid"].as_u64().unwrap();
        let gen_id = restored["to_generation"].as_str().unwrap();
        assert_eq!(
            poll_precommit_candidate_status(
                &env.paths.config_dir,
                &journal.transaction_id,
                gen_id,
                pid,
            ),
            PrecommitPollOutcome::Committed
        );
    }

    #[test]
    fn restore_pre_app_bare_host_does_not_reactivate_split_era_superseded_rollback() {
        let env = setup_real_bare_env("restore-bare-no-split");
        env.ops.state.lock().unwrap().fda = true;
        let bare_gen = env.gen_a.clone();
        let split_plist = encode_service_plist_for_layout(
            &env.paths,
            &BTreeMap::new(),
            ServiceLayout::SplitCandidateV1,
        )
        .unwrap();
        let split_backup = backup_bytes(&env.paths, "rust-server", &split_plist).unwrap();
        {
            let mut store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
            store
                .stage_runtime_generation(
                    "rust-split0000000001",
                    "/p/split",
                    "sha-split",
                    "prod",
                    1,
                )
                .unwrap();
            store
                .prepare_service_rollback(&ServiceRollbackRecord {
                    rollback_id: "rb-split-era".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: bare_gen,
                    server_plist_backup: Some(split_backup),
                    watchdog_plist_backup: None,
                    previous_current_target: Some("generations/rust-split0000000001".to_owned()),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 2,
                    state: "prepared".to_owned(),
                })
                .unwrap();
            store.mark_service_rollback_ready("rb-split-era").unwrap();
        }

        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let restored = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap();
        assert_eq!(restored["ok"], json!(true));
        assert_eq!(restored["rollback_ready"], json!(false));
        let store = StateStore::open_in_dir(&env.paths.config_dir, "state").unwrap();
        assert!(store.latest_ready_service_rollback().unwrap().is_none());
    }

    #[test]
    fn restore_pre_app_bare_host_legacy_fallback_without_anchor_file() {
        let env = setup_real_bare_env("restore-bare-legacy");
        env.ops.state.lock().unwrap().fda = true;
        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let anchor = env.paths.runtime_root.join("pre-app-bare-restore.json");
        if anchor.exists() {
            fs::remove_file(&anchor).unwrap();
        }
        let restored = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap();
        assert_eq!(restored["ok"], json!(true));
        assert_eq!(restored["layout"], json!("single_host_v1"));
    }

    #[test]
    fn restore_pre_app_bare_host_fails_closed_on_guards() {
        let env = setup_real_bare_env("restore-bare-guards");
        let err_bare = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(err_bare.contains("single_host_app_v1"), "{err_bare}");

        env.ops.state.lock().unwrap().fda = true;
        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();

        let qual_dir = env.paths.config_dir.join("qualification");
        fs::create_dir_all(&qual_dir).unwrap();
        fs::write(
            qual_dir.join("lock.json"),
            r#"{"schema_version":1,"locked":true,"reason":"freeze","locked_at_ms":1}"#,
        )
        .unwrap();
        let err_qual = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(
            err_qual.contains("qualification") || err_qual.contains("locked"),
            "{err_qual}"
        );
    }

    #[test]
    fn restore_pre_app_bare_host_pre_commit_failure_restores_exact_app_state() {
        let env = setup_real_bare_env("restore-bare-precommit");
        env.ops.state.lock().unwrap().fda = true;
        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        let plist_before = fs::read(&env.paths.plist).unwrap();
        let current_before = current_target(&env.paths).unwrap();
        let bundle_before = snapshot_dir_bytes(&env.paths.stable_app_bundle);
        let marker_before = fs::read(app_layout_marker_path(&env.paths)).unwrap();
        let anchor_before =
            fs::read(env.paths.runtime_root.join("pre-app-bare-restore.json")).unwrap();

        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Start);
        let err = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(err.contains("restored") || err.contains("failed"), "{err}");
        assert_eq!(fs::read(&env.paths.plist).unwrap(), plist_before);
        assert_eq!(current_target(&env.paths).unwrap(), current_before);
        assert_eq!(
            snapshot_dir_bytes(&env.paths.stable_app_bundle),
            bundle_before
        );
        assert_eq!(
            fs::read(app_layout_marker_path(&env.paths)).unwrap(),
            marker_before
        );
        assert_eq!(
            fs::read(env.paths.runtime_root.join("pre-app-bare-restore.json")).unwrap(),
            anchor_before
        );
    }

    #[test]
    fn restore_pre_app_bare_host_post_db_commit_crash_v151_sees_orphan_blocked_and_v17_completes_forward()
     {
        let env = setup_real_bare_env("restore-bare-postdb");
        env.ops.state.lock().unwrap().fda = true;
        let _ = run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops);
        first_grant::confirm(&env.paths, &env.ops).unwrap();
        let _first =
            run_app_bundle_update(&env.paths, &env.lease, &env.bin_b, "1.5.1", &env.ops).unwrap();
        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::AfterDbCommitBeforeJournal);
        let err = restore_pre_app_bare_host(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(err.contains("journal") || err.contains("injected"), "{err}");

        let ownership = crate::state_store::read_existing_service_preflight(
            &env.paths.config_dir,
            crate::state_store::read_app_tx_commit_ownership_in,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ownership.kind, "restore_bare");
        let journal = read_active_app_transaction(&env.paths).unwrap().unwrap();
        assert!(db_proves_bootstrapped_commit(&env.paths.config_dir, &journal).unwrap());

        env.ops.state.lock().unwrap().fail_at = None;
        let recovered =
            recover_unfinished_app_transaction_if_needed(&env.paths, &env.lease, &env.ops).unwrap();
        assert!(matches!(
            recovered,
            AppTxRecoveryOutcome::CompletedForward { .. }
        ));
        assert!(!env.paths.stable_app_bundle.exists());
        assert!(
            !env.paths
                .runtime_root
                .join("pre-app-bare-restore.json")
                .exists()
        );
    }
}
