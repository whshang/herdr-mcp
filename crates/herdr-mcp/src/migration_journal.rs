#![cfg_attr(not(unix), allow(dead_code))]

//! Durable migration journal executor, preflight inventory, and read-only
//! doctor projection for the 4-process -> single-host migration (P1-4B),
//! including the Windows split-owner migration.
//!
//! Scope & invariants:
//! - Owns durable journal persistence (`<config_dir>/migration/`), unique
//!   migration IDs, fsynced atomic writes, mutation-lease integration
//!   (`<config_dir>/service-mutation.lock`, the same lease the service manager
//!   holds), read-only preflight inventory, fail-closed resume classification,
//!   and `doctor --json` projection.
//! - Does NOT execute any production cutover, launchd mutation, plist switch,
//!   or broker deletion.
//! - Never serializes secrets (`HERDR_MCP_TOKEN`, device credentials, bearer
//!   tokens) and never leaks filesystem paths or raw error strings into
//!   `MigrationJournalSummary`.

use crate::config::Config;
use crate::herdr_supervisor;
use crate::instance::InstanceId;
use crate::link::ownership as link_ownership;
#[cfg(test)]
use crate::link::ownership::LINK_PROD_LABEL;
use crate::service_manager::{self, ServiceLayout, ServiceMutationLease};
use crate::single_host::{
    self, HostOwnerMode, MIGRATION_JOURNAL_SCHEMA_VERSION, MigrationJournal, MigrationJournalState,
    MigrationStepKind, MigrationStepRecord, MigrationStepStatus, RollbackMarkers,
    SingleHostLiveProbes, TccInventory,
};
use crate::tcc_broker;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const ACTIVE_JOURNAL_SCHEMA_VERSION: u32 = 1;
const MIGRATION_DIR_NAME: &str = "migration";
const ACTIVE_JOURNAL_FILE: &str = "active-journal.json";
const JOURNAL_FILE_PREFIX: &str = "migration-journal-";
const JOURNAL_FILE_SUFFIX: &str = ".json";
const JOURNAL_FILE_MODE: u32 = 0o600;

const MAX_JOURNAL_BYTES: u64 = 512 * 1024;
const MAX_PLIST_BYTES: u64 = 256 * 1024;
const MAX_CONTROL_BYTES: u64 = 256 * 1024;
const MAX_BROKER_BYTES: u64 = 256 * 1024 * 1024;

const RUNTIME_CONTROL_FILES: [&str; 4] = [
    "runtime-control.json",
    "runtime-status.json",
    "runtime-control-prod.json",
    "runtime-status-prod.json",
];

const CANONICAL_STEPS: [MigrationStepKind; 6] = [
    MigrationStepKind::Inventory,
    MigrationStepKind::StageGeneration,
    MigrationStepKind::StageHostService,
    MigrationStepKind::VerifyTccAuthorization,
    MigrationStepKind::CutoverServices,
    MigrationStepKind::VerifyPostCutover,
];

#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_backup_path(config_dir: &Path, id: &str) -> PathBuf {
    config_dir
        .join(MIGRATION_DIR_NAME)
        .join(format!("{id}-linux-backup.json"))
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn windows_backup_path(config_dir: &Path, id: &str) -> PathBuf {
    config_dir
        .join(MIGRATION_DIR_NAME)
        .join(format!("{id}-windows-backup.json"))
}

/// Rename phase for a transactional macOS `Herdr MCP.app` bundle switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum AppBundleRenameStage {
    Staged,
    OldHostStopped,
    OldMovedToBackup,
    NewMovedToStable,
    PlistAndCurrentUpdated,
    Bootstrapped,
    Committed,
    RestoredOld,
}

/// Durable app-bundle transaction state shared between migration and host-app
/// update/rollback journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct AppBundleJournalState {
    pub(crate) app_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) staging_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backup_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) old_bundle_sha256: Option<String>,
    pub(crate) new_bundle_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) old_generation_id: Option<String>,
    pub(crate) new_generation_id: String,
    pub(crate) signing_certificate_fingerprint: String,
    pub(crate) signing_designated_requirement: String,
    pub(crate) rename_stage: AppBundleRenameStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_owner_pid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) new_owner_pid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owner_launch_id: Option<String>,
}

/// Durable journal envelope persisting [`MigrationJournal`] alongside the
/// captured [`preflight::PreflightInventory`] and optional handover stop proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedMigrationJournal {
    #[serde(flatten)]
    pub(crate) journal: MigrationJournal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preflight_inventory: Option<preflight::PreflightInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) split_link_stop_proof: Option<crate::link::handover::SplitLinkStopProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) app_bundle: Option<AppBundleJournalState>,
}

impl PersistedMigrationJournal {
    pub(crate) fn parse_and_validate(bytes: &[u8]) -> Result<Self, String> {
        let persisted: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid migration journal JSON: {error}"))?;
        persisted
            .journal
            .validate()
            .map_err(|errors| format!("invalid migration journal: {}", errors.join("; ")))?;
        validate_canonical_step_completeness(&persisted.journal)?;
        Ok(persisted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveJournalPointer {
    schema_version: u32,
    migration_id: String,
    journal_file: String,
}

/// Compact fail-closed resume outcome. The validated journal is attached once
/// by [`inspect_resume_state`] instead of inside every variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeOutcome {
    None,
    Resumable {
        next_step: MigrationStepKind,
    },
    AwaitingTccAuthorization,
    InterruptedPreCutover {
        interrupted_step: MigrationStepKind,
    },
    AlreadyCommitted,
    RolledBack,
    Blocked {
        reason: &'static str,
        interrupted_step: Option<MigrationStepKind>,
        pre_commit_abort_allowed: Option<bool>,
        detail: String,
    },
}

/// Read-only resume state of `<config_dir>/migration/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeState {
    pub(crate) outcome: ResumeOutcome,
    /// The validated journal, when one was produced and read.
    pub(crate) journal: Option<PersistedMigrationJournal>,
    /// Pointer id observed even when the journal itself could not be read.
    pub(crate) migration_id: Option<String>,
}

impl ResumeState {
    fn bare() -> Self {
        Self {
            outcome: ResumeOutcome::None,
            journal: None,
            migration_id: None,
        }
    }

    /// No journal could be produced or read: `reason` is the stable code that
    /// `doctor` reports instead of the raw detail.
    fn unreadable(reason: &'static str, migration_id: Option<String>, detail: String) -> Self {
        Self {
            outcome: ResumeOutcome::Blocked {
                reason,
                interrupted_step: None,
                pre_commit_abort_allowed: None,
                detail,
            },
            migration_id,
            ..Self::bare()
        }
    }
}

/// Read-only `doctor --json` projection under `single_host.migration_journal`.
/// Never carries filesystem paths, secrets, or raw serde/OS error text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MigrationJournalSummary {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_state: Option<MigrationJournalState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<MigrationStepKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted_step: Option<MigrationStepKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cutover_committed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_commit_abort_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl MigrationJournalSummary {
    fn absent() -> Self {
        Self {
            status: "absent",
            ..Self::default()
        }
    }

    /// Base projection of a journalled migration; [`probe_doctor_summary`] then
    /// patches the resume-status-specific fields.
    fn observed(persisted: &PersistedMigrationJournal) -> Self {
        let journal = &persisted.journal;
        Self {
            status: "observed",
            migration_id: Some(journal.migration_id.clone()),
            journal_state: Some(journal.state),
            target_generation: Some(journal.target_generation.clone()),
            previous_generation: Some(journal.rollback.previous_generation.clone()),
            cutover_committed: Some(journal.cutover_committed),
            pre_commit_abort_allowed: Some(journal.rollback.legacy_four_process_restore_allowed),
            updated_at_ms: Some(journal.updated_at_ms),
            ..Self::default()
        }
    }
}

/// Read-only `doctor --json` probe of `<config_dir>/migration/`.
pub(crate) fn probe_doctor_summary(config_dir: &Path) -> MigrationJournalSummary {
    let state = inspect_resume_state(config_dir);
    let mut summary = match &state.journal {
        Some(persisted) => MigrationJournalSummary::observed(persisted),
        None => MigrationJournalSummary::absent(),
    };
    summary.migration_id = state.migration_id.clone().or(summary.migration_id);
    if let ResumeOutcome::Resumable { next_step } = state.outcome {
        summary.next_step = Some(next_step);
    }
    match &state.outcome {
        ResumeOutcome::None => return summary,
        ResumeOutcome::Resumable { .. } => summary.resume_status = Some("resumable"),
        ResumeOutcome::AwaitingTccAuthorization => {
            summary.resume_status = Some("awaiting_tcc_authorization");
            summary.next_step = Some(MigrationStepKind::VerifyTccAuthorization);
            summary.reason = Some("tcc_authorization_required");
        }
        ResumeOutcome::InterruptedPreCutover { interrupted_step } => {
            summary.resume_status = Some("interrupted_pre_cutover");
            summary.interrupted_step = Some(*interrupted_step);
            summary.reason = Some("interrupted_pre_cutover_step");
        }
        ResumeOutcome::AlreadyCommitted => summary.resume_status = Some("committed"),
        ResumeOutcome::RolledBack => summary.resume_status = Some("rolled_back"),
        ResumeOutcome::Blocked {
            reason,
            interrupted_step,
            pre_commit_abort_allowed,
            ..
        } => {
            // A pointer id without a readable journal stays `unreadable`.
            summary.status = if state.journal.is_some() {
                "observed"
            } else {
                "unreadable"
            };
            summary.resume_status = Some("blocked");
            summary.interrupted_step = *interrupted_step;
            summary.pre_commit_abort_allowed =
                pre_commit_abort_allowed.or(summary.pre_commit_abort_allowed);
            summary.reason = Some(reason);
        }
    }
    summary
}

/// Read-only inspection of `<config_dir>/migration/` returning a fail-closed
/// [`ResumeState`]. Never creates or mutates any files.
pub(crate) fn inspect_resume_state(config_dir: &Path) -> ResumeState {
    let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
    let persisted = match load_active_journal(&migration_dir) {
        Ok(ActiveJournalLoad::Journal(persisted)) => *persisted,
        Ok(ActiveJournalLoad::NoDirectory) => return ResumeState::bare(),
        Ok(ActiveJournalLoad::NoPointer) => {
            return match detect_orphan_journals(&migration_dir) {
                Ok(false) => ResumeState::bare(),
                Ok(true) => ResumeState::unreadable(
                    "orphan_migration_journal_without_active_pointer",
                    None,
                    "migration journal files exist without active-journal.json".to_owned(),
                ),
                Err(detail) => ResumeState::unreadable("migration_dir_unreadable", None, detail),
            };
        }
        Err(error) => {
            return ResumeState::unreadable(error.reason, error.migration_id, error.detail);
        }
    };
    ResumeState {
        outcome: classify_validated_journal(&persisted.journal),
        journal: Some(persisted),
        migration_id: None,
    }
}

/// Whether `<config_dir>/migration/` has no active or orphan migration journal
/// (`ResumeOutcome::None`). Any existing journal — active, paused, committed,
/// rolled back, failed, corrupt, or orphan — returns `false` so callers fail
/// closed and require a valid [`SplitLinkStopProof`].
pub(crate) fn has_no_migration_journal(config_dir: &Path) -> bool {
    matches!(
        inspect_resume_state(config_dir).outcome,
        ResumeOutcome::None
    )
}

/// Read-only lookup of a valid [`SplitLinkStopProof`] recorded by the migration
/// executor. Fails closed (`None`) unless the active journal is validated,
/// targets [`HostOwnerMode::SingleHost`], and is either committed
/// (`cutover_committed=true`) or currently executing `CutoverServices`
/// (`InProgress` or `Completed` before commit).
pub(crate) fn read_split_link_stop_proof(
    config_dir: &Path,
) -> Option<crate::link::handover::SplitLinkStopProof> {
    let state = inspect_resume_state(config_dir);
    let persisted = state.journal?;
    let proof = persisted.split_link_stop_proof?;
    if !proof.pid_exited {
        return None;
    }
    let journal = &persisted.journal;
    let admitted = if journal.to_mode == HostOwnerMode::SingleHost {
        match journal.state {
            MigrationJournalState::Committed => journal.cutover_committed,
            MigrationJournalState::InProgress => {
                !journal.cutover_committed
                    && journal.steps.iter().any(|record| {
                        record.step == MigrationStepKind::CutoverServices
                            && matches!(
                                record.status,
                                MigrationStepStatus::InProgress | MigrationStepStatus::Completed
                            )
                    })
            }
            _ => false,
        }
    } else if journal.from_mode == HostOwnerMode::SingleHost
        && journal.to_mode == HostOwnerMode::SeparateWindowsOwners
    {
        !journal.cutover_committed
            && matches!(
                journal.state,
                MigrationJournalState::RollingBack | MigrationJournalState::RolledBack
            )
    } else {
        false
    };
    admitted.then_some(proof)
}

/// Fixed reason code, optional safe pointer id, and diagnostic detail. Kept small
/// so the loader's `Err` stays cheap.
struct ActiveJournalError {
    reason: &'static str,
    migration_id: Option<String>,
    detail: String,
}

impl ActiveJournalError {
    fn new(reason: &'static str, migration_id: Option<String>, detail: String) -> Self {
        Self {
            reason,
            migration_id,
            detail,
        }
    }
}

/// Loader result of `<config_dir>/migration/`.
enum ActiveJournalLoad {
    /// The migration directory does not exist.
    NoDirectory,
    /// The directory exists but holds no active pointer.
    NoPointer,
    Journal(Box<PersistedMigrationJournal>),
}

/// Load the active pointer and the journal it references, validating the
/// migration directory type, pointer schema, filename invariant, journal
/// invariants, and id agreement. Both `doctor` and the mutation loader go through
/// this path, so a symlinked or non-directory `migration/` is rejected before its
/// contents are read. The pointer is the only authority: a journal file alone is
/// never trusted.
fn load_active_journal(migration_dir: &Path) -> Result<ActiveJournalLoad, ActiveJournalError> {
    match fs::symlink_metadata(migration_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ActiveJournalLoad::NoDirectory);
        }
        Err(error) => {
            return Err(ActiveJournalError::new(
                "migration_dir_unreadable",
                None,
                format!("cannot inspect migration dir: {error}"),
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(ActiveJournalError::new(
                "migration_dir_invalid",
                None,
                "migration dir must be a real directory".to_owned(),
            ));
        }
        Ok(_) => {}
    }
    let pointer_bytes =
        match read_regular_bounded(&migration_dir.join(ACTIVE_JOURNAL_FILE), MAX_JOURNAL_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(ActiveJournalLoad::NoPointer),
            Err(detail) => {
                return Err(ActiveJournalError::new(
                    "active_pointer_unreadable",
                    None,
                    detail,
                ));
            }
        };
    let pointer: ActiveJournalPointer =
        serde_json::from_slice(&pointer_bytes).map_err(|error| {
            ActiveJournalError::new(
                "active_pointer_corrupt",
                None,
                format!("invalid active-journal.json: {error}"),
            )
        })?;
    let id_is_safe = single_host::is_safe_identifier(&pointer.migration_id);
    if pointer.schema_version != ACTIVE_JOURNAL_SCHEMA_VERSION
        || !id_is_safe
        || pointer.journal_file != journal_filename(&pointer.migration_id)
    {
        return Err(ActiveJournalError::new(
            "active_pointer_invalid",
            id_is_safe.then_some(pointer.migration_id),
            "active-journal.json failed schema or filename invariant".to_owned(),
        ));
    }
    let journal_path = migration_dir.join(&pointer.journal_file);
    let journal_bytes = match read_regular_bounded(&journal_path, MAX_JOURNAL_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(ActiveJournalError::new(
                "active_journal_file_missing",
                Some(pointer.migration_id),
                "referenced migration journal file is missing".to_owned(),
            ));
        }
        Err(detail) => {
            return Err(ActiveJournalError::new(
                "migration_journal_unreadable",
                Some(pointer.migration_id),
                detail,
            ));
        }
    };
    let persisted =
        PersistedMigrationJournal::parse_and_validate(&journal_bytes).map_err(|detail| {
            ActiveJournalError::new(
                "migration_journal_corrupt_or_invalid",
                Some(pointer.migration_id.clone()),
                detail,
            )
        })?;
    if persisted.journal.migration_id != pointer.migration_id {
        return Err(ActiveJournalError::new(
            "active_pointer_id_mismatch",
            Some(pointer.migration_id),
            "active-journal.json migration_id does not match journal file".to_owned(),
        ));
    }
    Ok(ActiveJournalLoad::Journal(Box::new(persisted)))
}

fn detect_orphan_journals(migration_dir: &Path) -> Result<bool, String> {
    let entries = fs::read_dir(migration_dir)
        .map_err(|error| format!("cannot scan migration dir: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read migration dir entry: {error}"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(JOURNAL_FILE_PREFIX) && name.ends_with(JOURNAL_FILE_SUFFIX) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_canonical_step_completeness(journal: &MigrationJournal) -> Result<(), String> {
    if journal
        .steps
        .iter()
        .map(|record| record.step)
        .eq(CANONICAL_STEPS)
    {
        return Ok(());
    }
    Err(format!(
        "migration journal steps {:?} must be exactly the canonical sequence {:?}",
        journal
            .steps
            .iter()
            .map(|record| record.step)
            .collect::<Vec<_>>(),
        CANONICAL_STEPS
    ))
}

fn classify_validated_journal(journal: &MigrationJournal) -> ResumeOutcome {
    let allowed =
        !journal.cutover_committed && journal.rollback.legacy_four_process_restore_allowed;
    let step_status = |kind: MigrationStepKind| {
        journal
            .steps
            .iter()
            .find(|record| record.step == kind)
            .map(|record| record.status)
    };
    let blocked = |reason: &'static str,
                   interrupted_step: Option<MigrationStepKind>,
                   pre_commit_abort_allowed: bool,
                   detail: &str| ResumeOutcome::Blocked {
        reason,
        interrupted_step,
        pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
        detail: detail.to_owned(),
    };

    match journal.state {
        MigrationJournalState::Committed => {
            if !journal.cutover_committed || journal.rollback.legacy_four_process_restore_allowed {
                return blocked(
                    "committed_journal_inconsistent",
                    None,
                    false,
                    "committed journal has invalid cutover/rollback flags",
                );
            }
            ResumeOutcome::AlreadyCommitted
        }
        MigrationJournalState::RolledBack => {
            if journal.cutover_committed || !journal.rollback.legacy_four_process_restore_allowed {
                return blocked(
                    "rolled_back_journal_inconsistent",
                    None,
                    allowed,
                    "rolled_back journal has inconsistent cutover/rollback flags",
                );
            }
            ResumeOutcome::RolledBack
        }
        MigrationJournalState::RollingBack => blocked(
            "migration_rollback_interrupted",
            None,
            allowed,
            "prior pre-commit rollback did not finish",
        ),
        MigrationJournalState::Failed => {
            let failed_step = journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::Failed)
                .map(|record| record.step);
            blocked(
                "migration_failed_requires_resolution",
                failed_step,
                allowed,
                "migration journal is in failed state",
            )
        }
        MigrationJournalState::AwaitingTccAuthorization => {
            let valid_pause = !journal.cutover_committed
                && step_status(MigrationStepKind::VerifyTccAuthorization)
                    == Some(MigrationStepStatus::Pending)
                && step_status(MigrationStepKind::CutoverServices)
                    == Some(MigrationStepStatus::Pending);
            if !valid_pause {
                return blocked(
                    "awaiting_tcc_state_inconsistent",
                    None,
                    allowed,
                    "awaiting_tcc_authorization journal has unexpected step statuses",
                );
            }
            ResumeOutcome::AwaitingTccAuthorization
        }
        MigrationJournalState::Planned | MigrationJournalState::InProgress => {
            if journal.cutover_committed {
                return blocked(
                    "uncommitted_state_has_cutover_committed",
                    None,
                    false,
                    "non-committed journal cannot have cutover_committed=true",
                );
            }
            if let Some(in_progress_step) = journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::InProgress)
                .map(|record| record.step)
            {
                return match in_progress_step {
                    MigrationStepKind::CutoverServices | MigrationStepKind::VerifyPostCutover => {
                        blocked(
                            "interrupted_during_destructive_cutover",
                            Some(in_progress_step),
                            journal.rollback.legacy_four_process_restore_allowed,
                            &format!(
                                "migration was interrupted during destructive step {in_progress_step:?}"
                            ),
                        )
                    }
                    step => ResumeOutcome::InterruptedPreCutover {
                        interrupted_step: step,
                    },
                };
            }
            if let Some((failed_step, failed_status)) = journal
                .steps
                .iter()
                .find(|record| {
                    matches!(
                        record.status,
                        MigrationStepStatus::Failed | MigrationStepStatus::RolledBack
                    )
                })
                .map(|record| (record.step, record.status))
            {
                return blocked(
                    "migration_step_failed_or_rolled_back",
                    Some(failed_step),
                    allowed,
                    &format!("step {failed_step:?} is {failed_status:?}"),
                );
            }
            if journal.steps.iter().any(|record| {
                record.step == MigrationStepKind::CutoverServices
                    && record.status == MigrationStepStatus::Completed
            }) {
                return blocked(
                    "interrupted_post_cutover",
                    Some(MigrationStepKind::VerifyPostCutover),
                    allowed
                        && journal.rollback.previous_owner_mode
                            != HostOwnerMode::SeparateLaunchAgents,
                    "cutover_services completed without verify_post_cutover completion",
                );
            }
            match journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::Pending)
                .map(|record| record.step)
            {
                Some(next_step) => ResumeOutcome::Resumable { next_step },
                None => blocked(
                    "all_steps_completed_without_commit",
                    None,
                    allowed,
                    "all steps finished but journal state is not committed",
                ),
            }
        }
    }
}

fn journal_filename(migration_id: &str) -> String {
    format!("{JOURNAL_FILE_PREFIX}{migration_id}{JOURNAL_FILE_SUFFIX}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Read at most `max_bytes` from an open reader; a longer file is an error, so the
/// cap is enforced while reading rather than from pre-read metadata alone.
fn read_capped(
    mut reader: impl std::io::Read,
    max_bytes: u64,
    path: &Path,
) -> Result<Vec<u8>, String> {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{} exceeds {max_bytes} bytes", path.display()));
    }
    Ok(bytes)
}

/// Read-only bounded read of a regular file. `Ok(None)` means "absent".
fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!("{} must be a regular file", path.display()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    }
    let file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    read_capped(file, max_bytes, path).map(Some)
}

/// Read-only preflight inventory capture for the 4-process -> single-host
/// migration. Never writes files, never spawns mutations, never leaks secrets.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) mod preflight {
    use super::*;
    use std::io::Read;

    /// Complete read-only preflight inventory captured before any cutover mutation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct PreflightInventory {
        pub(crate) captured_at_ms: u64,
        pub(crate) platform: String,
        pub(crate) owner_mode: HostOwnerMode,
        pub(crate) server_plist: PlistInventory,
        pub(crate) watchdog_plist: PlistInventory,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) health_watchdog_plist: Option<PlistInventory>,
        pub(crate) link_prod_plist: PlistInventory,
        pub(crate) legacy_link_plist: PlistInventory,
        pub(crate) supervisor_plist: PlistInventory,
        pub(crate) broker: BrokerPreflightInventory,
        pub(crate) runtime_control_files: Vec<RuntimeControlFileInventory>,
        pub(crate) generation_ledger: GenerationLedgerInventory,
        pub(crate) tcc: TccInventory,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(crate) app_bundle: Option<AppBundlePreflightInventory>,
        pub(crate) preflight_ok: bool,
        pub(crate) preflight_issues: Vec<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct AppBundlePreflightInventory {
        pub(crate) app_path: String,
        pub(crate) present: bool,
        pub(crate) bundle_id: Option<String>,
        pub(crate) manifest_sha256: Option<String>,
        pub(crate) executable_sha256: Option<String>,
        pub(crate) error: Option<String>,
    }

    /// Read-only digest and ownership facts for one LaunchAgent artifact.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct PlistInventory {
        pub(crate) label: String,
        pub(crate) present: bool,
        pub(crate) sha256: Option<String>,
        pub(crate) loaded: Option<bool>,
        pub(crate) implementation: Option<String>,
        pub(crate) owned: Option<bool>,
        /// Versioned managed-service layout recorded in the plist
        /// (`split_candidate_v1` / `single_host_v1`), as classified by the
        /// service manager from the validated `ProgramArguments` shape plus any
        /// declared marker; absent when the plist is missing, unparsable,
        /// unowned, or otherwise unclassifiable.
        pub(crate) service_layout: Option<String>,
        pub(crate) device_id: Option<String>,
        pub(crate) plist_generation: Option<String>,
        pub(crate) error: Option<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct BrokerPreflightInventory {
        pub(crate) installed: bool,
        pub(crate) binary_sha256: Option<String>,
        pub(crate) metadata_present: bool,
        pub(crate) metadata_sha256: Option<String>,
        pub(crate) revision: Option<u32>,
        pub(crate) candidate_revision: u32,
        pub(crate) metadata_invalid: Option<String>,
        /// Secret-free projection: the private designated requirement never
        /// serializes, so the broker identity cannot leak a signing requirement.
        #[serde(serialize_with = "single_host::serialize_option_code_identity")]
        pub(crate) identity: Option<tcc_broker::BrokerCodeIdentity>,
        pub(crate) reason: Option<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct RuntimeControlFileInventory {
        pub(crate) file_name: String,
        pub(crate) present: bool,
        pub(crate) sha256: Option<String>,
        pub(crate) revision: Option<u64>,
        pub(crate) processed_revision: Option<u64>,
        pub(crate) desired_active: Option<String>,
        pub(crate) active_generation: Option<String>,
        pub(crate) outcome: Option<String>,
        pub(crate) parse_error: Option<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct GenerationLedgerInventory {
        pub(crate) current_generation: Option<String>,
        pub(crate) current_target_present: bool,
        pub(crate) current_target_error: Option<String>,
        pub(crate) state_db_present: bool,
        pub(crate) ledger_active_generation: Option<String>,
        pub(crate) ledger_active_sha256: Option<String>,
        pub(crate) recorded_generation_count: Option<u64>,
        pub(crate) ready_rollback_id: Option<String>,
        pub(crate) ledger_error: Option<String>,
    }

    #[cfg(test)]
    pub(crate) fn capture_preflight_inventory(
        home: &Path,
        config_dir: &Path,
        instance: &InstanceId,
        config: Option<&Config>,
        probes: &SingleHostLiveProbes<'_>,
        watchdog_loaded: Option<bool>,
        now_ms: u64,
    ) -> PreflightInventory {
        capture_preflight_inventory_with_health_watchdog(
            home,
            config_dir,
            instance,
            config,
            probes,
            watchdog_loaded,
            None,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn capture_preflight_inventory_with_health_watchdog(
        home: &Path,
        config_dir: &Path,
        instance: &InstanceId,
        config: Option<&Config>,
        probes: &SingleHostLiveProbes<'_>,
        watchdog_loaded: Option<bool>,
        health_watchdog_loaded: Option<bool>,
        now_ms: u64,
    ) -> PreflightInventory {
        let single_host =
            single_host::collect_inventory_in(home, config_dir, instance, config, probes);
        let service = service_manager::inspect_service_artifacts(home, config_dir, instance);
        let supervisor_label = instance.supervisor_label();
        let supervisor =
            herdr_supervisor::inspect_artifacts_for_label(home, config_dir, &supervisor_label);
        let launch_agents = home.join("Library").join("LaunchAgents");

        let mut server_plist = inspect_plist(
            &launch_agents.join(format!("{}.plist", service.label)),
            &service.label,
            probes.mcp_loaded,
        );
        server_plist.implementation = Some(service.implementation.to_owned());
        server_plist.owned = single_host.subsystems.mcp.owned;
        server_plist.service_layout = service
            .service_layout
            .map(|layout| layout.as_str().to_owned());
        server_plist.plist_generation = service.plist_generation.clone();
        server_plist.error = service
            .plist_error
            .clone()
            .or(server_plist.error)
            .or_else(|| service.platform_unsupported_reason.clone());

        let watchdog_label = instance.watchdog_label();
        let watchdog_plist = inspect_plist(
            &launch_agents.join(format!("{watchdog_label}.plist")),
            &watchdog_label,
            watchdog_loaded,
        );

        let health_watchdog_label = instance.health_watchdog_label();
        let health_watchdog_plist = inspect_plist(
            &launch_agents.join(format!("{health_watchdog_label}.plist")),
            &health_watchdog_label,
            health_watchdog_loaded,
        );

        let link_prod_label = instance.link_prod_label();
        let mut link_prod = inspect_plist(
            &launch_agents.join(format!("{link_prod_label}.plist")),
            &link_prod_label,
            probes.link_loaded,
        );
        let link_prod_agent = link_ownership::assess_agent(
            home,
            &link_prod_label,
            probes.link_loaded.unwrap_or(false),
        );
        link_prod.present |= link_prod_agent.present;
        link_prod.implementation = Some(link_prod_agent.implementation.as_str().to_owned());
        link_prod.owned = single_host.subsystems.link.owned;
        link_prod.device_id = link_prod_agent.workstation_id;
        link_prod.plist_generation = link_prod_agent.runtime_generation;
        link_prod.error = link_prod.error.or_else(|| {
            single_host
                .subsystems
                .link
                .reason
                .clone()
                .filter(|reason| reason.starts_with("link_plist_unreadable"))
        });

        let legacy_link_label = instance.legacy_link_label();
        let mut legacy_link = inspect_plist(
            &launch_agents.join(format!("{legacy_link_label}.plist")),
            &legacy_link_label,
            None,
        );
        let legacy_link_agent = link_ownership::assess_agent(home, &legacy_link_label, false);
        legacy_link.present |= legacy_link_agent.present;
        legacy_link.implementation = Some(legacy_link_agent.implementation.as_str().to_owned());

        let mut supervisor_plist = inspect_plist(
            &launch_agents.join(format!("{}.plist", supervisor.label)),
            &supervisor.label,
            probes.supervisor_loaded,
        );
        supervisor_plist.present |= supervisor.plist_present;
        supervisor_plist.owned = single_host.subsystems.supervisor.owned;
        supervisor_plist.error = supervisor
            .plist_error
            .clone()
            .or_else(|| supervisor.state_error.clone())
            .or(supervisor_plist.error)
            .or_else(|| supervisor.platform_unsupported_reason.clone());

        let mut inventory = PreflightInventory {
            captured_at_ms: now_ms,
            platform: std::env::consts::OS.to_owned(),
            owner_mode: single_host.owner.mode,
            server_plist,
            watchdog_plist,
            health_watchdog_plist: Some(health_watchdog_plist),
            link_prod_plist: link_prod,
            legacy_link_plist: legacy_link,
            supervisor_plist,
            broker: inspect_broker_preflight(config_dir, &single_host.broker),
            runtime_control_files: inspect_runtime_control_files(config_dir),
            generation_ledger: inspect_generation_ledger(config_dir, &service),
            tcc: single_host.tcc.clone(),
            app_bundle: inspect_app_bundle_preflight(home),
            preflight_ok: false,
            preflight_issues: Vec::new(),
        };
        inventory.preflight_issues = collect_preflight_issues(&inventory);
        inventory.preflight_ok = inventory.preflight_issues.is_empty();
        inventory
    }

    fn inspect_app_bundle_preflight(home: &Path) -> Option<AppBundlePreflightInventory> {
        #[cfg(target_os = "macos")]
        {
            use crate::local_signing_identity::app_bundle::{
                APP_BUNDLE_IDENTIFIER, APP_BUNDLE_NAME, bundle_executable_path,
                bundle_manifest_sha256, executable_sha256, validate_app_bundle_layout,
            };
            let app_path = home.join("Applications").join(APP_BUNDLE_NAME);
            let app_path_str = app_path.to_string_lossy().into_owned();
            let meta = match fs::symlink_metadata(&app_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Some(AppBundlePreflightInventory {
                        app_path: app_path_str,
                        present: false,
                        ..AppBundlePreflightInventory::default()
                    });
                }
                Err(error) => {
                    return Some(AppBundlePreflightInventory {
                        app_path: app_path_str,
                        present: true,
                        error: Some(format!("cannot inspect stable app bundle: {error}")),
                        ..AppBundlePreflightInventory::default()
                    });
                }
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Some(AppBundlePreflightInventory {
                    app_path: app_path_str,
                    present: true,
                    error: Some("stable app bundle must be a real directory".to_owned()),
                    ..AppBundlePreflightInventory::default()
                });
            }
            if let Err(error) = validate_app_bundle_layout(&app_path) {
                return Some(AppBundlePreflightInventory {
                    app_path: app_path_str,
                    present: true,
                    error: Some(error),
                    ..AppBundlePreflightInventory::default()
                });
            }
            let manifest_sha256 = match bundle_manifest_sha256(&app_path) {
                Ok(sha) => Some(sha),
                Err(error) => {
                    return Some(AppBundlePreflightInventory {
                        app_path: app_path_str,
                        present: true,
                        error: Some(error),
                        ..AppBundlePreflightInventory::default()
                    });
                }
            };
            let exec_sha = match executable_sha256(&bundle_executable_path(&app_path)) {
                Ok(sha) => Some(sha),
                Err(error) => {
                    return Some(AppBundlePreflightInventory {
                        app_path: app_path_str,
                        present: true,
                        error: Some(error),
                        ..AppBundlePreflightInventory::default()
                    });
                }
            };
            Some(AppBundlePreflightInventory {
                app_path: app_path_str,
                present: true,
                bundle_id: Some(APP_BUNDLE_IDENTIFIER.to_owned()),
                manifest_sha256,
                executable_sha256: exec_sha,
                error: None,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = home;
            None
        }
    }

    /// Read-only digest of one artifact with the byte cap enforced before
    /// reading and symlinks/non-regular files refused. `capture` keeps the bytes
    /// for callers that must also validate the payload; large artifacts stream.
    #[derive(Debug, Default)]
    struct ArtifactDigest {
        present: bool,
        sha256: Option<String>,
        bytes: Option<Vec<u8>>,
        error: Option<String>,
    }

    fn inspect_artifact(path: &Path, max_bytes: u64, capture: bool) -> ArtifactDigest {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ArtifactDigest::default();
            }
            Err(error) => {
                return artifact_error(format!("cannot inspect {}: {error}", path.display()));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return artifact_error(format!("{} must be a regular file", path.display()));
        }
        let too_large = || artifact_error(format!("{} exceeds {max_bytes} bytes", path.display()));
        if metadata.len() > max_bytes {
            return too_large();
        }
        if capture {
            let file = match File::open(path) {
                Ok(file) => file,
                Err(error) => {
                    return artifact_error(format!("cannot open {}: {error}", path.display()));
                }
            };
            return match read_capped(file, max_bytes, path) {
                Ok(bytes) => ArtifactDigest {
                    present: true,
                    sha256: Some(sha256_hex(&bytes)),
                    bytes: Some(bytes),
                    error: None,
                },
                Err(detail) => artifact_error(detail),
            };
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) => {
                return artifact_error(format!("cannot open {}: {error}", path.display()));
            }
        };
        // The cap is enforced on the stream, not on the pre-read metadata alone.
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        let mut reader = file.take(max_bytes + 1);
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    total += read as u64;
                    hasher.update(&buffer[..read]);
                }
                Err(error) => {
                    return artifact_error(format!("cannot read {}: {error}", path.display()));
                }
            }
        }
        if total > max_bytes {
            return too_large();
        }
        ArtifactDigest {
            present: true,
            sha256: Some(format!("{:x}", hasher.finalize())),
            bytes: None,
            error: None,
        }
    }

    fn artifact_error(detail: String) -> ArtifactDigest {
        ArtifactDigest {
            present: true,
            error: Some(detail),
            ..ArtifactDigest::default()
        }
    }

    /// Digest plus LaunchAgent-schema check for one plist artifact. Both use the
    /// same bounded bytes, so a recorded digest always refers to a parsed payload.
    fn inspect_plist(path: &Path, label: &str, loaded: Option<bool>) -> PlistInventory {
        let digest = inspect_artifact(path, MAX_PLIST_BYTES, true);
        let parse_error = digest.bytes.as_deref().and_then(|bytes| {
            let parsed = plist::Value::from_reader(std::io::Cursor::new(bytes));
            match parsed {
                Ok(value) if value.as_dictionary().is_some() => None,
                Ok(_) => Some("plist root is not a dictionary".to_owned()),
                Err(error) => Some(format!("cannot parse plist: {error}")),
            }
        });
        PlistInventory {
            label: label.to_owned(),
            present: digest.present,
            sha256: digest.sha256,
            loaded,
            error: digest.error.or(parse_error),
            ..PlistInventory::default()
        }
    }

    fn inspect_broker_preflight(
        config_dir: &Path,
        broker: &single_host::BrokerInventory,
    ) -> BrokerPreflightInventory {
        let binary = inspect_artifact(
            &tcc_broker::broker_path(config_dir),
            MAX_BROKER_BYTES,
            false,
        );
        let metadata = inspect_artifact(
            &tcc_broker::broker_metadata_path(config_dir),
            MAX_CONTROL_BYTES,
            true,
        );
        BrokerPreflightInventory {
            installed: broker.installed,
            binary_sha256: binary.sha256,
            metadata_present: metadata.present,
            metadata_sha256: metadata.sha256,
            revision: broker.revision,
            candidate_revision: broker.candidate_revision,
            metadata_invalid: broker.metadata_invalid.clone(),
            identity: broker.identity.clone(),
            reason: binary
                .error
                .or(metadata.error)
                .or_else(|| broker.reason.clone()),
        }
    }

    /// Digest plus the recorded control metadata for the runtime-control/status
    /// files. `active_generation` must agree with the generation ledger.
    fn inspect_runtime_control_files(config_dir: &Path) -> Vec<RuntimeControlFileInventory> {
        RUNTIME_CONTROL_FILES
            .iter()
            .map(|file_name| {
                let digest = inspect_artifact(&config_dir.join(file_name), MAX_CONTROL_BYTES, true);
                let mut entry = RuntimeControlFileInventory {
                    file_name: (*file_name).to_owned(),
                    present: digest.present,
                    sha256: digest.sha256,
                    parse_error: digest.error,
                    ..RuntimeControlFileInventory::default()
                };
                let Some(bytes) = digest.bytes else {
                    return entry;
                };
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) if value.is_object() => {
                        let field =
                            |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
                        entry.revision = value.get("revision").and_then(Value::as_u64);
                        entry.processed_revision =
                            value.get("processed_revision").and_then(Value::as_u64);
                        entry.desired_active = field("desired_active");
                        entry.active_generation = value
                            .pointer("/manager/active_generation")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        entry.outcome = field("outcome");
                    }
                    Ok(_) => entry.parse_error = Some("JSON root must be an object".to_owned()),
                    Err(error) => entry.parse_error = Some(format!("invalid JSON: {error}")),
                }
                entry
            })
            .collect()
    }

    fn inspect_generation_ledger(
        config_dir: &Path,
        service: &service_manager::ServiceArtifactSnapshot,
    ) -> GenerationLedgerInventory {
        let mut inventory = GenerationLedgerInventory {
            current_generation: service.current_generation.clone(),
            current_target_present: service.current_target_present,
            current_target_error: service.current_target_error.clone(),
            ..GenerationLedgerInventory::default()
        };
        let state_db_path = config_dir.join("state.db");
        match fs::symlink_metadata(&state_db_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                inventory.state_db_present = true;
                inventory
                    .ledger_error
                    .get_or_insert(format!("cannot inspect state.db: {error}"));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                inventory.state_db_present = true;
                inventory
                    .ledger_error
                    .get_or_insert("state.db must be a regular file".to_owned());
            }
            Ok(_) => {
                inventory.state_db_present = true;
                if let Err(error) = read_generation_ledger_db(&mut inventory, &state_db_path) {
                    inventory.ledger_error.get_or_insert(error);
                }
            }
        }
        inventory
    }

    /// Read-only ledger probe; the database is opened `SQLITE_OPEN_READ_ONLY` so
    /// inspection can never create or migrate it. SQL errors surface as errors
    /// (`optional()`, not `ok()`), never as absent rows.
    fn read_generation_ledger_db(
        inventory: &mut GenerationLedgerInventory,
        state_db_path: &Path,
    ) -> Result<(), String> {
        let conn = Connection::open_with_flags(state_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("cannot open state.db read-only: {error}"))?;
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('runtime_generations', 'service_rollbacks')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot inspect state.db schema: {error}"))?;
        if tables != 2 {
            return Err(
                "state.db is missing runtime_generations or service_rollbacks table".to_owned(),
            );
        }
        inventory.recorded_generation_count = conn
            .query_row("SELECT COUNT(*) FROM runtime_generations", [], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map_err(|error| format!("cannot count runtime_generations: {error}"))?
            .and_then(|count| u64::try_from(count).ok());
        let active: Option<(String, String)> = conn
            .query_row(
                "SELECT generation_id, sha256 FROM runtime_generations WHERE state = 'active' LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("cannot read active runtime generation: {error}"))?;
        inventory.ledger_active_generation = active.as_ref().map(|(id, _)| id.clone());
        inventory.ledger_active_sha256 = active.map(|(_, sha)| sha);
        inventory.ready_rollback_id = conn
            .query_row(
                "SELECT rollback_id FROM service_rollbacks WHERE state = 'ready' ORDER BY created_at DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| format!("cannot read ready service rollback: {error}"))?;
        Ok(())
    }

    /// Fail-closed preflight verdict. Every issue is a fixed reason code; no
    /// path, secret, or raw error text reaches the caller.
    pub(super) fn collect_preflight_issues(inventory: &PreflightInventory) -> Vec<String> {
        let mut issues = Vec::new();
        if let Some(code) = match inventory.owner_mode {
            HostOwnerMode::SeparateLaunchAgents => None,
            HostOwnerMode::SingleHost => Some("owner_mode_already_single_host"),
            HostOwnerMode::Mixed => Some("owner_mode_mixed"),
            HostOwnerMode::Absent => Some("owner_mode_absent"),
            HostOwnerMode::Unknown
            | HostOwnerMode::SeparateLinuxOwners
            | HostOwnerMode::SeparateWindowsOwners => Some("owner_mode_unknown"),
        } {
            issues.push(code.to_owned());
        }

        let server = &inventory.server_plist;
        if server.error.is_some() {
            issues.push("server_plist_unreadable".to_owned());
        } else if !server.present {
            issues.push("server_plist_missing".to_owned());
        } else if server.owned != Some(true) || server.implementation.as_deref() != Some("rust") {
            issues.push("server_plist_not_owned_by_rust".to_owned());
        } else if server
            .service_layout
            .as_deref()
            .and_then(ServiceLayout::parse)
            .is_some_and(ServiceLayout::is_single_host)
        {
            issues.push("server_plist_already_single_host".to_owned());
        }
        if inventory
            .app_bundle
            .as_ref()
            .is_some_and(|bundle| bundle.error.is_some())
        {
            issues.push("stable_app_bundle_invalid".to_owned());
        }

        for (plist, code) in [
            (&inventory.watchdog_plist, "watchdog_plist_unreadable"),
            (&inventory.link_prod_plist, "link_plist_unreadable"),
            (&inventory.legacy_link_plist, "legacy_link_plist_unreadable"),
            (&inventory.supervisor_plist, "supervisor_plist_unreadable"),
        ] {
            if plist.error.is_some() {
                issues.push(code.to_owned());
            }
        }
        if inventory
            .health_watchdog_plist
            .as_ref()
            .is_some_and(|plist| plist.error.is_some())
        {
            issues.push("health_watchdog_plist_unreadable".to_owned());
        }

        let broker = &inventory.broker;
        if broker.metadata_invalid.is_some()
            || broker
                .reason
                .as_deref()
                .is_some_and(|reason| reason != "broker_missing")
        {
            issues.push("broker_artifact_invalid".to_owned());
        }

        issues.extend(
            inventory
                .runtime_control_files
                .iter()
                .filter(|file| file.parse_error.is_some())
                .map(|file| format!("runtime_control_corrupt:{}", file.file_name)),
        );

        let ledger = &inventory.generation_ledger;
        if ledger.current_target_error.is_some() {
            issues.push("runtime_current_invalid".to_owned());
        } else if ledger.current_generation.is_none() {
            issues.push("runtime_current_missing".to_owned());
        }
        if ledger.ledger_error.is_some() {
            issues.push("generation_ledger_unreadable".to_owned());
        }
        if let (Some(current), Some(ledger_active)) = (
            ledger.current_generation.as_deref(),
            ledger.ledger_active_generation.as_deref(),
        ) && current != ledger_active
        {
            issues.push("generation_ledger_mismatch".to_owned());
        }
        issues
    }
}

/// Durable journal write side: `open`/`begin`/`complete`/`fail`/abort transitions.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) mod executor {
    use super::*;

    fn verify_lease(lease: &ServiceMutationLease, config_dir: &Path) -> Result<(), String> {
        let target = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        if target != lease.config_dir() {
            return Err("migration mutation lease does not match target config_dir".to_owned());
        }
        Ok(())
    }

    /// Plan a new migration journal from a clean and passing preflight inventory.
    pub(crate) fn open_planned(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        target_generation: &str,
        inventory: &preflight::PreflightInventory,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        verify_lease(lease, config_dir)?;
        if !single_host::is_valid_managed_generation(target_generation) {
            return Err(format!(
                "target_generation '{target_generation}' is not a valid managed rust-* generation id"
            ));
        }
        if !inventory.preflight_ok {
            return Err(format!(
                "preflight inventory has blocking issues: {}",
                inventory.preflight_issues.join("; ")
            ));
        }
        let previous_generation = inventory
            .generation_ledger
            .current_generation
            .as_deref()
            .filter(|gen_id| single_host::is_valid_managed_generation(gen_id))
            .ok_or_else(|| {
                "preflight inventory does not record a valid managed previous_generation".to_owned()
            })?
            .to_owned();

        open(
            config_dir,
            lease,
            target_generation,
            RollbackMarkers {
                previous_generation,
                previous_owner_mode: inventory.owner_mode,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: inventory.broker.revision,
                reauthorization_may_be_required: true,
                legacy_four_process_restore_allowed: true,
            },
            Some(inventory),
            now_ms,
            HostOwnerMode::SingleHost,
        )
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn open_linux(
        lease: &ServiceMutationLease,
        target_generation: &str,
        previous_generation: String,
        previous_owner_mode: HostOwnerMode,
    ) -> Result<PersistedMigrationJournal, String> {
        open(
            lease.config_dir(),
            lease,
            target_generation,
            RollbackMarkers {
                previous_generation,
                previous_owner_mode,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: None,
                reauthorization_may_be_required: false,
                legacy_four_process_restore_allowed: true,
            },
            None,
            crate::tcc_auth::unix_now_ms(),
            if previous_owner_mode == HostOwnerMode::SingleHost {
                HostOwnerMode::SeparateLinuxOwners
            } else {
                HostOwnerMode::SingleHost
            },
        )
    }

    /// Open the explicit macOS post-commit reverse transaction. The forward
    /// journal is kept as history; this is a new journal whose rollback target
    /// is the current single-host generation.
    #[cfg(target_os = "macos")]
    pub(crate) fn open_macos_reverse(
        lease: &ServiceMutationLease,
        target_generation: &str,
        current_host_generation: String,
    ) -> Result<PersistedMigrationJournal, String> {
        open(
            lease.config_dir(),
            lease,
            target_generation,
            RollbackMarkers {
                previous_generation: current_host_generation,
                previous_owner_mode: HostOwnerMode::SingleHost,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: None,
                reauthorization_may_be_required: true,
                legacy_four_process_restore_allowed: true,
            },
            None,
            crate::tcc_auth::unix_now_ms(),
            HostOwnerMode::SeparateLaunchAgents,
        )
    }

    /// Plan a Windows owner-mode transaction. `to_mode` is the other side of the
    /// single-host/separate-owners pair, mirroring `open_linux`.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn open_windows(
        lease: &ServiceMutationLease,
        target_generation: &str,
        previous_generation: String,
        previous_owner_mode: HostOwnerMode,
    ) -> Result<PersistedMigrationJournal, String> {
        open(
            lease.config_dir(),
            lease,
            target_generation,
            RollbackMarkers {
                previous_generation,
                previous_owner_mode,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: None,
                reauthorization_may_be_required: false,
                legacy_four_process_restore_allowed: true,
            },
            None,
            crate::tcc_auth::unix_now_ms(),
            if previous_owner_mode == HostOwnerMode::SingleHost {
                HostOwnerMode::SeparateWindowsOwners
            } else {
                HostOwnerMode::SingleHost
            },
        )
    }

    fn open(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        target_generation: &str,
        rollback: RollbackMarkers,
        inventory: Option<&preflight::PreflightInventory>,
        now_ms: u64,
        to_mode: HostOwnerMode,
    ) -> Result<PersistedMigrationJournal, String> {
        verify_lease(lease, config_dir)?;
        let existing = inspect_resume_state(config_dir);
        let existing_id = existing
            .journal
            .as_ref()
            .map(|persisted| persisted.journal.migration_id.as_str())
            .unwrap_or("unknown");
        match &existing.outcome {
            ResumeOutcome::None | ResumeOutcome::RolledBack => {}
            ResumeOutcome::Blocked { reason, detail, .. } => {
                return Err(format!(
                    "cannot open new migration journal while existing state is blocked ({reason}): {detail}"
                ));
            }
            ResumeOutcome::AlreadyCommitted if inventory.is_none() => {}
            ResumeOutcome::AlreadyCommitted => {
                return Err(format!("migration '{existing_id}' is already committed"));
            }
            _ => {
                return Err(format!(
                    "active migration journal '{existing_id}' already exists; resume or roll it back before opening another"
                ));
            }
        }

        let migration_id = generate_migration_id(now_ms)?;
        let journal = MigrationJournal {
            schema_version: MIGRATION_JOURNAL_SCHEMA_VERSION,
            migration_id: migration_id.clone(),
            from_mode: rollback.previous_owner_mode,
            to_mode,
            target_generation: target_generation.to_owned(),
            state: MigrationJournalState::Planned,
            cutover_committed: false,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            steps: CANONICAL_STEPS
                .iter()
                .map(|step| MigrationStepRecord {
                    step: *step,
                    status: MigrationStepStatus::Pending,
                    started_at_ms: None,
                    completed_at_ms: None,
                    detail: None,
                    rollback_checkpoint: None,
                })
                .collect(),
            rollback,
        };
        journal.validate().map_err(|errors| {
            format!("invalid planned migration journal: {}", errors.join("; "))
        })?;

        let persisted = PersistedMigrationJournal {
            journal,
            preflight_inventory: inventory.cloned(),
            split_link_stop_proof: None,
            app_bundle: None,
        };
        let journal_file = journal_filename(&migration_id);
        write_persisted_journal(
            config_dir,
            &config_dir.join(MIGRATION_DIR_NAME).join(&journal_file),
            &persisted,
        )?;
        // The journal body is durable before the pointer can reference it, so a
        // crash between the two writes leaves an orphan (detected as blocked)
        // rather than a pointer to a missing journal.
        let pointer = ActiveJournalPointer {
            schema_version: ACTIVE_JOURNAL_SCHEMA_VERSION,
            migration_id,
            journal_file,
        };
        let pointer_bytes = serde_json::to_vec_pretty(&pointer)
            .map_err(|error| format!("cannot encode active migration pointer: {error}"))?;
        write_journal_bytes(
            config_dir,
            &config_dir
                .join(MIGRATION_DIR_NAME)
                .join(ACTIVE_JOURNAL_FILE),
            &pointer_bytes,
        )?;
        Ok(persisted)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn linux_abort_state(
        lease: &ServiceMutationLease,
        migration_id: &str,
        finished: bool,
    ) -> Result<(), String> {
        mutate_journal(
            lease.config_dir(),
            lease,
            migration_id,
            crate::tcc_auth::unix_now_ms(),
            |persisted| {
                let journal = &mut persisted.journal;
                if journal.cutover_committed || persisted.preflight_inventory.is_some() {
                    return Err("only an uncommitted Linux migration can be aborted".into());
                }
                journal.state = if finished {
                    MigrationJournalState::RolledBack
                } else {
                    MigrationJournalState::RollingBack
                };
                Ok(())
            },
        )
        .map(|_| ())
    }

    fn latest_committed_journal_matching(
        config_dir: &Path,
        include: impl Fn(&MigrationJournal) -> bool,
    ) -> Result<Option<PersistedMigrationJournal>, String> {
        let directory = config_dir.join(MIGRATION_DIR_NAME);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let mut latest = None::<PersistedMigrationJournal>;
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(JOURNAL_FILE_PREFIX) || !name.ends_with(JOURNAL_FILE_SUFFIX) {
                continue;
            }
            let bytes = read_regular_bounded(&entry.path(), MAX_JOURNAL_BYTES)?
                .ok_or("migration journal disappeared during inventory")?;
            let persisted = PersistedMigrationJournal::parse_and_validate(&bytes)?;
            if persisted.journal.state == MigrationJournalState::Committed
                && include(&persisted.journal)
                && latest.as_ref().is_none_or(|previous| {
                    persisted.journal.updated_at_ms > previous.journal.updated_at_ms
                })
            {
                latest = Some(persisted);
            }
        }
        Ok(latest)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn latest_linux_cutover(
        config_dir: &Path,
    ) -> Result<Option<MigrationJournal>, String> {
        latest_committed_journal_matching(config_dir, |journal| {
            journal.from_mode == HostOwnerMode::SeparateLinuxOwners
                || journal.to_mode == HostOwnerMode::SeparateLinuxOwners
        })
        .map(|latest| latest.map(|persisted| persisted.journal))
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn latest_windows_cutover(
        config_dir: &Path,
    ) -> Result<Option<MigrationJournal>, String> {
        latest_committed_journal_matching(config_dir, |journal| {
            journal.from_mode == HostOwnerMode::SeparateWindowsOwners
                || journal.to_mode == HostOwnerMode::SeparateWindowsOwners
        })
        .map(|latest| latest.map(|persisted| persisted.journal))
    }

    /// Latest committed macOS split→single journal, including its preflight
    /// inventory. Reverse migrations are intentionally not reinterpreted as
    /// forward evidence even though they share the same journal schema.
    #[cfg(target_os = "macos")]
    pub(crate) fn latest_macos_forward_cutover(
        config_dir: &Path,
    ) -> Result<Option<PersistedMigrationJournal>, String> {
        latest_committed_journal_matching(config_dir, |journal| {
            journal.from_mode == HostOwnerMode::SeparateLaunchAgents
                && journal.to_mode == HostOwnerMode::SingleHost
        })
    }

    /// Mark one pending step in progress. Ordering, single-active-step, and the
    /// TCC prerequisite are enforced by [`MigrationJournal::validate`] on the
    /// mutated journal before anything is written.
    pub(crate) fn begin_step(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        step: MigrationStepKind,
        rollback_checkpoint: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            let resuming_tcc = journal.state == MigrationJournalState::AwaitingTccAuthorization
                && step == MigrationStepKind::VerifyTccAuthorization;
            if !matches!(
                journal.state,
                MigrationJournalState::Planned | MigrationJournalState::InProgress
            ) && !resuming_tcc
            {
                return Err(format!(
                    "cannot begin step {step:?} when journal state is {:?}",
                    journal.state
                ));
            }
            let target_idx = step_index(&journal.steps, step)?;
            if journal.steps[target_idx].status != MigrationStepStatus::Pending {
                return Err(format!(
                    "step {step:?} is {:?}, expected pending",
                    journal.steps[target_idx].status
                ));
            }
            let record = &mut journal.steps[target_idx];
            record.status = MigrationStepStatus::InProgress;
            record.started_at_ms = Some(now_ms);
            record.completed_at_ms = None;
            if rollback_checkpoint.is_some() {
                record.rollback_checkpoint = rollback_checkpoint;
            }
            journal.state = MigrationJournalState::InProgress;
            Ok(())
        })
    }

    /// Complete the in-progress step. Completing `verify_post_cutover` commits
    /// the migration and withdraws the legacy 4-process restore permission.
    pub(crate) fn complete_step(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        step: MigrationStepKind,
        detail: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.state != MigrationJournalState::InProgress {
                return Err(format!(
                    "cannot complete step {step:?} when journal state is {:?}",
                    journal.state
                ));
            }
            let target_idx = step_index(&journal.steps, step)?;
            let record = &mut journal.steps[target_idx];
            if record.status != MigrationStepStatus::InProgress {
                return Err(format!(
                    "cannot complete step {step:?}: status is {:?}, expected in_progress",
                    record.status
                ));
            }
            let completed_at = now_ms.max(record.started_at_ms.unwrap_or(now_ms));
            record.status = MigrationStepStatus::Completed;
            record.completed_at_ms = Some(completed_at);
            if detail.is_some() {
                record.detail = detail;
            }
            if step == MigrationStepKind::VerifyPostCutover {
                journal.cutover_committed = true;
                journal.rollback.legacy_four_process_restore_allowed = false;
                journal.state = MigrationJournalState::Committed;
            }
            Ok(())
        })
    }

    /// Fail a pending or in-progress step; the journal then requires resolution.
    pub(crate) fn fail_step(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        step: MigrationStepKind,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed
                || matches!(
                    journal.state,
                    MigrationJournalState::Committed | MigrationJournalState::RolledBack
                )
            {
                return Err(format!(
                    "cannot mark step {step:?} failed when journal is {:?} (cutover_committed={})",
                    journal.state, journal.cutover_committed
                ));
            }
            let target_idx = step_index(&journal.steps, step)?;
            let record = &mut journal.steps[target_idx];
            if !matches!(
                record.status,
                MigrationStepStatus::Pending | MigrationStepStatus::InProgress
            ) {
                return Err(format!(
                    "cannot fail step {step:?} from status {:?}",
                    record.status
                ));
            }
            record.status = MigrationStepStatus::Failed;
            record.completed_at_ms = None;
            record.detail = Some(detail);
            journal.state = MigrationJournalState::Failed;
            Ok(())
        })
    }

    /// Record durable backup paths inside `journal.rollback` before cutover.
    #[cfg(target_os = "macos")]
    pub(crate) fn record_rollback_backups(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        server_backup: Option<String>,
        link_backup: Option<String>,
        supervisor_backup: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed || journal.state == MigrationJournalState::Committed {
                return Err("cannot update rollback backups after commit".to_owned());
            }
            if server_backup.is_some() {
                journal.rollback.previous_server_plist_backup = server_backup;
            }
            if link_backup.is_some() {
                journal.rollback.previous_link_plist_backup = link_backup;
            }
            if supervisor_backup.is_some() {
                journal.rollback.previous_supervisor_plist_backup = supervisor_backup;
            }
            Ok(())
        })
    }

    /// Pause migration before cutover when TCC authorization has not yet been verified.
    #[cfg(target_os = "macos")]
    pub(crate) fn pause_for_tcc(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed || journal.state == MigrationJournalState::Committed {
                return Err("cannot pause committed migration for TCC".to_owned());
            }
            let cutover_idx = step_index(&journal.steps, MigrationStepKind::CutoverServices)?;
            if journal.steps[cutover_idx].status != MigrationStepStatus::Pending {
                return Err("cannot pause for TCC once cutover_services has started".to_owned());
            }
            let tcc_idx = step_index(&journal.steps, MigrationStepKind::VerifyTccAuthorization)?;
            if journal.steps[tcc_idx].status != MigrationStepStatus::Pending {
                return Err("verify_tcc_authorization must be pending to pause".to_owned());
            }
            journal.steps[tcc_idx].detail = Some(detail);
            journal.state = MigrationJournalState::AwaitingTccAuthorization;
            Ok(())
        })
    }

    /// Persist the captured old-Link exit proof before starting the single host.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn record_split_link_stop_proof(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        proof: crate::link::handover::SplitLinkStopProof,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed || journal.state != MigrationJournalState::InProgress {
                return Err(
                    "split_link_stop_proof can only be recorded while migration is in_progress before commit"
                        .to_owned(),
                );
            }
            let cutover_idx = step_index(&journal.steps, MigrationStepKind::CutoverServices)?;
            if journal.steps[cutover_idx].status != MigrationStepStatus::InProgress {
                return Err(
                    "split_link_stop_proof requires cutover_services to be in_progress".to_owned(),
                );
            }
            persisted.split_link_stop_proof = Some(proof);
            Ok(())
        })
    }

    /// Record or advance app-bundle cutover metadata before commit.
    #[cfg(target_os = "macos")]
    pub(crate) fn update_app_bundle_state(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        app_bundle: AppBundleJournalState,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &persisted.journal;
            if journal.cutover_committed || journal.state == MigrationJournalState::Committed {
                return Err("cannot update app bundle state after commit".to_owned());
            }
            persisted.app_bundle = Some(app_bundle);
            Ok(())
        })
    }

    /// Record a verified `SplitLinkStopProof` during a Windows reverse
    /// migration abort (`RollingBack`) so single-host Link stays admitted.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn record_reverse_abort_split_link_stop_proof(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        proof: crate::link::handover::SplitLinkStopProof,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        if !proof.pid_exited {
            return Err("reverse abort split_link_stop_proof requires pid_exited=true".to_owned());
        }
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.from_mode != HostOwnerMode::SingleHost
                || journal.to_mode != HostOwnerMode::SeparateWindowsOwners
            {
                return Err(
                    "record_reverse_abort_split_link_stop_proof only applies to Windows reverse migrations"
                        .to_owned(),
                );
            }
            if journal.cutover_committed || journal.state != MigrationJournalState::RollingBack {
                return Err(
                    "reverse abort split_link_stop_proof requires an uncommitted rolling_back journal"
                        .to_owned(),
                );
            }
            persisted.split_link_stop_proof = Some(proof);
            Ok(())
        })
    }

    /// Mark an aborted Windows reverse migration `rolled_back` while
    /// preserving its verified `SplitLinkStopProof`.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn complete_reverse_pre_commit_abort(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.from_mode != HostOwnerMode::SingleHost
                || journal.to_mode != HostOwnerMode::SeparateWindowsOwners
            {
                return Err(
                    "complete_reverse_pre_commit_abort only applies to Windows reverse migrations"
                        .to_owned(),
                );
            }
            if journal.cutover_committed
                || !journal.rollback.legacy_four_process_restore_allowed
                || journal.state != MigrationJournalState::RollingBack
            {
                return Err(
                    "complete_reverse_pre_commit_abort requires an uncommitted rolling_back journal"
                        .to_owned(),
                );
            }
            if !persisted
                .split_link_stop_proof
                .as_ref()
                .is_some_and(|proof| proof.pid_exited)
            {
                return Err(
                    "complete_reverse_pre_commit_abort requires a verified split_link_stop_proof"
                        .to_owned(),
                );
            }
            for record in &mut journal.steps {
                if matches!(
                    record.status,
                    MigrationStepStatus::InProgress | MigrationStepStatus::Failed
                ) {
                    record.status = MigrationStepStatus::RolledBack;
                    record.completed_at_ms = None;
                    record.detail = Some(detail.clone());
                }
            }
            journal.state = MigrationJournalState::RolledBack;
            Ok(())
        })
    }

    /// Transition an uncommitted migration into `rolling_back`. Hard-refuses
    /// any journal whose cutover has committed.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn begin_pre_commit_abort(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed
                || !journal.rollback.legacy_four_process_restore_allowed
                || journal.state == MigrationJournalState::Committed
            {
                return Err(
                    "migration is already committed; automatic four-process restore is forbidden"
                        .to_owned(),
                );
            }
            for record in &mut journal.steps {
                if record.status == MigrationStepStatus::InProgress {
                    record.status = MigrationStepStatus::Failed;
                    record.completed_at_ms = None;
                    record.detail = Some(detail.clone());
                }
            }
            persisted.split_link_stop_proof = None;
            journal.state = MigrationJournalState::RollingBack;
            Ok(())
        })
    }

    /// Mark an aborted pre-commit migration `rolled_back` after the prior
    /// topology has been restored.
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn complete_pre_commit_abort(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        mutate_journal(config_dir, lease, migration_id, now_ms, |persisted| {
            let journal = &mut persisted.journal;
            if journal.cutover_committed
                || !journal.rollback.legacy_four_process_restore_allowed
                || journal.state != MigrationJournalState::RollingBack
            {
                return Err(
                    "complete_pre_commit_abort requires an uncommitted rolling_back journal"
                        .to_owned(),
                );
            }
            for record in &mut journal.steps {
                if matches!(
                    record.status,
                    MigrationStepStatus::InProgress | MigrationStepStatus::Failed
                ) {
                    record.status = MigrationStepStatus::RolledBack;
                    record.completed_at_ms = None;
                    record.detail = Some(detail.clone());
                }
            }
            persisted.split_link_stop_proof = None;
            journal.state = MigrationJournalState::RolledBack;
            Ok(())
        })
    }

    /// Verify the lease, load the active journal, apply one transition, validate
    /// it, and persist it. Every write-side transition goes through this path so
    /// the lease check, `updated_at_ms` stamp, and validation cannot drift apart.
    fn mutate_journal(
        config_dir: &Path,
        lease: &ServiceMutationLease,
        migration_id: &str,
        now_ms: u64,
        mutate: impl FnOnce(&mut PersistedMigrationJournal) -> Result<(), String>,
    ) -> Result<PersistedMigrationJournal, String> {
        verify_lease(lease, config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;
        mutate(&mut persisted)?;
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);
        persisted.journal.validate().map_err(|errors| {
            format!(
                "invalid migration journal transition: {}",
                errors.join("; ")
            )
        })?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }

    fn step_index(steps: &[MigrationStepRecord], step: MigrationStepKind) -> Result<usize, String> {
        steps
            .iter()
            .position(|record| record.step == step)
            .ok_or_else(|| format!("migration journal is missing step {step:?}"))
    }

    pub(super) fn load_active_journal_for_mutation(
        config_dir: &Path,
        migration_id: &str,
    ) -> Result<(PathBuf, PersistedMigrationJournal), String> {
        if !single_host::is_safe_identifier(migration_id) {
            return Err("invalid migration_id".to_owned());
        }
        let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
        match load_active_journal(&migration_dir) {
            Ok(ActiveJournalLoad::Journal(persisted))
                if persisted.journal.migration_id == migration_id =>
            {
                Ok((
                    migration_dir.join(journal_filename(migration_id)),
                    *persisted,
                ))
            }
            Ok(ActiveJournalLoad::Journal(_)) => {
                Err("active-journal.json does not match requested migration_id".to_owned())
            }
            Ok(_) => Err("active-journal.json is missing".to_owned()),
            Err(error) => Err(format!("{}: {}", error.reason, error.detail)),
        }
    }

    pub(super) fn write_persisted_journal(
        config_dir: &Path,
        path: &Path,
        persisted: &PersistedMigrationJournal,
    ) -> Result<(), String> {
        let mut bytes = serde_json::to_vec_pretty(persisted)
            .map_err(|error| format!("cannot encode migration journal: {error}"))?;
        bytes.push(b'\n');
        write_journal_bytes(config_dir, path, &bytes)
    }

    /// Fsynced write of one journal artifact inside `<config_dir>/migration/`.
    /// The directory is created mode `0o700` on first use, and its parent is
    /// synced so the new directory entry is durable before the pointer lands.
    fn write_journal_bytes(config_dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
        service_manager::ensure_secure_dir(config_dir)?;
        let parent = path
            .parent()
            .ok_or_else(|| "migration artifact path must have a parent directory".to_owned())?;
        let parent_existed = parent.exists();
        service_manager::ensure_secure_dir(parent)?;
        if !parent_existed {
            service_manager::sync_dir(config_dir)?;
        }
        service_manager::atomic_write_fsynced(path, bytes, JOURNAL_FILE_MODE)
    }

    pub(super) fn generate_migration_id(now_ms: u64) -> Result<String, String> {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random)
            .map_err(|error| format!("cannot generate random migration id: {error}"))?;
        let id = format!(
            "mig-{now_ms}-{}-{}",
            std::process::id(),
            &sha256_hex(&random)[..12]
        );
        if !single_host::is_safe_identifier(&id) {
            return Err("generated migration id failed safety validation".to_owned());
        }
        Ok(id)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::macos_permissions::{PermissionReport, PermissionState};
    #[cfg(target_os = "macos")]
    use crate::macos_privacy::DocumentsPermission;
    use crate::single_host::{SingleHostLiveProbes, TccAuthorizationState};
    #[cfg(target_os = "macos")]
    use crate::state_store::{ServiceRollbackRecord, StateStore};
    #[cfg(target_os = "macos")]
    use plist::{Dictionary, Value as PlistValue};
    #[cfg(target_os = "macos")]
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "macos")]
    fn write_plist(path: &Path, dict: Dictionary) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut bytes = Vec::new();
        PlistValue::Dictionary(dict)
            .to_writer_xml(&mut bytes)
            .unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn rust_plist(label: &str, sha256_seed: &str) -> preflight::PlistInventory {
        preflight::PlistInventory {
            label: label.to_owned(),
            present: true,
            sha256: Some(sha256_seed.repeat(32)),
            loaded: Some(true),
            implementation: Some("rust".to_owned()),
            owned: Some(true),
            ..preflight::PlistInventory::default()
        }
    }

    pub(crate) fn synthetic_valid_inventory(
        previous_generation: &str,
    ) -> preflight::PreflightInventory {
        preflight::PreflightInventory {
            captured_at_ms: 1_700_000_000_000,
            platform: std::env::consts::OS.to_owned(),
            owner_mode: HostOwnerMode::SeparateLaunchAgents,
            server_plist: preflight::PlistInventory {
                plist_generation: Some(previous_generation.to_owned()),
                ..rust_plist(crate::instance::DEFAULT_SERVICE_LABEL, "aa")
            },
            watchdog_plist: preflight::PlistInventory {
                label: "dev.herdr-mcp.watchdog".to_owned(),
                loaded: Some(false),
                ..preflight::PlistInventory::default()
            },
            health_watchdog_plist: None,
            link_prod_plist: preflight::PlistInventory {
                device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
                plist_generation: Some(previous_generation.to_owned()),
                ..rust_plist(LINK_PROD_LABEL, "bb")
            },
            legacy_link_plist: preflight::PlistInventory::default(),
            supervisor_plist: rust_plist(herdr_supervisor::LABEL, "cc"),
            broker: preflight::BrokerPreflightInventory {
                installed: true,
                binary_sha256: Some("dd".repeat(32)),
                metadata_present: true,
                metadata_sha256: Some("ee".repeat(32)),
                revision: Some(tcc_broker::BROKER_COMPAT_REVISION),
                candidate_revision: tcc_broker::BROKER_COMPAT_REVISION,
                metadata_invalid: None,
                identity: None,
                reason: None,
            },
            runtime_control_files: Vec::new(),
            generation_ledger: preflight::GenerationLedgerInventory {
                current_generation: Some(previous_generation.to_owned()),
                current_target_present: true,
                ..preflight::GenerationLedgerInventory::default()
            },
            tcc: TccInventory {
                authorization_state: TccAuthorizationState::Granted,
                ready: true,
                authorization_required: false,
                code_identity: None,
                runtime_code_identity: None,
                code_identity_reason: None,
                scope: None,
                probe: Some("ok".to_owned()),
                probed_at_ms: Some(1_700_000_000_000),
                reason: None,
                next_action: None,
                next_step: None,
            },
            app_bundle: None,
            preflight_ok: true,
            preflight_issues: Vec::new(),
        }
    }

    /// Classification assertions read the compact outcome (status + step detail).
    fn assert_resume(state: &ResumeState, expected: ResumeOutcome) {
        assert_eq!(state.outcome, expected);
    }

    /// Rewrite the active journal with an arbitrary persisted state so read-side
    /// classification of states the write side no longer produces stays covered.
    #[cfg(unix)]
    fn rewrite_active_journal(
        config_dir: &Path,
        migration_id: &str,
        mutate: impl FnOnce(&mut MigrationJournal),
    ) {
        let (path, mut persisted) =
            executor::load_active_journal_for_mutation(config_dir, migration_id).unwrap();
        mutate(&mut persisted.journal);
        executor::write_persisted_journal(config_dir, &path, &persisted).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn preflight_inventory_and_planned_journal_capture_complete_split_layout_without_secrets() {
        let root = unique_temp_dir("herdr-p14b-main");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let launch_agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();

        let previous_generation = "rust-0123456789abcdef";
        let target_generation = "rust-fedcba9876543210";
        let gen_dir = config_dir
            .join("runtime/generations")
            .join(previous_generation);
        fs::create_dir_all(&gen_dir).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let gen_binary = gen_dir.join("herdr-mcp");
        fs::copy(&current_exe, &gen_binary).unwrap();
        symlink(
            PathBuf::from("generations").join(previous_generation),
            config_dir.join("runtime/current"),
        )
        .unwrap();
        let current_binary = config_dir.join("runtime/current/herdr-mcp");

        let sentinel_secret = "secret-runtime-token-must-not-appear-in-preflight";
        let mut server_env = Dictionary::new();
        server_env.insert(
            "HERDR_MCP_SERVICE_IMPL".into(),
            PlistValue::String("rust-v1".into()),
        );
        server_env.insert(
            "HERDR_MCP_RUNTIME_GENERATION".into(),
            PlistValue::String(previous_generation.into()),
        );
        server_env.insert(
            "HERDR_MCP_TCC_BROKER".into(),
            PlistValue::String("1".into()),
        );
        server_env.insert(
            "HERDR_MCP_TOKEN".into(),
            PlistValue::String(sentinel_secret.into()),
        );
        let mut server_plist = Dictionary::new();
        server_plist.insert(
            "Label".into(),
            PlistValue::String(crate::instance::DEFAULT_SERVICE_LABEL.into()),
        );
        server_plist.insert(
            "ProgramArguments".into(),
            PlistValue::Array(vec![
                PlistValue::String(current_binary.to_string_lossy().into_owned()),
                PlistValue::String("candidate".into()),
            ]),
        );
        server_plist.insert(
            "EnvironmentVariables".into(),
            PlistValue::Dictionary(server_env),
        );
        write_plist(
            &launch_agents.join(format!("{}.plist", crate::instance::DEFAULT_SERVICE_LABEL)),
            server_plist,
        );

        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut link_env = Dictionary::new();
        link_env.insert(
            "HERDR_WORKSTATION_ID".into(),
            PlistValue::String(device_id.into()),
        );
        link_env.insert(
            "HERDR_RUNTIME_GENERATION".into(),
            PlistValue::String(previous_generation.into()),
        );
        let mut link_plist = Dictionary::new();
        link_plist.insert("Label".into(), PlistValue::String(LINK_PROD_LABEL.into()));
        link_plist.insert(
            "ProgramArguments".into(),
            PlistValue::Array(vec![
                PlistValue::String(current_binary.to_string_lossy().into_owned()),
                PlistValue::String("link".into()),
                PlistValue::String("run".into()),
            ]),
        );
        link_plist.insert(
            "EnvironmentVariables".into(),
            PlistValue::Dictionary(link_env),
        );
        write_plist(
            &launch_agents.join(format!("{LINK_PROD_LABEL}.plist")),
            link_plist,
        );

        fs::write(
            config_dir.join("runtime-control-prod.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "revision": 7,
                "desired_active": previous_generation,
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            config_dir.join("runtime-status-prod.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "processed_revision": 7,
                "desired_active": previous_generation,
                "outcome": "validated",
                "manager": { "active_generation": previous_generation }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut sup_env = Dictionary::new();
        sup_env.insert(
            "HERDR_MCP_CONFIG_DIR".into(),
            PlistValue::String(config_dir.to_string_lossy().into_owned()),
        );
        let mut sup_plist = Dictionary::new();
        sup_plist.insert(
            "Label".into(),
            PlistValue::String(herdr_supervisor::LABEL.into()),
        );
        sup_plist.insert(
            "ProgramArguments".into(),
            PlistValue::Array(vec![
                PlistValue::String(current_binary.to_string_lossy().into_owned()),
                PlistValue::String("herdr-supervisor".into()),
                PlistValue::String("run".into()),
            ]),
        );
        sup_plist.insert(
            "EnvironmentVariables".into(),
            PlistValue::Dictionary(sup_env),
        );
        write_plist(
            &launch_agents.join(format!("{}.plist", herdr_supervisor::LABEL)),
            sup_plist,
        );
        fs::write(
            config_dir.join("herdr-supervisor-state.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "desired_running": true,
                "health_state": "healthy",
                "last_reason": null,
                "failure_streak": 0,
                "attempts_total": 1,
                "last_transition_at_ms": 1_700_000_000_000u64,
                "last_attempt_at_ms": 1_700_000_000_000u64,
                "next_attempt_at_ms": null,
                "owned_pid": std::process::id(),
            }))
            .unwrap(),
        )
        .unwrap();

        let broker_path = tcc_broker::broker_path(&config_dir);
        fs::create_dir_all(broker_path.parent().unwrap()).unwrap();
        fs::copy(&current_exe, &broker_path).unwrap();
        fs::write(
            tcc_broker::broker_metadata_path(&config_dir),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "compat_revision": tcc_broker::BROKER_COMPAT_REVISION,
                "preferred_signing_identifier": tcc_broker::BROKER_SIGNING_IDENTIFIER,
            }))
            .unwrap(),
        )
        .unwrap();

        let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                previous_generation,
                &gen_binary.to_string_lossy(),
                &"ab".repeat(32),
                "test",
                1_700_000_000_000,
            )
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-p14b-001".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: previous_generation.to_owned(),
                server_plist_backup: None,
                watchdog_plist_backup: None,
                previous_current_target: None,
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 1_700_000_000_000,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback(
                previous_generation,
                Some("rb-p14b-001"),
                1_700_000_000_001,
            )
            .unwrap();
        drop(store);

        let mut cfg = Config::default();
        cfg.set_edge_device_id(device_id).unwrap();
        let permission_ok = Ok(PermissionReport {
            state: PermissionState::Granted,
            broker_installed: true,
            broker_path: broker_path.clone(),
            broker_update_available: false,
            probe: "ok",
            hint: "protected path readable".to_owned(),
        });
        let docs_ok = DocumentsPermission::Available;
        let probes = SingleHostLiveProbes {
            mcp_loaded: Some(true),
            mcp_running: Some(true),
            link_loaded: Some(true),
            link_running: None,
            supervisor_loaded: Some(true),
            supervisor_running: None,
            permission_report: Some(&permission_ok),
            documents_permission: Some(&docs_ok),
            runtime_tcc_auth: None,
            live_single_host: None,
        };

        let inventory = preflight::capture_preflight_inventory(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            Some(&cfg),
            &probes,
            Some(false),
            1_700_000_001_000,
        );
        assert!(
            inventory.preflight_ok,
            "issues: {:?}",
            inventory.preflight_issues
        );
        assert_eq!(inventory.owner_mode, HostOwnerMode::SeparateLaunchAgents);
        assert!(inventory.server_plist.sha256.is_some());
        assert!(inventory.link_prod_plist.sha256.is_some());
        assert!(inventory.supervisor_plist.sha256.is_some());
        assert!(inventory.broker.binary_sha256.is_some());
        assert!(inventory.broker.metadata_sha256.is_some());
        assert_eq!(
            inventory
                .generation_ledger
                .ledger_active_generation
                .as_deref(),
            Some(previous_generation)
        );
        assert_eq!(
            inventory.generation_ledger.ready_rollback_id.as_deref(),
            Some("rb-p14b-001")
        );
        assert!(
            inventory
                .runtime_control_files
                .iter()
                .any(|f| f.file_name == "runtime-status-prod.json"
                    && f.active_generation.as_deref() == Some(previous_generation))
        );

        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();
        let id_a = executor::generate_migration_id(1_700_000_001_000).unwrap();
        let id_b = executor::generate_migration_id(1_700_000_001_000).unwrap();
        assert_ne!(id_a, id_b);

        let persisted = executor::open_planned(
            &config_dir,
            &lease,
            target_generation,
            &inventory,
            1_700_000_001_500,
        )
        .unwrap();
        let serialized = serde_json::to_string(&persisted).unwrap();
        assert!(!serialized.contains(sentinel_secret));

        let round_tripped =
            PersistedMigrationJournal::parse_and_validate(serialized.as_bytes()).unwrap();
        assert_eq!(round_tripped, persisted);

        // Opening a second planned journal while one is active must fail closed.
        let dup_err = executor::open_planned(
            &config_dir,
            &lease,
            target_generation,
            &inventory,
            1_700_000_002_000,
        )
        .unwrap_err();
        assert!(dup_err.contains("already exists"));

        let doctor_state = single_host::collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            Some(&cfg),
            &probes,
        );
        assert_eq!(doctor_state.migration_journal.status, "observed");
        assert_eq!(
            doctor_state.migration_journal.migration_id.as_deref(),
            Some(persisted.journal.migration_id.as_str())
        );
        assert_eq!(
            doctor_state.migration_journal.resume_status,
            Some("resumable")
        );
        assert_eq!(
            doctor_state.migration_journal.next_step,
            Some(MigrationStepKind::Inventory)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_inventory_and_journal_fail_closed_on_corrupt_and_missing_artifacts() {
        let root = unique_temp_dir("herdr-p14b-corrupt");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let launch_agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&launch_agents).unwrap();

        // Missing migration/ and state.db: doctor must report absent without creating files.
        let summary_absent = probe_doctor_summary(&config_dir);
        assert_eq!(summary_absent.status, "absent");
        assert!(!config_dir.join(MIGRATION_DIR_NAME).exists());
        assert!(!config_dir.join("state.db").exists());

        // Corrupt runtime-control and corrupt state.db + missing runtime/current/plists.
        fs::write(config_dir.join("runtime-control-prod.json"), b"{bad json").unwrap();
        fs::write(config_dir.join("state.db"), b"not sqlite").unwrap();
        let inventory = preflight::capture_preflight_inventory(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            None,
            &SingleHostLiveProbes::default(),
            None,
            1_700_000_000_000,
        );
        assert!(!inventory.preflight_ok);
        assert!(
            inventory
                .preflight_issues
                .iter()
                .any(|issue| issue == "runtime_control_corrupt:runtime-control-prod.json")
        );
        assert!(
            inventory
                .preflight_issues
                .iter()
                .any(|issue| issue == "generation_ledger_unreadable")
        );
        // macOS reports a missing target; other platforms report the
        // unsupported-inspection error. Both must block preflight.
        assert!(
            inventory
                .preflight_issues
                .iter()
                .any(|issue| issue == "runtime_current_missing"
                    || issue == "runtime_current_invalid")
        );

        #[cfg(unix)]
        {
            let lease = ServiceMutationLease::acquire(&config_dir).unwrap();
            let open_err = executor::open_planned(
                &config_dir,
                &lease,
                "rust-fedcba9876543210",
                &inventory,
                1_700_000_001_000,
            )
            .unwrap_err();
            assert!(open_err.contains("blocking issues"));
            assert!(!config_dir.join(MIGRATION_DIR_NAME).exists());
        }

        // Orphan journal file without active pointer -> blocked + unreadable without path leak.
        let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
        fs::create_dir_all(&migration_dir).unwrap();
        fs::write(migration_dir.join("migration-journal-orphan.json"), b"{}").unwrap();
        assert!(matches!(
            inspect_resume_state(&config_dir).outcome,
            ResumeOutcome::Blocked {
                reason: "orphan_migration_journal_without_active_pointer",
                ..
            }
        ));
        let orphan_summary = probe_doctor_summary(&config_dir);
        assert_eq!(orphan_summary.status, "unreadable");
        assert_eq!(orphan_summary.resume_status, Some("blocked"));
        assert_eq!(
            orphan_summary.reason,
            Some("orphan_migration_journal_without_active_pointer")
        );

        // Corrupt active pointer -> blocked + unreadable without leaking temp path.
        fs::write(migration_dir.join(ACTIVE_JOURNAL_FILE), b"{corrupt").unwrap();
        let corrupt_summary = probe_doctor_summary(&config_dir);
        assert_eq!(corrupt_summary.status, "unreadable");
        assert_eq!(corrupt_summary.reason, Some("active_pointer_corrupt"));
        let summary_json = serde_json::to_string(&corrupt_summary).unwrap();
        assert!(!summary_json.contains(&config_dir.to_string_lossy().to_string()));

        // Symlinked active pointer -> blocked + unreadable.
        #[cfg(unix)]
        {
            let target_file = root.join("symlink-target.json");
            fs::write(&target_file, b"{}").unwrap();
            let pointer_path = migration_dir.join(ACTIVE_JOURNAL_FILE);
            fs::remove_file(&pointer_path).unwrap();
            std::os::unix::fs::symlink(&target_file, &pointer_path).unwrap();
            let symlink_summary = probe_doctor_summary(&config_dir);
            assert_eq!(symlink_summary.status, "unreadable");
            assert_eq!(symlink_summary.resume_status, Some("blocked"));
            assert_eq!(symlink_summary.reason, Some("active_pointer_unreadable"));
        }

        // A symlinked migration directory is rejected before its content is read,
        // by both the doctor projection and the mutation loader.
        #[cfg(unix)]
        {
            let outside = root.join("outside-migration");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join(ACTIVE_JOURNAL_FILE), b"{corrupt").unwrap();
            let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
            fs::remove_dir_all(&migration_dir).unwrap();
            std::os::unix::fs::symlink(&outside, &migration_dir).unwrap();
            assert!(matches!(
                inspect_resume_state(&config_dir).outcome,
                ResumeOutcome::Blocked {
                    reason: "migration_dir_invalid",
                    ..
                }
            ));
            let loader_err =
                executor::load_active_journal_for_mutation(&config_dir, "mig-orphan").unwrap_err();
            assert!(loader_err.contains("migration_dir_invalid"), "{loader_err}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn migration_mutation_lease_blocks_concurrent_holder_and_wrong_dir() {
        let root = unique_temp_dir("herdr-p14b-lease");
        let dir_a = root.join("cfg-a");
        let dir_b = root.join("cfg-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let lease_a = ServiceMutationLease::acquire(&dir_a).unwrap();
        let err = ServiceMutationLease::acquire(&dir_a)
            .err()
            .expect("concurrent lease acquisition in same dir must fail");
        assert!(err.contains("another service mutation is in progress"));

        let lease_b = ServiceMutationLease::acquire(&dir_b).unwrap();
        let inventory = synthetic_valid_inventory("rust-0123456789abcdef");
        let mismatch_err = executor::open_planned(
            &dir_a,
            &lease_b,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_000_000,
        )
        .unwrap_err();
        assert!(mismatch_err.contains("does not match target config_dir"));

        drop(lease_a);
        let reacquired = ServiceMutationLease::acquire(&dir_a).unwrap();
        drop(reacquired);
        drop(lease_b);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_journal_resume_and_unwritable_states_fail_closed() {
        let root = unique_temp_dir("herdr-p14b-resume");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();

        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();
        let inventory = synthetic_valid_inventory("rust-0123456789abcdef");

        // 1. Open -> complete Inventory & StageGeneration -> resumable at StageHostService.
        let opened = executor::open_planned(
            &config_dir,
            &lease,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_000_000,
        )
        .unwrap();
        let mig_id = opened.journal.migration_id;
        assert!(config_dir.join("migration").is_dir());

        for step in [
            MigrationStepKind::Inventory,
            MigrationStepKind::StageGeneration,
        ] {
            executor::begin_step(&config_dir, &lease, &mig_id, step, None, 1_700_000_001_000)
                .unwrap();
            executor::complete_step(&config_dir, &lease, &mig_id, step, None, 1_700_000_002_000)
                .unwrap();
        }
        assert_resume(
            &inspect_resume_state(&config_dir),
            ResumeOutcome::Resumable {
                next_step: MigrationStepKind::StageHostService,
            },
        );

        // 2. Interrupt during StageHostService -> InterruptedPreCutover, projected in doctor.
        executor::begin_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::StageHostService,
            Some("remove_staged_host_plist".to_owned()),
            1_700_000_003_000,
        )
        .unwrap();
        assert_resume(
            &inspect_resume_state(&config_dir),
            ResumeOutcome::InterruptedPreCutover {
                interrupted_step: MigrationStepKind::StageHostService,
            },
        );
        let summary = probe_doctor_summary(&config_dir);
        assert_eq!(summary.status, "observed");
        assert_eq!(summary.resume_status, Some("interrupted_pre_cutover"));
        assert_eq!(
            summary.interrupted_step,
            Some(MigrationStepKind::StageHostService)
        );
        assert_eq!(summary.reason, Some("interrupted_pre_cutover_step"));
        assert_eq!(summary.pre_commit_abort_allowed, Some(true));

        // 3. Paused TCC journal refuses to start the cutover step.
        executor::complete_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::StageHostService,
            None,
            1_700_000_004_000,
        )
        .unwrap();
        rewrite_active_journal(&config_dir, &mig_id, |journal| {
            journal.state = MigrationJournalState::AwaitingTccAuthorization;
        });
        assert_resume(
            &inspect_resume_state(&config_dir),
            ResumeOutcome::AwaitingTccAuthorization,
        );
        let awaiting = probe_doctor_summary(&config_dir);
        assert_eq!(awaiting.resume_status, Some("awaiting_tcc_authorization"));
        assert_eq!(awaiting.reason, Some("tcc_authorization_required"));
        assert_eq!(
            awaiting.next_step,
            Some(MigrationStepKind::VerifyTccAuthorization)
        );
        let skip_err = executor::begin_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::CutoverServices,
            None,
            1_700_000_006_000,
        )
        .unwrap_err();
        assert!(skip_err.contains("AwaitingTccAuthorization"));

        // 4. TCC verified, CutoverServices interrupted -> destructive interruption blocks.
        executor::begin_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::VerifyTccAuthorization,
            None,
            1_700_000_007_000,
        )
        .unwrap();
        executor::complete_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::VerifyTccAuthorization,
            Some("granted".to_owned()),
            1_700_000_008_000,
        )
        .unwrap();
        executor::begin_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::CutoverServices,
            Some("restore_four_process_plists".to_owned()),
            1_700_000_009_000,
        )
        .unwrap();
        assert_resume(
            &inspect_resume_state(&config_dir),
            ResumeOutcome::Blocked {
                reason: "interrupted_during_destructive_cutover",
                interrupted_step: Some(MigrationStepKind::CutoverServices),
                pre_commit_abort_allowed: Some(true),
                detail: "migration was interrupted during destructive step CutoverServices"
                    .to_owned(),
            },
        );

        // 5. Complete both post-cutover steps -> Committed, and a committed journal
        //    can never be failed or reopened.
        executor::complete_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::CutoverServices,
            None,
            1_700_000_010_000,
        )
        .unwrap();
        executor::begin_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::VerifyPostCutover,
            None,
            1_700_000_011_000,
        )
        .unwrap();
        let committed = executor::complete_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::VerifyPostCutover,
            Some("single_host_healthy".to_owned()),
            1_700_000_012_000,
        )
        .unwrap();
        assert!(committed.journal.cutover_committed);
        assert!(
            !committed
                .journal
                .rollback
                .legacy_four_process_restore_allowed
        );
        assert_resume(
            &inspect_resume_state(&config_dir),
            ResumeOutcome::AlreadyCommitted,
        );
        let fail_err = executor::fail_step(
            &config_dir,
            &lease,
            &mig_id,
            MigrationStepKind::Inventory,
            "should_be_refused".to_owned(),
            1_700_000_013_000,
        )
        .unwrap_err();
        assert!(fail_err.contains("cutover_committed=true"));

        // 6. Read-side classification of rolling_back / rolled_back journals that
        //    later slices resolve.
        let cfg_rb = root.join("cfg-rb");
        fs::create_dir_all(&cfg_rb).unwrap();
        let lease_rb = ServiceMutationLease::acquire(&cfg_rb).unwrap();
        let rb_opened = executor::open_planned(
            &cfg_rb,
            &lease_rb,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_000_000,
        )
        .unwrap();
        let rb_id = rb_opened.journal.migration_id;
        rewrite_active_journal(&cfg_rb, &rb_id, |journal| {
            journal.state = MigrationJournalState::RollingBack;
        });
        assert!(matches!(
            inspect_resume_state(&cfg_rb).outcome,
            ResumeOutcome::Blocked {
                reason: "migration_rollback_interrupted",
                ..
            }
        ));
        rewrite_active_journal(&cfg_rb, &rb_id, |journal| {
            journal.state = MigrationJournalState::RolledBack;
        });
        let rolled_back = probe_doctor_summary(&cfg_rb);
        assert_eq!(rolled_back.resume_status, Some("rolled_back"));
        assert_eq!(rolled_back.reason, None);

        // 7. A rolled_back state may open the next migration; a failed one blocks
        //    every subsequent transition until it is resolved.
        let failed_opened = executor::open_planned(
            &cfg_rb,
            &lease_rb,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_004_000,
        )
        .unwrap();
        let failed_id = failed_opened.journal.migration_id;
        executor::fail_step(
            &cfg_rb,
            &lease_rb,
            &failed_id,
            MigrationStepKind::Inventory,
            "simulated_inventory_failure".to_owned(),
            1_700_000_005_000,
        )
        .unwrap();
        assert!(matches!(
            inspect_resume_state(&cfg_rb).outcome,
            ResumeOutcome::Blocked {
                reason: "migration_failed_requires_resolution",
                interrupted_step: Some(MigrationStepKind::Inventory),
                ..
            }
        ));
        let reopen_err = executor::open_planned(
            &cfg_rb,
            &lease_rb,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_006_000,
        )
        .unwrap_err();
        assert!(reopen_err.contains("migration_failed_requires_resolution"));

        let _ = fs::remove_dir_all(&root);
    }

    /// user Linux journal ownership | Given the Linux service manager's own
    /// journal helpers | When a cutover is uncommitted and then committed
    /// | Then `open_linux` records the Linux owner transition, abort is
    /// allowed only before commit, and `latest_linux_cutover` exposes the
    /// committed journal the reverse migration reads.
    #[cfg(unix)]
    #[test]
    fn linux_journal_helpers_refuse_abort_after_commit() {
        let root = unique_temp_dir("herdr-p15l-linux-journal");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();

        let opened = executor::open_linux(
            &lease,
            "rust-fedcba9876543210",
            "rust-0123456789abcdef".to_owned(),
            HostOwnerMode::SeparateLinuxOwners,
        )
        .unwrap();
        assert_eq!(opened.journal.from_mode, HostOwnerMode::SeparateLinuxOwners);
        assert_eq!(opened.journal.to_mode, HostOwnerMode::SingleHost);
        assert_eq!(
            opened.journal.rollback.previous_generation,
            "rust-0123456789abcdef"
        );
        assert!(!opened.journal.rollback.reauthorization_may_be_required);
        assert!(opened.preflight_inventory.is_none());
        let abortable = opened.journal.migration_id.clone();

        executor::linux_abort_state(&lease, &abortable, false).unwrap();
        assert_eq!(
            inspect_resume_state(&config_dir)
                .journal
                .unwrap()
                .journal
                .state,
            MigrationJournalState::RollingBack
        );
        executor::linux_abort_state(&lease, &abortable, true).unwrap();
        assert_eq!(
            inspect_resume_state(&config_dir).outcome,
            ResumeOutcome::RolledBack
        );

        let reopened = executor::open_linux(
            &lease,
            "rust-0123456789abcdef",
            "rust-fedcba9876543210".to_owned(),
            HostOwnerMode::SingleHost,
        )
        .unwrap();
        assert_eq!(reopened.journal.to_mode, HostOwnerMode::SeparateLinuxOwners);
        let committed_id = reopened.journal.migration_id.clone();
        for step in CANONICAL_STEPS {
            executor::begin_step(
                &config_dir,
                &lease,
                &committed_id,
                step,
                None,
                1_700_000_000_000,
            )
            .unwrap();
            executor::complete_step(
                &config_dir,
                &lease,
                &committed_id,
                step,
                None,
                1_700_000_000_001,
            )
            .unwrap();
        }
        assert_eq!(
            inspect_resume_state(&config_dir).outcome,
            ResumeOutcome::AlreadyCommitted
        );
        assert!(
            executor::linux_abort_state(&lease, &committed_id, true)
                .unwrap_err()
                .contains("only an uncommitted Linux migration can be aborted")
        );
        assert_eq!(
            executor::latest_linux_cutover(&config_dir)
                .unwrap()
                .unwrap()
                .migration_id,
            committed_id
        );

        let planned_dir = root.join("cfg-planned");
        fs::create_dir_all(&planned_dir).unwrap();
        let planned_lease = ServiceMutationLease::acquire(&planned_dir).unwrap();
        let planned = executor::open_planned(
            &planned_dir,
            &planned_lease,
            "rust-fedcba9876543210",
            &synthetic_valid_inventory("rust-0123456789abcdef"),
            1_700_000_000_000,
        )
        .unwrap();
        assert!(
            executor::linux_abort_state(&planned_lease, &planned.journal.migration_id, true)
                .unwrap_err()
                .contains("only an uncommitted Linux migration can be aborted")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn single_host_app_preflight_and_app_bundle_journal_round_trip() {
        let root = unique_temp_dir("herdr-tcc3-s3-journal");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();
        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();

        let mut inv = synthetic_valid_inventory("rust-0123456789abcdef");
        inv.server_plist.service_layout = Some(ServiceLayout::SingleHostAppV1.as_str().to_owned());
        inv.app_bundle = Some(preflight::AppBundlePreflightInventory {
            app_path: home
                .join("Applications/Herdr MCP.app")
                .to_string_lossy()
                .into_owned(),
            present: true,
            bundle_id: Some("dev.herdr.mcp".to_owned()),
            manifest_sha256: Some("11".repeat(32)),
            executable_sha256: Some("22".repeat(32)),
            error: Some("invalid app bundle".to_owned()),
        });
        let issues = preflight::collect_preflight_issues(&inv);
        assert!(issues.contains(&"server_plist_already_single_host".to_owned()));
        assert!(issues.contains(&"stable_app_bundle_invalid".to_owned()));

        let valid_inv = synthetic_valid_inventory("rust-0123456789abcdef");
        let opened = executor::open_planned(
            &config_dir,
            &lease,
            "rust-fedcba9876543210",
            &valid_inv,
            1_700_000_000_000,
        )
        .unwrap();
        let migration_id = opened.journal.migration_id.clone();

        let app_state = AppBundleJournalState {
            app_path: home
                .join("Applications/Herdr MCP.app")
                .to_string_lossy()
                .into_owned(),
            staging_path: Some(
                home.join("Applications/.Herdr MCP.app.tx1.new")
                    .to_string_lossy()
                    .into_owned(),
            ),
            backup_path: None,
            old_bundle_sha256: None,
            new_bundle_sha256: "33".repeat(32),
            old_generation_id: Some("rust-0123456789abcdef".to_owned()),
            new_generation_id: "rust-fedcba9876543210".to_owned(),
            signing_certificate_fingerprint: "AA".repeat(20),
            signing_designated_requirement:
                "identifier \"dev.herdr.mcp\" and certificate leaf = H\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\""
                    .to_owned(),
            rename_stage: AppBundleRenameStage::NewMovedToStable,
            previous_owner_pid: Some(1234),
            new_owner_pid: Some(5678),
            owner_launch_id: Some("dev.herdr-mcp.server".to_owned()),
        };
        let updated = executor::update_app_bundle_state(
            &config_dir,
            &lease,
            &migration_id,
            app_state.clone(),
            1_700_000_000_100,
        )
        .unwrap();
        assert_eq!(updated.app_bundle.as_ref(), Some(&app_state));

        let reloaded = inspect_resume_state(&config_dir).journal.unwrap();
        assert_eq!(reloaded.app_bundle.as_ref(), Some(&app_state));
        let summary_json = serde_json::to_string(&probe_doctor_summary(&config_dir)).unwrap();
        assert!(!summary_json.contains(root.to_string_lossy().as_ref()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_journal_records_split_link_stop_proof_and_reopens_after_commit() {
        let root = unique_temp_dir("herdr-winlink-journal");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();

        assert!(has_no_migration_journal(&config_dir));
        assert!(read_split_link_stop_proof(&config_dir).is_none());

        let forward = executor::open_windows(
            &lease,
            "rust-fedcba9876543210",
            "rust-0123456789abcdef".to_owned(),
            HostOwnerMode::SeparateWindowsOwners,
        )
        .unwrap();
        let forward_id = forward.journal.migration_id.clone();
        assert!(!has_no_migration_journal(&config_dir));
        assert_eq!(
            windows_backup_path(&config_dir, &forward_id),
            config_dir
                .join("migration")
                .join(format!("{forward_id}-windows-backup.json"))
        );

        let mut ts = 1_700_000_000_000;
        for step in [
            MigrationStepKind::Inventory,
            MigrationStepKind::StageGeneration,
            MigrationStepKind::StageHostService,
            MigrationStepKind::VerifyTccAuthorization,
        ] {
            executor::begin_step(&config_dir, &lease, &forward_id, step, None, ts).unwrap();
            executor::complete_step(&config_dir, &lease, &forward_id, step, None, ts + 1).unwrap();
            ts += 2;
        }
        executor::begin_step(
            &config_dir,
            &lease,
            &forward_id,
            MigrationStepKind::CutoverServices,
            None,
            ts,
        )
        .unwrap();
        assert!(read_split_link_stop_proof(&config_dir).is_none());

        let proof = crate::link::handover::SplitLinkStopProof {
            captured_pid: Some(10_972),
            pid_exited: true,
        };
        executor::record_split_link_stop_proof(&config_dir, &lease, &forward_id, proof.clone(), ts)
            .unwrap();
        assert_eq!(read_split_link_stop_proof(&config_dir), Some(proof.clone()));

        executor::complete_step(
            &config_dir,
            &lease,
            &forward_id,
            MigrationStepKind::CutoverServices,
            None,
            ts + 1,
        )
        .unwrap();
        assert_eq!(read_split_link_stop_proof(&config_dir), Some(proof.clone()));

        executor::begin_step(
            &config_dir,
            &lease,
            &forward_id,
            MigrationStepKind::VerifyPostCutover,
            None,
            ts + 2,
        )
        .unwrap();
        executor::complete_step(
            &config_dir,
            &lease,
            &forward_id,
            MigrationStepKind::VerifyPostCutover,
            None,
            ts + 3,
        )
        .unwrap();
        assert_eq!(read_split_link_stop_proof(&config_dir), Some(proof));
        assert_eq!(
            executor::latest_windows_cutover(&config_dir)
                .unwrap()
                .unwrap()
                .migration_id,
            forward_id
        );

        // Reopening directly after a committed forward migration (manual T3 §4.6 rollback)
        // must succeed without manual cleanup.
        let retry_forward = executor::open_windows(
            &lease,
            "rust-fedcba9876543210",
            "rust-0123456789abcdef".to_owned(),
            HostOwnerMode::SeparateWindowsOwners,
        )
        .unwrap();
        assert_ne!(retry_forward.journal.migration_id, forward_id);
        assert!(read_split_link_stop_proof(&config_dir).is_none());
        executor::begin_pre_commit_abort(
            &config_dir,
            &lease,
            &retry_forward.journal.migration_id,
            "abort test".to_owned(),
            ts + 10,
        )
        .unwrap();
        executor::complete_pre_commit_abort(
            &config_dir,
            &lease,
            &retry_forward.journal.migration_id,
            "rolled back".to_owned(),
            ts + 11,
        )
        .unwrap();

        // Opening and committing a reverse migration must clear stop_proof and
        // allow a subsequent forward install.
        let reverse = executor::open_windows(
            &lease,
            "rust-0123456789abcdef",
            "rust-fedcba9876543210".to_owned(),
            HostOwnerMode::SingleHost,
        )
        .unwrap();
        assert_eq!(
            reverse.journal.to_mode,
            HostOwnerMode::SeparateWindowsOwners
        );
        let reverse_id = reverse.journal.migration_id.clone();
        let mut rts = ts + 100;
        for step in CANONICAL_STEPS {
            executor::begin_step(&config_dir, &lease, &reverse_id, step, None, rts).unwrap();
            executor::complete_step(&config_dir, &lease, &reverse_id, step, None, rts + 1).unwrap();
            rts += 2;
        }
        assert!(read_split_link_stop_proof(&config_dir).is_none());
        assert_eq!(
            executor::latest_windows_cutover(&config_dir)
                .unwrap()
                .unwrap()
                .migration_id,
            reverse_id
        );

        let after_reverse = executor::open_windows(
            &lease,
            "rust-fedcba9876543210",
            "rust-0123456789abcdef".to_owned(),
            HostOwnerMode::SeparateWindowsOwners,
        )
        .unwrap();
        assert_eq!(after_reverse.journal.to_mode, HostOwnerMode::SingleHost);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reverse_abort_preserves_split_link_stop_proof_only_for_windows_reverse_journal() {
        let root = std::env::temp_dir().join(format!(
            "herdr-mj-reverse-proof-{}-{}",
            std::process::id(),
            crate::tcc_auth::unix_now_ms()
        ));
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let lease = ServiceMutationLease::acquire(&config_dir).unwrap();
        let mut ts = 1_700_000_000_000u64;

        let reverse = executor::open_windows(
            &lease,
            "rust-0123456789abcdef",
            "rust-fedcba9876543210".to_owned(),
            HostOwnerMode::SingleHost,
        )
        .unwrap();
        let reverse_id = reverse.journal.migration_id.clone();
        executor::begin_step(
            &config_dir,
            &lease,
            &reverse_id,
            MigrationStepKind::Inventory,
            None,
            ts,
        )
        .unwrap();
        ts += 1;

        executor::begin_pre_commit_abort(
            &config_dir,
            &lease,
            &reverse_id,
            "reverse pre-cutover abort".to_owned(),
            ts,
        )
        .unwrap();
        let proof = crate::link::handover::SplitLinkStopProof {
            captured_pid: Some(4242),
            pid_exited: true,
        };
        executor::record_reverse_abort_split_link_stop_proof(
            &config_dir,
            &lease,
            &reverse_id,
            proof.clone(),
            ts + 1,
        )
        .unwrap();
        assert_eq!(read_split_link_stop_proof(&config_dir), Some(proof.clone()));

        executor::complete_reverse_pre_commit_abort(
            &config_dir,
            &lease,
            &reverse_id,
            "single-host restored".to_owned(),
            ts + 2,
        )
        .unwrap();
        assert_eq!(read_split_link_stop_proof(&config_dir), Some(proof.clone()));

        let probe = crate::link::handover::LegacyLinkHandoverProbe::with_probes(
            true,
            |_label| Some(false),
            Some(Box::new(|| Some(false))),
            read_split_link_stop_proof(&config_dir),
        );
        assert_eq!(
            probe.assess(),
            crate::link::handover::SplitToSingleHandover::Clear
        );

        // Retrying reverse open_windows after reverse RolledBack must succeed.
        let retry = executor::open_windows(
            &lease,
            "rust-0123456789abcdef",
            "rust-fedcba9876543210".to_owned(),
            HostOwnerMode::SingleHost,
        )
        .unwrap();
        assert_ne!(retry.journal.migration_id, reverse_id);

        let _ = fs::remove_dir_all(&root);
    }
}
