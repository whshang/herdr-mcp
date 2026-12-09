//! Transactional update, cutover, and rollback for the stable macOS
//! `~/Applications/Herdr MCP.app` host bundle (`single_host_app_v1`).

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
const APP_TRANSACTIONS_DIR: &str = "app-transactions";
const ACTIVE_APP_TX_FILE: &str = "active.json";
const APP_METADATA_SCHEMA_VERSION: u32 = 1;
const MAX_APP_JSON_BYTES: usize = 64 * 1024;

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
pub(super) struct AppTransactionJournal {
    pub schema_version: u32,
    pub transaction_id: String,
    pub kind: AppTransactionKind,
    pub state: AppTransactionState,
    pub cutover_committed: bool,
    pub from_layout: String,
    pub to_layout: String,
    pub app_bundle: AppBundleJournalState,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveAppTransactionPointer {
    schema_version: u32,
    transaction_id: String,
    journal_file: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppTxFailurePoint {
    Staging,
    Sign,
    RenameOldToBackup,
    RenameNewToStable,
    Plist,
    Start,
    Health,
    Commit,
}

/// Verified `.app` bundle staged at `~/Applications/.Herdr MCP.app.<tx>.new`,
/// ready for transactional cutover.
#[derive(Debug, Clone)]
pub(crate) struct StagedHostAppUpdate {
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
    fn verify_single_owner_sidecars_absent(&self, paths: &ServicePaths) -> Result<(), String>;
    fn rename_path(&self, from: &Path, to: &Path) -> Result<(), String> {
        fs::rename(from, to).map_err(|error| {
            format!(
                "cannot rename {} to {}: {error}",
                from.display(),
                to.display()
            )
        })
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

    fn verify_single_owner_sidecars_absent(&self, paths: &ServicePaths) -> Result<(), String> {
        verify_single_owner_sidecars_absent_in(paths)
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

fn read_app_bundle_metadata(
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

fn read_active_app_transaction(
    paths: &ServicePaths,
) -> Result<Option<AppTransactionJournal>, String> {
    let tx_dir = app_transactions_dir(paths);
    match fs::symlink_metadata(&tx_dir) {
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
    let Some(ptr_bytes) =
        read_optional_bounded(&tx_dir.join(ACTIVE_APP_TX_FILE), MAX_APP_JSON_BYTES)?
    else {
        return Ok(None);
    };
    let ptr: ActiveAppTransactionPointer = serde_json::from_slice(&ptr_bytes)
        .map_err(|error| format!("invalid app transaction pointer: {error}"))?;
    if ptr.schema_version != APP_METADATA_SCHEMA_VERSION
        || !valid_app_tx_id(&ptr.transaction_id)
        || ptr.journal_file != app_tx_journal_filename(&ptr.transaction_id)
    {
        return Err("app transaction active pointer failed schema or filename check".to_owned());
    }
    let journal_bytes = read_optional_bounded(&tx_dir.join(&ptr.journal_file), MAX_APP_JSON_BYTES)?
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
    Ok(Some(journal))
}

fn write_app_transaction_journal(
    paths: &ServicePaths,
    journal: &AppTransactionJournal,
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
    let pointer = ActiveAppTransactionPointer {
        schema_version: APP_METADATA_SCHEMA_VERSION,
        transaction_id: journal.transaction_id.clone(),
        journal_file: file_name,
    };
    let mut ptr_bytes = serde_json::to_vec_pretty(&pointer)
        .map_err(|error| format!("cannot encode active app transaction pointer: {error}"))?;
    ptr_bytes.push(b'\n');
    atomic_write_fsynced(&tx_dir.join(ACTIVE_APP_TX_FILE), &ptr_bytes, 0o600)
}

fn ensure_no_blocked_app_transaction(paths: &ServicePaths) -> Result<(), String> {
    if let Some(active) = read_active_app_transaction(paths)?
        && !matches!(
            active.state,
            AppTransactionState::Committed | AppTransactionState::RolledBack
        )
    {
        return Err(format!(
            "unresolved app bundle transaction {} in state {:?}; refusing new mutation",
            active.transaction_id, active.state
        ));
    }
    Ok(())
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

/// Construct `~/Applications/.Herdr MCP.app.<tx>.new`, sign it with the pinned
/// local signing identity, and verify bundle integrity, DR, Bundle ID, Mach-O
/// architecture, and absence of `com.apple.quarantine`.
pub(super) fn stage_app_bundle_update(
    paths: &ServicePaths,
    source_binary: &Path,
    version: &str,
    ops: &dyn AppTransactionOps,
) -> Result<StagedHostAppUpdate, String> {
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

    let staged = (|| -> Result<VerifiedAppBundle, String> {
        ops.checkpoint(AppTxFailurePoint::Staging)?;
        build_app_bundle(source_binary, &staging_bundle_path, version)?;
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
        Ok(verified)
    })();

    let verified = match staged {
        Ok(verified) => verified,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_bundle_path);
            return Err(error);
        }
    };
    let generation_id = format!("rust-{}", &verified.manifest_sha256[..16]);
    let is_self_payload =
        fs::canonicalize(source_binary).ok() == fs::canonicalize(&paths.orchestrator_binary).ok();
    Ok(StagedHostAppUpdate {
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

struct UpdatePreflightState {
    existing_bytes: Vec<u8>,
    existing: ServiceDescriptor,
    previous_current: PathBuf,
    previous_generation: String,
    old_pid: u64,
    old_bundle_sha256: Option<String>,
}

struct PreparedAppUpdate {
    verified: VerifiedAppBundle,
    new_plist: Vec<u8>,
    rollback_id: String,
    tx_id: String,
    prev_marker_bytes: Option<Vec<u8>>,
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
    if let Err(error) =
        verify_lease_matches(lease, paths).and_then(|()| ensure_no_blocked_app_transaction(paths))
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
        ops.verify_single_owner_sidecars_absent(paths)?;
        let previous_current = current_target(paths)?
            .ok_or_else(|| "single-host runtime/current pointer is missing".to_owned())?;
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
        let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
        let active_gen = store
            .active_runtime_generation()?
            .map(|record| record.generation_id);
        if active_gen.as_deref() != Some(previous_generation.as_str()) {
            return Err("single-host generation ledger does not match runtime/current".to_owned());
        }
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
        Ok(UpdatePreflightState {
            existing_bytes,
            existing,
            previous_current,
            previous_generation,
            old_pid,
            old_bundle_sha256,
        })
    })();

    let UpdatePreflightState {
        existing_bytes,
        existing,
        previous_current,
        previous_generation,
        old_pid,
        old_bundle_sha256,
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
        let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
        let archived_exec = paths.generation_app_executable(&staged.generation_id);
        store.stage_runtime_generation(
            &staged.generation_id,
            &archived_exec.to_string_lossy(),
            &re_verified.manifest_sha256,
            "host-app-update",
            now,
        )?;
        let new_plist = build_updated_app_plist(paths, &existing, &staged.generation_id)?;
        let server_backup = backup_bytes(paths, "rust-server", &existing_bytes)?;
        let rollback_id = format!(
            "rb-{}-rust-{}",
            now,
            re_verified.manifest_sha256.get(..8).unwrap_or("generation")
        );
        store.prepare_service_rollback(&ServiceRollbackRecord {
            rollback_id: rollback_id.clone(),
            source_kind: "rust".to_owned(),
            activated_generation_id: staged.generation_id.clone(),
            server_plist_backup: Some(server_backup),
            watchdog_plist_backup: None,
            previous_current_target: Some(previous_current.to_string_lossy().into_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at: now,
            state: "prepared".to_owned(),
        })?;
        let prev_marker_bytes =
            read_optional_bounded(&app_layout_marker_path(paths), MAX_APP_JSON_BYTES)?;
        Ok(PreparedAppUpdate {
            verified: re_verified,
            new_plist,
            rollback_id,
            tx_id: staged.tx_id.clone(),
            prev_marker_bytes,
        })
    })();

    let PreparedAppUpdate {
        verified,
        new_plist,
        rollback_id,
        tx_id,
        prev_marker_bytes,
    } = match prep {
        Ok(ok) => ok,
        Err(error) => {
            staged.cleanup();
            return Err(error);
        }
    };

    let backup_bundle_path = sibling_backup_path(paths, &tx_id);
    if fs::symlink_metadata(&backup_bundle_path).is_ok() {
        staged.cleanup();
        let _ = StateStore::open_in_dir(&paths.config_dir, "state").and_then(|store| {
            store.mark_prepared_service_rollback(&rollback_id, "aborted", now_ms_i64())
        });
        return Err(format!(
            "sibling backup bundle path already exists: {}",
            backup_bundle_path.display()
        ));
    }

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
        created_at_ms: created_ms,
        updated_at_ms: created_ms,
        detail: Some("staged sibling bundle verified; beginning host cutover".to_owned()),
    };
    if let Err(error) = write_app_transaction_journal(paths, &journal) {
        staged.cleanup();
        let _ = StateStore::open_in_dir(&paths.config_dir, "state").and_then(|store| {
            store.mark_prepared_service_rollback(&rollback_id, "aborted", now_ms_i64())
        });
        return Err(error);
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
    let new_source_commit = if staged.is_self_payload {
        crate::runtime_meta::compiled_source_commit().map(str::to_owned)
    } else {
        None
    };

    let mut old_stopped = false;
    let mut old_moved_to_backup = false;
    let mut new_moved_to_stable = false;
    let mut bootstrapped = false;

    let activation = (|| -> Result<u64, String> {
        ops.stop_and_prove_exit(&paths.service_label, Some(old_pid))?;
        old_stopped = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        if old_bundle_sha256.is_some() {
            ops.checkpoint(AppTxFailurePoint::RenameOldToBackup)?;
            ops.rename_path(&paths.stable_app_bundle, &backup_bundle_path)?;
            sync_dir(&paths.applications_dir)?;
            old_moved_to_backup = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)?;
        }

        ops.checkpoint(AppTxFailurePoint::RenameNewToStable)?;
        ops.rename_path(&staged.staging_bundle_path, &paths.stable_app_bundle)?;
        sync_dir(&paths.applications_dir)?;
        new_moved_to_stable = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::NewMovedToStable;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        ops.checkpoint(AppTxFailurePoint::Plist)?;
        atomic_write_fsynced(&paths.plist, &new_plist, 0o600)?;
        switch_current_generation_id(paths, &staged.generation_id)?;
        let new_marker = layout_marker_from_verified(paths, &staged.generation_id, &verified);
        write_app_layout_marker(paths, &new_marker)?;
        let new_descriptor = describe_service(Some(&new_plist), paths)?;
        if new_descriptor.kind != ServiceKind::Rust
            || new_descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err("updated plist failed single_host_app_v1 validation".to_owned());
        }
        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        ops.checkpoint(AppTxFailurePoint::Start)?;
        ops.bootstrap(&paths.plist, &paths.service_label)?;
        bootstrapped = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        ops.checkpoint(AppTxFailurePoint::Health)?;
        ops.verify_bundle(
            &paths.stable_app_bundle,
            &verified.identity,
            Some(&verified.manifest_sha256),
            Some(&verified.executable_sha256),
        )?;
        let active_target = current_target(paths)?;
        let expected_target = PathBuf::from("generations").join(&staged.generation_id);
        if active_target.as_ref() != Some(&expected_target) {
            return Err("runtime/current does not point to new generation".to_owned());
        }
        let marker = read_app_layout_marker(paths)?
            .ok_or_else(|| "app-layout.json missing after update".to_owned())?;
        if marker.generation_id != staged.generation_id
            || marker.manifest_sha256 != verified.manifest_sha256
        {
            return Err("app-layout.json does not match new generation".to_owned());
        }
        ops.verify_single_owner_sidecars_absent(paths)?;
        let new_pid = ops.verify_running_host(
            &new_descriptor,
            paths.port,
            &paths.service_label,
            &staged.generation_id,
        )?;
        if new_pid == old_pid {
            return Err("restarted host unexpectedly kept previous PID".to_owned());
        }

        ops.checkpoint(AppTxFailurePoint::Commit)?;
        let mut store = StateStore::open_in_dir(&paths.config_dir, "state")?;
        let transition = GenerationTransitionRecord {
            timestamp_ms: now_ms_i64(),
            previous_generation: Some(previous_generation.clone()),
            new_generation: Some(staged.generation_id.clone()),
            previous_source_commit: previous_source_commit.clone(),
            new_source_commit: new_source_commit.clone(),
            trigger: crate::qualification::generation_trigger("service_install"),
        };
        store.activate_runtime_generation_with_transition(
            &staged.generation_id,
            Some(&rollback_id),
            transition.timestamp_ms,
            &transition,
        )?;
        journal.app_bundle.new_owner_pid = Some(new_pid);
        journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        journal.state = AppTransactionState::Committed;
        journal.cutover_committed = true;
        journal.updated_at_ms = now_ms_u64();
        journal.detail = Some("app bundle update verified and committed".to_owned());
        write_app_transaction_journal(paths, &journal)?;
        Ok(new_pid)
    })();

    let new_pid = match activation {
        Ok(pid) => pid,
        Err(error) => {
            journal.state = AppTransactionState::RollingBack;
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!("pre-commit recovery started after: {error}"));
            let _ = write_app_transaction_journal(paths, &journal);

            let recovery_result = (|| -> Result<(), String> {
                if bootstrapped || ops.label_loaded_state(&paths.service_label) == Some(true) {
                    let pid = ops.service_pid(&paths.service_label);
                    ops.stop_and_prove_exit(&paths.service_label, pid)?;
                }
                if new_moved_to_stable && fs::symlink_metadata(&paths.stable_app_bundle).is_ok() {
                    fs::rename(&paths.stable_app_bundle, &staged.staging_bundle_path).map_err(
                        |rename_err| {
                            format!("cannot move failed stable app back to staging: {rename_err}")
                        },
                    )?;
                }
                if old_moved_to_backup {
                    fs::rename(&backup_bundle_path, &paths.stable_app_bundle).map_err(
                        |rename_err| {
                            format!("cannot restore old stable app from backup: {rename_err}")
                        },
                    )?;
                    sync_dir(&paths.applications_dir)?;
                }
                if let Some(expected_old_hash) = old_bundle_sha256.as_deref() {
                    let restored_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
                    if restored_hash != expected_old_hash {
                        return Err(
                            "restored stable app bundle manifest hash does not match previous generation"
                                .to_owned(),
                        );
                    }
                }
                atomic_write_fsynced(&paths.plist, &existing_bytes, 0o600)?;
                restore_current(paths, Some(&previous_current))?;
                restore_app_layout_marker_bytes(paths, prev_marker_bytes.as_deref())?;
                if old_stopped || ops.label_loaded_state(&paths.service_label) != Some(true) {
                    ops.bootstrap(&paths.plist, &paths.service_label)?;
                }
                ops.verify_running_host(
                    &existing,
                    paths.port,
                    &paths.service_label,
                    &previous_generation,
                )?;
                if fs::symlink_metadata(&staged.staging_bundle_path).is_ok() {
                    let _ = fs::remove_dir_all(&staged.staging_bundle_path);
                }
                Ok(())
            })();

            let _ = StateStore::open_in_dir(&paths.config_dir, "state").and_then(|store| {
                store.mark_prepared_service_rollback(
                    &rollback_id,
                    if recovery_result.is_ok() {
                        "auto_rolled_back"
                    } else {
                        "rollback_failed"
                    },
                    now_ms_i64(),
                )
            });

            match recovery_result {
                Ok(()) => {
                    journal.app_bundle.rename_stage = AppBundleRenameStage::RestoredOld;
                    journal.state = AppTransactionState::RolledBack;
                    journal.updated_at_ms = now_ms_u64();
                    journal.detail = Some(format!("restored previous layout after: {error}"));
                    let _ = write_app_transaction_journal(paths, &journal);
                    return Err(format!(
                        "Herdr MCP.app activation failed and previous generation was restored: {error}"
                    ));
                }
                Err(recovery_error) => {
                    journal.state = AppTransactionState::RecoveryFailed;
                    journal.updated_at_ms = now_ms_u64();
                    journal.detail = Some(format!(
                        "activation failed ({error}); recovery failed ({recovery_error})"
                    ));
                    let _ = write_app_transaction_journal(paths, &journal);
                    return Err(format!(
                        "Herdr MCP.app activation failed ({error}); recovery also failed: {recovery_error}"
                    ));
                }
            }
        }
    };

    // Deferred GC only runs after durable commit; GC failure never reverts a committed update.
    let mut backup_gc_ok = true;
    if old_moved_to_backup
        && fs::symlink_metadata(&backup_bundle_path).is_ok()
        && (fs::remove_dir_all(&backup_bundle_path).is_err()
            || sync_dir(&paths.applications_dir).is_err())
    {
        backup_gc_ok = false;
    }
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
        "rollback_ready": true,
        "backup_bundle_gc_ok": backup_gc_ok,
    });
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
    let staged = stage_app_bundle_update(paths, payload, version, ops)?;
    commit_staged_app_bundle_update(paths, lease, staged, ops)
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
    ensure_no_blocked_app_transaction(paths)?;
    ensure_applications_dir(paths)?;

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
    let current = describe_service(Some(&current_bytes), paths)?;
    if current.kind != ServiceKind::Rust || current.layout != Some(ServiceLayout::SingleHostAppV1) {
        return Err("app bundle rollback requires an active single_host_app_v1 service".to_owned());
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

    let mut store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    let active_generation = store.active_runtime_generation()?;
    if active_generation
        .as_ref()
        .map(|gen_rec| gen_rec.generation_id.as_str())
        != Some(current_generation.as_str())
    {
        return Err(format!(
            "runtime generation ledger is not aligned with current service generation {current_generation}"
        ));
    }

    let rollback = store
        .latest_ready_service_rollback()?
        .ok_or_else(|| "no ready service rollback is available".to_owned())?;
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

    let rollback = match store.claim_service_rollback(&rollback.rollback_id) {
        Ok(claimed) => claimed,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_bundle_path);
            return Err(format!("service rollback could not be claimed: {error}"));
        }
    };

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
        created_at_ms: created_ms,
        updated_at_ms: created_ms,
        detail: Some("verified archived bundle staged for rollback".to_owned()),
    };
    if let Err(error) = write_app_transaction_journal(paths, &journal) {
        let _ = fs::remove_dir_all(&staging_bundle_path);
        let _ = store.finish_service_rollback(&rollback.rollback_id, "ready", now_ms_i64());
        return Err(error);
    }

    let mut old_stopped = false;
    let mut old_moved_to_backup = false;
    let mut new_moved_to_stable = false;
    let mut bootstrapped = false;

    let apply = (|| -> Result<Option<u64>, String> {
        if current_was_loaded {
            ops.stop_and_prove_exit(&paths.service_label, current_host_pid)?;
            old_stopped = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::OldHostStopped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)?;
        }

        ops.checkpoint(AppTxFailurePoint::RenameOldToBackup)?;
        ops.rename_path(&paths.stable_app_bundle, &backup_bundle_path)?;
        sync_dir(&paths.applications_dir)?;
        old_moved_to_backup = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::OldMovedToBackup;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        ops.checkpoint(AppTxFailurePoint::RenameNewToStable)?;
        ops.rename_path(&staging_bundle_path, &paths.stable_app_bundle)?;
        sync_dir(&paths.applications_dir)?;
        new_moved_to_stable = true;
        journal.app_bundle.rename_stage = AppBundleRenameStage::NewMovedToStable;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        ops.checkpoint(AppTxFailurePoint::Plist)?;
        atomic_write_fsynced(&paths.plist, &source_bytes, 0o600)?;
        restore_current(paths, Some(&previous_target))?;
        let restored_marker =
            layout_marker_from_verified(paths, &previous_generation_id, &verified_archive);
        write_app_layout_marker(paths, &restored_marker)?;
        let source_descriptor = describe_service(Some(&source_bytes), paths)?;
        if source_descriptor.kind != ServiceKind::Rust
            || source_descriptor.layout != Some(ServiceLayout::SingleHostAppV1)
        {
            return Err("restored rollback plist failed single_host_app_v1 validation".to_owned());
        }
        journal.app_bundle.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
        journal.updated_at_ms = now_ms_u64();
        write_app_transaction_journal(paths, &journal)?;

        let new_pid = if rollback.server_was_loaded {
            ops.checkpoint(AppTxFailurePoint::Start)?;
            ops.bootstrap(&paths.plist, &paths.service_label)?;
            bootstrapped = true;
            journal.app_bundle.rename_stage = AppBundleRenameStage::Bootstrapped;
            journal.updated_at_ms = now_ms_u64();
            write_app_transaction_journal(paths, &journal)?;

            ops.checkpoint(AppTxFailurePoint::Health)?;
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &verified_archive.identity,
                Some(&verified_archive.manifest_sha256),
                Some(&verified_archive.executable_sha256),
            )?;
            ops.verify_single_owner_sidecars_absent(paths)?;
            let pid = ops.verify_running_host(
                &source_descriptor,
                paths.port,
                &paths.service_label,
                &previous_generation_id,
            )?;
            Some(pid)
        } else {
            ops.checkpoint(AppTxFailurePoint::Health)?;
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &verified_archive.identity,
                Some(&verified_archive.manifest_sha256),
                Some(&verified_archive.executable_sha256),
            )?;
            None
        };

        ops.checkpoint(AppTxFailurePoint::Commit)?;
        store.complete_service_rollback(
            &rollback.rollback_id,
            &rollback.activated_generation_id,
            Some(&previous_generation_id),
            now_ms_i64(),
        )?;
        journal.app_bundle.new_owner_pid = new_pid;
        journal.app_bundle.rename_stage = AppBundleRenameStage::Committed;
        journal.state = AppTransactionState::Committed;
        journal.cutover_committed = true;
        journal.updated_at_ms = now_ms_u64();
        journal.detail = Some("app bundle rollback verified and committed".to_owned());
        write_app_transaction_journal(paths, &journal)?;
        Ok(new_pid)
    })();

    let new_pid = match apply {
        Ok(pid) => pid,
        Err(error) => {
            journal.state = AppTransactionState::RollingBack;
            journal.updated_at_ms = now_ms_u64();
            journal.detail = Some(format!("rollback failure recovery started after: {error}"));
            let _ = write_app_transaction_journal(paths, &journal);

            let restore_result = (|| -> Result<(), String> {
                if bootstrapped || ops.label_loaded_state(&paths.service_label) == Some(true) {
                    let pid = ops.service_pid(&paths.service_label);
                    ops.stop_and_prove_exit(&paths.service_label, pid)?;
                }
                if new_moved_to_stable && fs::symlink_metadata(&paths.stable_app_bundle).is_ok() {
                    fs::rename(&paths.stable_app_bundle, &staging_bundle_path).map_err(
                        |rename_err| {
                            format!("cannot move failed rollback stable app back to staging: {rename_err}")
                        },
                    )?;
                }
                if old_moved_to_backup {
                    fs::rename(&backup_bundle_path, &paths.stable_app_bundle).map_err(
                        |rename_err| {
                            format!("cannot restore current stable app from backup: {rename_err}")
                        },
                    )?;
                    sync_dir(&paths.applications_dir)?;
                }
                let restored_hash = bundle_manifest_sha256(&paths.stable_app_bundle)?;
                if restored_hash != current_bundle_sha256 {
                    return Err(
                        "restored stable app bundle hash after rollback failure does not match current generation"
                            .to_owned(),
                    );
                }
                atomic_write_fsynced(&paths.plist, &current_bytes, 0o600)?;
                restore_current(paths, Some(&current_target_val))?;
                restore_app_layout_marker_bytes(paths, current_marker_bytes.as_deref())?;
                if current_was_loaded
                    && (old_stopped || ops.label_loaded_state(&paths.service_label) != Some(true))
                {
                    ops.bootstrap(&paths.plist, &paths.service_label)?;
                    ops.verify_running_host(
                        &current,
                        paths.port,
                        &paths.service_label,
                        &current_generation,
                    )?;
                }
                if fs::symlink_metadata(&staging_bundle_path).is_ok() {
                    let _ = fs::remove_dir_all(&staging_bundle_path);
                }
                Ok(())
            })();

            let rollback_state = if restore_result.is_ok() {
                "ready"
            } else {
                "rollback_failed"
            };
            let _ =
                store.finish_service_rollback(&rollback.rollback_id, rollback_state, now_ms_i64());

            match restore_result {
                Ok(()) => {
                    journal.app_bundle.rename_stage = AppBundleRenameStage::RestoredOld;
                    journal.state = AppTransactionState::RolledBack;
                    journal.updated_at_ms = now_ms_u64();
                    journal.detail = Some(format!(
                        "restored current app after rollback failure: {error}"
                    ));
                    let _ = write_app_transaction_journal(paths, &journal);
                    return Err(format!(
                        "app bundle rollback failed and current generation was restored: {error}"
                    ));
                }
                Err(restore_error) => {
                    journal.state = AppTransactionState::RecoveryFailed;
                    journal.updated_at_ms = now_ms_u64();
                    journal.detail = Some(format!(
                        "rollback failed ({error}); restore failed ({restore_error})"
                    ));
                    let _ = write_app_transaction_journal(paths, &journal);
                    return Err(format!(
                        "app bundle rollback failed ({error}); restoring current generation also failed: {restore_error}"
                    ));
                }
            }
        }
    };

    if old_moved_to_backup && fs::symlink_metadata(&backup_bundle_path).is_ok() {
        let _ = fs::remove_dir_all(&backup_bundle_path);
        let _ = sync_dir(&paths.applications_dir);
    }

    let transition = GenerationTransitionRecord {
        timestamp_ms: now_ms_i64(),
        previous_generation: Some(current_generation.clone()),
        new_generation: Some(previous_generation_id.clone()),
        previous_source_commit: current_source_commit,
        new_source_commit: running_source_commit(paths.port),
        trigger: transition_trigger,
    };
    store.record_generation_transition(&transition)?;
    let evidence_recorded = store
        .record_service_event(
            "rollback",
            "ok",
            Some(&rollback.activated_generation_id),
            now_ms_i64(),
            Some("restored-single_host_app_v1"),
        )
        .is_ok();

    Ok(json!({
        "ok": true,
        "action": "rollback",
        "layout": ServiceLayout::SingleHostAppV1.as_str(),
        "transaction_id": tx_id,
        "rollback_id": rollback.rollback_id,
        "from_generation": rollback.activated_generation_id,
        "to_generation": previous_generation_id,
        "restored_implementation": rollback.source_kind,
        "restored_loaded": rollback.server_was_loaded,
        "host_pid": new_pid,
        "evidence_recorded": evidence_recorded,
        "generation_transition_recorded": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_signing_identity::app_bundle::{
        ObservedBundleSignature, bundle_code_resources_path, bundle_executable_path,
        executable_sha256, verify_app_bundle_with,
    };
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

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
        loaded: bool,
        pid: Option<u64>,
        next_pid: u64,
        running_generation: Option<String>,
        sidecars_present: bool,
        fail_at: Option<AppTxFailurePoint>,
        stop_calls: Vec<(String, Option<u64>)>,
        bootstrap_calls: Vec<String>,
    }

    struct FakeAppTransactionOps {
        state: Mutex<FakeState>,
    }

    impl FakeAppTransactionOps {
        fn new(identity: SignedIdentity) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    expected_identity: identity.clone(),
                    signer_identity: identity,
                    sign_calls: 0,
                    loaded: false,
                    pid: None,
                    next_pid: 1000,
                    running_generation: None,
                    sidecars_present: false,
                    fail_at: None,
                    stop_calls: Vec::new(),
                    bootstrap_calls: Vec::new(),
                }),
            }
        }
    }

    impl AppTransactionOps for FakeAppTransactionOps {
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

        fn label_loaded_state(&self, _label: &str) -> Option<bool> {
            Some(self.state.lock().unwrap().loaded)
        }

        fn service_pid(&self, _label: &str) -> Option<u64> {
            self.state.lock().unwrap().pid
        }

        fn stop_and_prove_exit(
            &self,
            label: &str,
            expected_pid: Option<u64>,
        ) -> Result<(), String> {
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
            let val = PlistValue::from_reader(Cursor::new(&bytes)).map_err(|e| e.to_string())?;
            let dict = val.as_dictionary().ok_or("plist not dict")?;
            let prog = dict
                .get("ProgramArguments")
                .and_then(PlistValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(PlistValue::as_string)
                .ok_or("missing ProgramArguments[0]")?;
            let gen_id = dict
                .get("EnvironmentVariables")
                .and_then(PlistValue::as_dictionary)
                .and_then(|env| env.get("HERDR_MCP_RUNTIME_GENERATION"))
                .and_then(PlistValue::as_string)
                .ok_or("missing generation in plist")?
                .to_owned();
            if !Path::new(prog).is_file() {
                return Err(format!("plist target executable missing: {prog}"));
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

        fn verify_single_owner_sidecars_absent(&self, _paths: &ServicePaths) -> Result<(), String> {
            if self.state.lock().unwrap().sidecars_present {
                return Err("sidecar still loaded".to_owned());
            }
            Ok(())
        }

        fn checkpoint(&self, point: AppTxFailurePoint) -> Result<(), String> {
            if self.state.lock().unwrap().fail_at == Some(point) {
                return Err(format!("injected failure at {point:?}"));
            }
            Ok(())
        }
    }

    struct TestEnv {
        root: PathBuf,
        paths: ServicePaths,
        lease: ServiceMutationLease,
        ops: FakeAppTransactionOps,
        bin_b: PathBuf,
        gen_a: String,
        manifest_a: String,
        plist_a: Vec<u8>,
        marker_a: Vec<u8>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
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
        TestEnv {
            root,
            paths,
            lease,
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

        env.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Health);
        let rb_err = rollback_app_bundle(&env.paths, &env.lease, &env.ops).unwrap_err();
        assert!(rb_err.contains("Health"));
        assert_eq!(
            bundle_manifest_sha256(&env.paths.stable_app_bundle).unwrap(),
            manifest_b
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
}
