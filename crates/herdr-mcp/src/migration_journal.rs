//! Durable migration journal executor, preflight inventory, and read-only
//! doctor projection for the 4-process -> single-host migration (P1-4B).
//!
//! Scope & invariants:
//! - Owns durable journal persistence (`<config_dir>/migration/`), unique
//!   migration IDs, fsynced atomic writes, mutation-lease integration
//!   (`<config_dir>/service-mutation.lock`), read-only preflight inventory,
//!   fail-closed resume classification, and `doctor --json` projection.
//! - Does NOT execute any production cutover, launchd mutation, plist switch,
//!   or broker deletion.
//! - Never serializes secrets (`HERDR_MCP_TOKEN`, device credentials, bearer
//!   tokens) and never leaks filesystem paths or raw error strings into
//!   `MigrationJournalSummary`.

use crate::config::Config;
use crate::herdr_supervisor;
use crate::instance::InstanceId;
use crate::link::ownership::{
    self as link_ownership, LINK_LABEL, LINK_PROD_LABEL, LinkImplementation,
};
use crate::service_manager;
use crate::single_host::{
    self, HostOwnerMode, MIGRATION_JOURNAL_SCHEMA_VERSION, MigrationJournal, MigrationJournalState,
    MigrationStepKind, MigrationStepRecord, MigrationStepStatus, RollbackMarkers,
    SINGLE_HOST_OWNER_MARKER, SingleHostLiveProbes, TccAuthorizationState,
};
use crate::tcc_auth::RuntimeCodeIdentity;
use crate::tcc_broker;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

const ACTIVE_JOURNAL_SCHEMA_VERSION: u32 = 1;
const MIGRATION_DIR_NAME: &str = "migration";
const ACTIVE_JOURNAL_FILE: &str = "active-journal.json";
const JOURNAL_FILE_PREFIX: &str = "migration-journal-";
const JOURNAL_FILE_SUFFIX: &str = ".json";
const SERVICE_MUTATION_LOCK_FILE: &str = "service-mutation.lock";

const MAX_JOURNAL_BYTES: usize = 512 * 1024;
const MAX_PLIST_BYTES: usize = 256 * 1024;
const MAX_CONTROL_BYTES: usize = 256 * 1024;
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

/// Exclusive file-backed mutation lease matching `<config_dir>/service-mutation.lock`.
pub(crate) struct MigrationMutationLease {
    canonical_config_dir: PathBuf,
    _file: File,
}

impl MigrationMutationLease {
    #[cfg_attr(not(test), allow(dead_code))] // P1-4D/P1-4F executor callers acquire or pass ServiceMutationLease
    pub(crate) fn acquire(config_dir: &Path) -> Result<Self, String> {
        ensure_secure_dir(config_dir)?;
        let lock_path = config_dir.join(SERVICE_MUTATION_LOCK_FILE);
        if let Ok(metadata) = fs::symlink_metadata(&lock_path)
            && metadata.file_type().is_symlink()
        {
            return Err("service mutation lock must not be a symlink".to_owned());
        }

        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            use std::os::unix::io::AsRawFd;

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|error| format!("cannot open service mutation lock: {error}"))?;
            fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot secure service mutation lock: {error}"))?;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(format!(
                    "another service mutation is in progress: {}",
                    std::io::Error::last_os_error()
                ));
            }
            file
        };

        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;

            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(&lock_path)
                .map_err(|error| format!("another service mutation is in progress: {error}"))?
        };

        let canonical_config_dir =
            fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        Ok(Self {
            canonical_config_dir,
            _file: file,
        })
    }
}

/// Minimal seam allowing P1-4D/P1-4F callers that already hold
/// `service_manager::ServiceMutationLease` to drive journal mutations without
/// double-locking `service-mutation.lock`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum MutationLeaseGuard<'a> {
    Migration(&'a MigrationMutationLease),
    /// P1-4D/P1-4F seam: caller holds `ServiceMutationLease` for the active config dir.
    #[allow(dead_code)]
    Service(&'a crate::service_manager::ServiceMutationLease),
}

impl MutationLeaseGuard<'_> {
    #[cfg_attr(not(test), allow(dead_code))]
    fn verify_config_dir(&self, config_dir: &Path) -> Result<(), String> {
        match self {
            Self::Migration(lease) => {
                let target =
                    fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
                if target != lease.canonical_config_dir {
                    return Err(
                        "migration mutation lease does not match target config_dir".to_owned()
                    );
                }
                Ok(())
            }
            Self::Service(_) => Ok(()),
        }
    }
}

/// Secret-free summary of a code-signing identity for preflight inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodeIdentitySummary {
    pub mode: String,
    pub identifier: Option<String>,
    pub team: Option<String>,
}

impl From<&tcc_broker::BrokerCodeIdentity> for CodeIdentitySummary {
    fn from(identity: &tcc_broker::BrokerCodeIdentity) -> Self {
        Self {
            mode: identity.mode.clone(),
            identifier: identity.identifier.clone(),
            team: identity.team.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlistArtifactInventory {
    pub label: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded: Option<bool>,
    pub implementation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_owner_marker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OptionalPlistInventory {
    pub label: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkPlistInventory {
    pub label: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded: Option<bool>,
    pub implementation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OptionalLinkPlistInventory {
    pub label: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub implementation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SupervisorArtifactInventory {
    pub label: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BrokerPreflightInventory {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
    pub metadata_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    pub candidate_revision: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_invalid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<CodeIdentitySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeControlFileInventory {
    pub file_name: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processed_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_active: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GenerationLedgerInventory {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_generation: Option<String>,
    pub current_target_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_target_error: Option<String>,
    pub installed_generations: Vec<String>,
    pub state_db_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_active_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_active_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_generation_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_rollback_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TccPreflightSnapshot {
    pub authorization_state: TccAuthorizationState,
    pub ready: bool,
    pub authorization_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_identity: Option<CodeIdentitySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_code_identity: Option<RuntimeCodeIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// Complete read-only preflight inventory captured before any cutover mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreflightInventory {
    pub captured_at_ms: u64,
    pub platform: String,
    pub owner_mode: HostOwnerMode,
    pub server_plist: PlistArtifactInventory,
    pub watchdog_plist: OptionalPlistInventory,
    pub link_prod_plist: LinkPlistInventory,
    pub legacy_link_plist: OptionalLinkPlistInventory,
    pub supervisor_plist: SupervisorArtifactInventory,
    pub broker: BrokerPreflightInventory,
    pub runtime_control_files: Vec<RuntimeControlFileInventory>,
    pub generation_ledger: GenerationLedgerInventory,
    pub tcc: TccPreflightSnapshot,
    pub preflight_ok: bool,
    pub preflight_issues: Vec<String>,
}

/// Durable journal envelope persisting [`MigrationJournal`] alongside the
/// captured [`PreflightInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedMigrationJournal {
    #[serde(flatten)]
    pub journal: MigrationJournal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_inventory: Option<PreflightInventory>,
}

impl PersistedMigrationJournal {
    #[cfg_attr(not(test), allow(dead_code))]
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

/// Fail-closed resume classification for the current `<config_dir>/migration/` state.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // P1-4D/P1-4F executor callers match every variant
pub(crate) enum ResumeDecision {
    None,
    Resumable {
        migration_id: String,
        next_step: MigrationStepKind,
        journal: PersistedMigrationJournal,
    },
    AwaitingTccAuthorization {
        migration_id: String,
        journal: PersistedMigrationJournal,
    },
    InterruptedPreCutover {
        migration_id: String,
        interrupted_step: MigrationStepKind,
        pre_commit_abort_allowed: bool,
        journal: PersistedMigrationJournal,
    },
    AlreadyCommitted {
        migration_id: String,
        target_generation: String,
        journal: PersistedMigrationJournal,
    },
    RolledBack {
        migration_id: String,
        journal: PersistedMigrationJournal,
    },
    Blocked {
        reason: &'static str,
        migration_id: Option<String>,
        interrupted_step: Option<MigrationStepKind>,
        pre_commit_abort_allowed: Option<bool>,
        journal: Option<PersistedMigrationJournal>,
        detail: String,
    },
}

/// Read-only `doctor --json` projection under `single_host.migration_journal`.
/// Never carries filesystem paths, secrets, or raw serde/OS error text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

/// Read-only `doctor --json` probe of `<config_dir>/migration/`.
pub(crate) fn probe_doctor_summary(config_dir: &Path) -> MigrationJournalSummary {
    match inspect_resume_state(config_dir) {
        ResumeDecision::None => MigrationJournalSummary {
            status: "absent",
            migration_id: None,
            journal_state: None,
            resume_status: None,
            next_step: None,
            interrupted_step: None,
            target_generation: None,
            previous_generation: None,
            cutover_committed: None,
            pre_commit_abort_allowed: None,
            updated_at_ms: None,
            reason: None,
        },
        ResumeDecision::Resumable {
            migration_id,
            next_step,
            journal,
        } => MigrationJournalSummary {
            status: "observed",
            migration_id: Some(migration_id),
            journal_state: Some(journal.journal.state),
            resume_status: Some("resumable"),
            next_step: Some(next_step),
            interrupted_step: None,
            target_generation: Some(journal.journal.target_generation),
            previous_generation: Some(journal.journal.rollback.previous_generation),
            cutover_committed: Some(journal.journal.cutover_committed),
            pre_commit_abort_allowed: Some(
                journal.journal.rollback.legacy_four_process_restore_allowed,
            ),
            updated_at_ms: Some(journal.journal.updated_at_ms),
            reason: None,
        },
        ResumeDecision::AwaitingTccAuthorization {
            migration_id,
            journal,
        } => MigrationJournalSummary {
            status: "observed",
            migration_id: Some(migration_id),
            journal_state: Some(journal.journal.state),
            resume_status: Some("awaiting_tcc_authorization"),
            next_step: Some(MigrationStepKind::VerifyTccAuthorization),
            interrupted_step: None,
            target_generation: Some(journal.journal.target_generation),
            previous_generation: Some(journal.journal.rollback.previous_generation),
            cutover_committed: Some(journal.journal.cutover_committed),
            pre_commit_abort_allowed: Some(
                journal.journal.rollback.legacy_four_process_restore_allowed,
            ),
            updated_at_ms: Some(journal.journal.updated_at_ms),
            reason: Some("tcc_authorization_required"),
        },
        ResumeDecision::InterruptedPreCutover {
            migration_id,
            interrupted_step,
            pre_commit_abort_allowed,
            journal,
        } => MigrationJournalSummary {
            status: "observed",
            migration_id: Some(migration_id),
            journal_state: Some(journal.journal.state),
            resume_status: Some("interrupted_pre_cutover"),
            next_step: None,
            interrupted_step: Some(interrupted_step),
            target_generation: Some(journal.journal.target_generation),
            previous_generation: Some(journal.journal.rollback.previous_generation),
            cutover_committed: Some(journal.journal.cutover_committed),
            pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
            updated_at_ms: Some(journal.journal.updated_at_ms),
            reason: Some("interrupted_pre_cutover_step"),
        },
        ResumeDecision::AlreadyCommitted {
            migration_id,
            target_generation,
            journal,
        } => MigrationJournalSummary {
            status: "observed",
            migration_id: Some(migration_id),
            journal_state: Some(journal.journal.state),
            resume_status: Some("committed"),
            next_step: None,
            interrupted_step: None,
            target_generation: Some(target_generation),
            previous_generation: Some(journal.journal.rollback.previous_generation),
            cutover_committed: Some(journal.journal.cutover_committed),
            pre_commit_abort_allowed: Some(
                journal.journal.rollback.legacy_four_process_restore_allowed,
            ),
            updated_at_ms: Some(journal.journal.updated_at_ms),
            reason: None,
        },
        ResumeDecision::RolledBack {
            migration_id,
            journal,
        } => MigrationJournalSummary {
            status: "observed",
            migration_id: Some(migration_id),
            journal_state: Some(journal.journal.state),
            resume_status: Some("rolled_back"),
            next_step: None,
            interrupted_step: None,
            target_generation: Some(journal.journal.target_generation),
            previous_generation: Some(journal.journal.rollback.previous_generation),
            cutover_committed: Some(journal.journal.cutover_committed),
            pre_commit_abort_allowed: Some(
                journal.journal.rollback.legacy_four_process_restore_allowed,
            ),
            updated_at_ms: Some(journal.journal.updated_at_ms),
            reason: None,
        },
        ResumeDecision::Blocked {
            reason,
            migration_id,
            interrupted_step,
            pre_commit_abort_allowed,
            journal,
            ..
        } => {
            let status = if journal.is_some() {
                "observed"
            } else {
                "unreadable"
            };
            MigrationJournalSummary {
                status,
                migration_id: migration_id
                    .or_else(|| journal.as_ref().map(|j| j.journal.migration_id.clone())),
                journal_state: journal.as_ref().map(|j| j.journal.state),
                resume_status: Some("blocked"),
                next_step: None,
                interrupted_step,
                target_generation: journal
                    .as_ref()
                    .map(|j| j.journal.target_generation.clone()),
                previous_generation: journal
                    .as_ref()
                    .map(|j| j.journal.rollback.previous_generation.clone()),
                cutover_committed: journal.as_ref().map(|j| j.journal.cutover_committed),
                pre_commit_abort_allowed: pre_commit_abort_allowed.or_else(|| {
                    journal
                        .as_ref()
                        .map(|j| j.journal.rollback.legacy_four_process_restore_allowed)
                }),
                updated_at_ms: journal.as_ref().map(|j| j.journal.updated_at_ms),
                reason: Some(reason),
            }
        }
    }
}

/// Read-only inspection of `<config_dir>/migration/` returning a fail-closed
/// [`ResumeDecision`]. Never creates or mutates any files.
pub(crate) fn inspect_resume_state(config_dir: &Path) -> ResumeDecision {
    let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
    match fs::symlink_metadata(&migration_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ResumeDecision::None,
        Err(error) => {
            return blocked_unreadable(
                "migration_dir_unreadable",
                None,
                format!("cannot inspect migration dir: {error}"),
            );
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return blocked_unreadable(
                "migration_dir_invalid",
                None,
                "migration dir must be a real directory".to_owned(),
            );
        }
        Ok(_) => {}
    }

    let pointer_path = migration_dir.join(ACTIVE_JOURNAL_FILE);
    let pointer_bytes = match read_regular_bounded(&pointer_path, MAX_JOURNAL_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return match detect_orphan_journals(&migration_dir) {
                Ok(false) => ResumeDecision::None,
                Ok(true) => blocked_unreadable(
                    "orphan_migration_journal_without_active_pointer",
                    None,
                    "migration journal files exist without active-journal.json".to_owned(),
                ),
                Err(detail) => blocked_unreadable("migration_dir_unreadable", None, detail),
            };
        }
        Err(detail) => {
            return blocked_unreadable("active_pointer_unreadable", None, detail);
        }
    };

    let pointer: ActiveJournalPointer = match serde_json::from_slice(&pointer_bytes) {
        Ok(pointer) => pointer,
        Err(error) => {
            return blocked_unreadable(
                "active_pointer_corrupt",
                None,
                format!("invalid active-journal.json: {error}"),
            );
        }
    };
    if pointer.schema_version != ACTIVE_JOURNAL_SCHEMA_VERSION
        || !single_host::is_safe_identifier(&pointer.migration_id)
        || pointer.journal_file != journal_filename(&pointer.migration_id)
    {
        return blocked_unreadable(
            "active_pointer_invalid",
            single_host::is_safe_identifier(&pointer.migration_id).then_some(pointer.migration_id),
            "active-journal.json failed schema or filename invariant".to_owned(),
        );
    }

    let journal_path = migration_dir.join(&pointer.journal_file);
    let journal_bytes = match read_regular_bounded(&journal_path, MAX_JOURNAL_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return blocked_unreadable(
                "active_journal_file_missing",
                Some(pointer.migration_id),
                "referenced migration journal file is missing".to_owned(),
            );
        }
        Err(detail) => {
            return blocked_unreadable(
                "migration_journal_unreadable",
                Some(pointer.migration_id),
                detail,
            );
        }
    };

    let persisted = match PersistedMigrationJournal::parse_and_validate(&journal_bytes) {
        Ok(parsed) => parsed,
        Err(detail) => {
            return blocked_unreadable(
                "migration_journal_corrupt_or_invalid",
                Some(pointer.migration_id),
                detail,
            );
        }
    };
    if persisted.journal.migration_id != pointer.migration_id {
        return blocked_unreadable(
            "active_pointer_id_mismatch",
            Some(pointer.migration_id),
            "active-journal.json migration_id does not match journal file".to_owned(),
        );
    }

    classify_validated_journal(persisted)
}

fn blocked_unreadable(
    reason: &'static str,
    migration_id: Option<String>,
    detail: String,
) -> ResumeDecision {
    ResumeDecision::Blocked {
        reason,
        migration_id,
        interrupted_step: None,
        pre_commit_abort_allowed: None,
        journal: None,
        detail,
    }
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
    if journal.steps.len() != CANONICAL_STEPS.len() {
        return Err(format!(
            "migration journal must contain {} canonical steps (found {})",
            CANONICAL_STEPS.len(),
            journal.steps.len()
        ));
    }
    for (record, expected) in journal.steps.iter().zip(CANONICAL_STEPS.iter()) {
        if record.step != *expected {
            return Err(format!(
                "migration journal step {:?} out of canonical sequence (expected {:?})",
                record.step, expected
            ));
        }
    }
    Ok(())
}

fn classify_validated_journal(persisted: PersistedMigrationJournal) -> ResumeDecision {
    let journal = &persisted.journal;
    let migration_id = journal.migration_id.clone();
    let pre_commit_abort_allowed =
        !journal.cutover_committed && journal.rollback.legacy_four_process_restore_allowed;

    match journal.state {
        MigrationJournalState::Committed => {
            if !journal.cutover_committed || journal.rollback.legacy_four_process_restore_allowed {
                return ResumeDecision::Blocked {
                    reason: "committed_journal_inconsistent",
                    migration_id: Some(migration_id),
                    interrupted_step: None,
                    pre_commit_abort_allowed: Some(false),
                    journal: Some(persisted),
                    detail: "committed journal has invalid cutover/rollback flags".to_owned(),
                };
            }
            ResumeDecision::AlreadyCommitted {
                migration_id,
                target_generation: journal.target_generation.clone(),
                journal: persisted,
            }
        }
        MigrationJournalState::RolledBack => {
            if journal.cutover_committed || !journal.rollback.legacy_four_process_restore_allowed {
                return ResumeDecision::Blocked {
                    reason: "rolled_back_journal_inconsistent",
                    migration_id: Some(migration_id),
                    interrupted_step: None,
                    pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
                    journal: Some(persisted),
                    detail: "rolled_back journal has inconsistent cutover/rollback flags"
                        .to_owned(),
                };
            }
            ResumeDecision::RolledBack {
                migration_id,
                journal: persisted,
            }
        }
        MigrationJournalState::RollingBack => ResumeDecision::Blocked {
            reason: "migration_rollback_interrupted",
            migration_id: Some(migration_id),
            interrupted_step: None,
            pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
            journal: Some(persisted),
            detail: "prior pre-commit rollback did not finish".to_owned(),
        },
        MigrationJournalState::Failed => {
            let failed_step = journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::Failed)
                .map(|record| record.step);
            ResumeDecision::Blocked {
                reason: "migration_failed_requires_resolution",
                migration_id: Some(migration_id),
                interrupted_step: failed_step,
                pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
                journal: Some(persisted),
                detail: "migration journal is in failed state".to_owned(),
            }
        }
        MigrationJournalState::AwaitingTccAuthorization => {
            let verify_step = journal
                .steps
                .iter()
                .find(|record| record.step == MigrationStepKind::VerifyTccAuthorization);
            let cutover_step = journal
                .steps
                .iter()
                .find(|record| record.step == MigrationStepKind::CutoverServices);
            let valid_pause = !journal.cutover_committed
                && verify_step.is_some_and(|record| record.status == MigrationStepStatus::Pending)
                && cutover_step.is_some_and(|record| record.status == MigrationStepStatus::Pending);
            if !valid_pause {
                return ResumeDecision::Blocked {
                    reason: "awaiting_tcc_state_inconsistent",
                    migration_id: Some(migration_id),
                    interrupted_step: None,
                    pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
                    journal: Some(persisted),
                    detail: "awaiting_tcc_authorization journal has unexpected step statuses"
                        .to_owned(),
                };
            }
            ResumeDecision::AwaitingTccAuthorization {
                migration_id,
                journal: persisted,
            }
        }
        MigrationJournalState::Planned | MigrationJournalState::InProgress => {
            if journal.cutover_committed {
                return ResumeDecision::Blocked {
                    reason: "uncommitted_state_has_cutover_committed",
                    migration_id: Some(migration_id),
                    interrupted_step: None,
                    pre_commit_abort_allowed: Some(false),
                    journal: Some(persisted),
                    detail: "non-committed journal cannot have cutover_committed=true".to_owned(),
                };
            }

            if let Some(in_progress) = journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::InProgress)
            {
                let in_progress_step = in_progress.step;
                let allow_restore = journal.rollback.legacy_four_process_restore_allowed;
                return match in_progress_step {
                    MigrationStepKind::CutoverServices | MigrationStepKind::VerifyPostCutover => {
                        ResumeDecision::Blocked {
                            reason: "interrupted_during_destructive_cutover",
                            migration_id: Some(migration_id),
                            interrupted_step: Some(in_progress_step),
                            pre_commit_abort_allowed: Some(allow_restore),
                            journal: Some(persisted),
                            detail: format!(
                                "migration was interrupted during destructive step {in_progress_step:?}"
                            ),
                        }
                    }
                    step => ResumeDecision::InterruptedPreCutover {
                        migration_id,
                        interrupted_step: step,
                        pre_commit_abort_allowed,
                        journal: persisted,
                    },
                };
            }

            if let Some(failed) = journal.steps.iter().find(|record| {
                matches!(
                    record.status,
                    MigrationStepStatus::Failed | MigrationStepStatus::RolledBack
                )
            }) {
                let failed_step = failed.step;
                let failed_status = failed.status;
                return ResumeDecision::Blocked {
                    reason: "migration_step_failed_or_rolled_back",
                    migration_id: Some(migration_id),
                    interrupted_step: Some(failed_step),
                    pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
                    journal: Some(persisted),
                    detail: format!("step {failed_step:?} is {failed_status:?}"),
                };
            }

            let cutover_completed = journal.steps.iter().any(|record| {
                record.step == MigrationStepKind::CutoverServices
                    && record.status == MigrationStepStatus::Completed
            });
            if cutover_completed {
                return ResumeDecision::Blocked {
                    reason: "interrupted_post_cutover",
                    migration_id: Some(migration_id),
                    interrupted_step: Some(MigrationStepKind::VerifyPostCutover),
                    pre_commit_abort_allowed: Some(false),
                    journal: Some(persisted),
                    detail: "cutover_services completed without verify_post_cutover completion"
                        .to_owned(),
                };
            }

            match journal
                .steps
                .iter()
                .find(|record| record.status == MigrationStepStatus::Pending)
                .map(|record| record.step)
            {
                Some(next_step) => ResumeDecision::Resumable {
                    migration_id,
                    next_step,
                    journal: persisted,
                },
                None => ResumeDecision::Blocked {
                    reason: "all_steps_completed_without_commit",
                    migration_id: Some(migration_id),
                    interrupted_step: None,
                    pre_commit_abort_allowed: Some(pre_commit_abort_allowed),
                    journal: Some(persisted),
                    detail: "all steps finished but journal state is not committed".to_owned(),
                },
            }
        }
    }
}

/// Read-only preflight inventory collector for 4-process -> single-host migration.
/// Never writes files, never spawns mutations, and never leaks secrets.
#[cfg_attr(not(test), allow(dead_code))] // P1-4D/P1-4F migration preflight entrypoint
pub(crate) fn capture_preflight_inventory(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
    config: Option<&Config>,
    probes: &SingleHostLiveProbes<'_>,
    watchdog_loaded: Option<bool>,
    now_ms: u64,
) -> PreflightInventory {
    let single_host = single_host::collect_inventory_in(home, config_dir, instance, config, probes);
    let service_snapshot = service_manager::inspect_service_artifacts(home, config_dir, instance);
    let supervisor_snapshot = herdr_supervisor::inspect_artifacts(home, config_dir);
    let launch_agents_dir = home.join("Library").join("LaunchAgents");

    let server_plist_path = launch_agents_dir.join(format!("{}.plist", service_snapshot.label));
    let server_plist =
        inspect_server_plist(&server_plist_path, &service_snapshot, &single_host, probes);

    let watchdog_label = instance.watchdog_label();
    let watchdog_plist = inspect_optional_plist(
        &launch_agents_dir.join(format!("{watchdog_label}.plist")),
        watchdog_label,
        watchdog_loaded,
    );

    let link_prod_plist = inspect_link_prod_plist(&launch_agents_dir, home, &single_host, probes);
    let legacy_link_plist = inspect_legacy_link_plist(&launch_agents_dir, home);
    let supervisor_plist = inspect_supervisor_plist(
        &launch_agents_dir.join(format!("{}.plist", supervisor_snapshot.label)),
        &supervisor_snapshot,
        &single_host,
        probes,
    );

    let broker = inspect_broker_preflight(config_dir, &single_host.broker);
    let runtime_control_files = inspect_runtime_control_files(config_dir);
    let generation_ledger = inspect_generation_ledger(config_dir, &service_snapshot);

    let tcc = TccPreflightSnapshot {
        authorization_state: single_host.tcc.authorization_state,
        ready: single_host.tcc.ready,
        authorization_required: single_host.tcc.authorization_required,
        code_identity: single_host
            .tcc
            .code_identity
            .as_ref()
            .map(CodeIdentitySummary::from),
        runtime_code_identity: single_host.tcc.runtime_code_identity.clone(),
        probe: single_host.tcc.probe.clone(),
        probed_at_ms: single_host.tcc.probed_at_ms,
        reason: single_host.tcc.reason.clone(),
        next_action: single_host.tcc.next_action.clone(),
    };

    let preflight_issues = collect_preflight_issues(
        single_host.owner.mode,
        &server_plist,
        &watchdog_plist,
        &link_prod_plist,
        &legacy_link_plist,
        &supervisor_plist,
        &broker,
        &runtime_control_files,
        &generation_ledger,
    );

    PreflightInventory {
        captured_at_ms: now_ms,
        platform: std::env::consts::OS.to_owned(),
        owner_mode: single_host.owner.mode,
        server_plist,
        watchdog_plist,
        link_prod_plist,
        legacy_link_plist,
        supervisor_plist,
        broker,
        runtime_control_files,
        generation_ledger,
        tcc,
        preflight_ok: preflight_issues.is_empty(),
        preflight_issues,
    }
}

fn inspect_server_plist(
    plist_path: &Path,
    snapshot: &service_manager::ServiceArtifactSnapshot,
    single_host: &single_host::SingleHostState,
    probes: &SingleHostLiveProbes<'_>,
) -> PlistArtifactInventory {
    let (present, sha256, byte_len, read_error) = inspect_file_digest(plist_path, MAX_PLIST_BYTES);
    let error = snapshot
        .plist_error
        .clone()
        .or(read_error)
        .or_else(|| snapshot.platform_unsupported_reason.clone());
    PlistArtifactInventory {
        label: snapshot.label.clone(),
        present,
        sha256,
        byte_len,
        loaded: probes.mcp_loaded,
        implementation: snapshot.implementation.to_owned(),
        owned: single_host.subsystems.mcp.owned,
        host_owner_marker: snapshot.host_owner_marker.clone(),
        plist_generation: snapshot.plist_generation.clone(),
        error,
    }
}

fn inspect_optional_plist(
    plist_path: &Path,
    label: String,
    loaded: Option<bool>,
) -> OptionalPlistInventory {
    let (present, sha256, byte_len, read_error) = inspect_file_digest(plist_path, MAX_PLIST_BYTES);
    let error = read_error.or_else(|| {
        if present {
            read_regular_bounded(plist_path, MAX_PLIST_BYTES)
                .ok()
                .flatten()
                .and_then(|bytes| validate_plist_dict(&bytes, "watchdog plist").err())
        } else {
            None
        }
    });
    OptionalPlistInventory {
        label,
        present,
        sha256,
        byte_len,
        loaded,
        error,
    }
}

fn inspect_link_prod_plist(
    launch_agents_dir: &Path,
    home: &Path,
    single_host: &single_host::SingleHostState,
    probes: &SingleHostLiveProbes<'_>,
) -> LinkPlistInventory {
    let plist_path = launch_agents_dir.join(format!("{LINK_PROD_LABEL}.plist"));
    let assessed =
        link_ownership::assess_agent(home, LINK_PROD_LABEL, probes.link_loaded.unwrap_or(false));
    let (present, sha256, byte_len, read_error) = inspect_file_digest(&plist_path, MAX_PLIST_BYTES);
    let parse_error = if present && read_error.is_none() {
        read_regular_bounded(&plist_path, MAX_PLIST_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| validate_plist_dict(&bytes, "link plist").err())
    } else {
        None
    };
    let error = read_error.or(parse_error).or_else(|| {
        single_host
            .subsystems
            .link
            .reason
            .as_ref()
            .filter(|reason| reason.starts_with("link_plist_unreadable"))
            .cloned()
    });
    LinkPlistInventory {
        label: LINK_PROD_LABEL.to_owned(),
        present: present || assessed.present,
        sha256,
        byte_len,
        loaded: probes.link_loaded,
        implementation: assessed.implementation.as_str().to_owned(),
        owned: single_host.subsystems.link.owned,
        device_id: assessed.workstation_id,
        control_path: assessed.control_path,
        status_path: assessed.status_path,
        plist_generation: assessed.runtime_generation,
        error,
    }
}

fn inspect_legacy_link_plist(launch_agents_dir: &Path, home: &Path) -> OptionalLinkPlistInventory {
    let plist_path = launch_agents_dir.join(format!("{LINK_LABEL}.plist"));
    let assessed = link_ownership::assess_agent(home, LINK_LABEL, false);
    let (present, sha256, _, read_error) = inspect_file_digest(&plist_path, MAX_PLIST_BYTES);
    let parse_error = if present && read_error.is_none() {
        read_regular_bounded(&plist_path, MAX_PLIST_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| validate_plist_dict(&bytes, "legacy link plist").err())
    } else {
        None
    };
    OptionalLinkPlistInventory {
        label: LINK_LABEL.to_owned(),
        present: present || assessed.present,
        sha256,
        implementation: if assessed.implementation == LinkImplementation::Absent && present {
            "unknown".to_owned()
        } else {
            assessed.implementation.as_str().to_owned()
        },
        error: read_error.or(parse_error),
    }
}

fn inspect_supervisor_plist(
    plist_path: &Path,
    snapshot: &herdr_supervisor::SupervisorArtifactSnapshot,
    single_host: &single_host::SingleHostState,
    probes: &SingleHostLiveProbes<'_>,
) -> SupervisorArtifactInventory {
    let (present, sha256, byte_len, read_error) = inspect_file_digest(plist_path, MAX_PLIST_BYTES);
    let error = snapshot
        .plist_error
        .clone()
        .or_else(|| snapshot.state_error.clone())
        .or(read_error)
        .or_else(|| snapshot.platform_unsupported_reason.clone());
    SupervisorArtifactInventory {
        label: snapshot.label.to_owned(),
        present: present || snapshot.plist_present,
        sha256,
        byte_len,
        loaded: probes.supervisor_loaded,
        owned: single_host.subsystems.supervisor.owned,
        health_state: snapshot.health_state.clone(),
        desired_running: snapshot.desired_running,
        error,
    }
}

fn inspect_broker_preflight(
    config_dir: &Path,
    broker: &single_host::BrokerInventory,
) -> BrokerPreflightInventory {
    let broker_file = tcc_broker::broker_path(config_dir);
    let (_, binary_sha256, _, binary_error) =
        inspect_streaming_digest(&broker_file, MAX_BROKER_BYTES);
    let metadata_file = tcc_broker::broker_metadata_path(config_dir);
    let (metadata_present, metadata_sha256, _, metadata_error) =
        inspect_file_digest(&metadata_file, MAX_CONTROL_BYTES);
    let reason = binary_error
        .or(metadata_error)
        .or_else(|| broker.reason.clone());

    BrokerPreflightInventory {
        installed: broker.installed,
        binary_sha256,
        metadata_present,
        metadata_sha256,
        revision: broker.revision,
        candidate_revision: broker.candidate_revision,
        metadata_invalid: broker.metadata_invalid.clone(),
        identity: broker.identity.as_ref().map(CodeIdentitySummary::from),
        reason,
    }
}

fn inspect_runtime_control_files(config_dir: &Path) -> Vec<RuntimeControlFileInventory> {
    RUNTIME_CONTROL_FILES
        .iter()
        .map(|file_name| {
            let path = config_dir.join(file_name);
            match read_regular_bounded(&path, MAX_CONTROL_BYTES) {
                Ok(None) => RuntimeControlFileInventory {
                    file_name: (*file_name).to_owned(),
                    present: false,
                    sha256: None,
                    byte_len: None,
                    revision: None,
                    processed_revision: None,
                    desired_active: None,
                    active_generation: None,
                    outcome: None,
                    parse_error: None,
                },
                Ok(Some(bytes)) => {
                    let digest = sha256_hex(&bytes);
                    let byte_len = Some(bytes.len() as u64);
                    match serde_json::from_slice::<Value>(&bytes) {
                        Ok(value) if value.is_object() => RuntimeControlFileInventory {
                            file_name: (*file_name).to_owned(),
                            present: true,
                            sha256: Some(digest),
                            byte_len,
                            revision: value.get("revision").and_then(Value::as_u64),
                            processed_revision: value
                                .get("processed_revision")
                                .and_then(Value::as_u64),
                            desired_active: value
                                .get("desired_active")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            active_generation: value
                                .pointer("/manager/active_generation")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            outcome: value
                                .get("outcome")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            parse_error: None,
                        },
                        Ok(_) => RuntimeControlFileInventory {
                            file_name: (*file_name).to_owned(),
                            present: true,
                            sha256: Some(digest),
                            byte_len,
                            revision: None,
                            processed_revision: None,
                            desired_active: None,
                            active_generation: None,
                            outcome: None,
                            parse_error: Some("JSON root must be an object".to_owned()),
                        },
                        Err(error) => RuntimeControlFileInventory {
                            file_name: (*file_name).to_owned(),
                            present: true,
                            sha256: Some(digest),
                            byte_len,
                            revision: None,
                            processed_revision: None,
                            desired_active: None,
                            active_generation: None,
                            outcome: None,
                            parse_error: Some(format!("invalid JSON: {error}")),
                        },
                    }
                }
                Err(error) => RuntimeControlFileInventory {
                    file_name: (*file_name).to_owned(),
                    present: true,
                    sha256: None,
                    byte_len: None,
                    revision: None,
                    processed_revision: None,
                    desired_active: None,
                    active_generation: None,
                    outcome: None,
                    parse_error: Some(error),
                },
            }
        })
        .collect()
}

fn inspect_generation_ledger(
    config_dir: &Path,
    service_snapshot: &service_manager::ServiceArtifactSnapshot,
) -> GenerationLedgerInventory {
    let mut ledger_error = None;
    let generations_dir = config_dir.join("runtime").join("generations");
    let installed_generations = match fs::symlink_metadata(&generations_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            ledger_error = Some(format!("cannot inspect generations dir: {error}"));
            Vec::new()
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            ledger_error = Some("runtime/generations must be a real directory".to_owned());
            Vec::new()
        }
        Ok(_) => match fs::read_dir(&generations_dir) {
            Ok(entries) => {
                let mut gens = Vec::new();
                for entry in entries {
                    let Ok(entry) = entry else {
                        ledger_error = Some("cannot read runtime/generations entry".to_owned());
                        break;
                    };
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if !single_host::is_valid_managed_generation(&name) {
                        continue;
                    }
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }
                    let bin_path = path.join("herdr-mcp");
                    if fs::symlink_metadata(&bin_path).is_ok_and(|bin_meta| {
                        !bin_meta.file_type().is_symlink() && bin_meta.is_file()
                    }) {
                        gens.push(name.into_owned());
                    }
                }
                gens.sort();
                gens
            }
            Err(error) => {
                ledger_error = Some(format!("cannot read runtime/generations: {error}"));
                Vec::new()
            }
        },
    };

    let state_db_path = config_dir.join("state.db");
    let mut state_db_present = false;
    let mut ledger_active_generation = None;
    let mut ledger_active_sha256 = None;
    let mut recorded_generation_count = None;
    let mut ready_rollback_id = None;

    match fs::symlink_metadata(&state_db_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            state_db_present = true;
            if ledger_error.is_none() {
                ledger_error = Some(format!("cannot inspect state.db: {error}"));
            }
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            state_db_present = true;
            if ledger_error.is_none() {
                ledger_error = Some("state.db must be a regular file".to_owned());
            }
        }
        Ok(_) => {
            state_db_present = true;
            match read_generation_ledger_db(&state_db_path) {
                Ok(db) => {
                    ledger_active_generation = db.active_generation;
                    ledger_active_sha256 = db.active_sha256;
                    recorded_generation_count = Some(db.recorded_count);
                    ready_rollback_id = db.ready_rollback_id;
                }
                Err(error) => {
                    if ledger_error.is_none() {
                        ledger_error = Some(error);
                    }
                }
            }
        }
    }

    GenerationLedgerInventory {
        current_generation: service_snapshot.current_generation.clone(),
        current_target_present: service_snapshot.current_target_present,
        current_target_error: service_snapshot.current_target_error.clone(),
        installed_generations,
        state_db_present,
        ledger_active_generation,
        ledger_active_sha256,
        recorded_generation_count,
        ready_rollback_id,
        ledger_error,
    }
}

struct GenerationLedgerDbSnapshot {
    active_generation: Option<String>,
    active_sha256: Option<String>,
    recorded_count: u64,
    ready_rollback_id: Option<String>,
}

fn read_generation_ledger_db(state_db_path: &Path) -> Result<GenerationLedgerDbSnapshot, String> {
    let conn = Connection::open_with_flags(state_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("cannot open state.db read-only: {error}"))?;

    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name IN ('runtime_generations', 'service_rollbacks')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("cannot inspect state.db schema: {error}"))?;
    if table_count != 2 {
        return Err(
            "state.db is missing runtime_generations or service_rollbacks table".to_owned(),
        );
    }

    let recorded_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM runtime_generations", [], |row| {
            row.get(0)
        })
        .map_err(|error| format!("cannot count runtime_generations: {error}"))?;
    let active: Option<(String, String)> = conn
        .query_row(
            "SELECT generation_id, sha256 FROM runtime_generations WHERE state = 'active' LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let ready_rollback_id: Option<String> = conn
        .query_row(
            "SELECT rollback_id FROM service_rollbacks WHERE state = 'ready' ORDER BY created_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .ok();

    Ok(GenerationLedgerDbSnapshot {
        active_generation: active.as_ref().map(|(id, _)| id.clone()),
        active_sha256: active.map(|(_, sha)| sha),
        recorded_count: u64::try_from(recorded_count).unwrap_or(0),
        ready_rollback_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_preflight_issues(
    owner_mode: HostOwnerMode,
    server_plist: &PlistArtifactInventory,
    watchdog_plist: &OptionalPlistInventory,
    link_prod_plist: &LinkPlistInventory,
    legacy_link_plist: &OptionalLinkPlistInventory,
    supervisor_plist: &SupervisorArtifactInventory,
    broker: &BrokerPreflightInventory,
    runtime_control_files: &[RuntimeControlFileInventory],
    generation_ledger: &GenerationLedgerInventory,
) -> Vec<String> {
    let mut issues = Vec::new();
    match owner_mode {
        HostOwnerMode::SeparateLaunchAgents => {}
        HostOwnerMode::SingleHost => {
            issues.push("owner_mode_already_single_host".to_owned());
        }
        HostOwnerMode::Mixed => issues.push("owner_mode_mixed".to_owned()),
        HostOwnerMode::Absent => issues.push("owner_mode_absent".to_owned()),
        HostOwnerMode::Unknown => issues.push("owner_mode_unknown".to_owned()),
    }

    if server_plist.error.is_some() {
        issues.push("server_plist_unreadable".to_owned());
    } else if !server_plist.present {
        issues.push("server_plist_missing".to_owned());
    } else if server_plist.owned != Some(true) || server_plist.implementation != "rust" {
        issues.push("server_plist_not_owned_by_rust".to_owned());
    } else if server_plist.host_owner_marker.as_deref() == Some(SINGLE_HOST_OWNER_MARKER) {
        issues.push("server_plist_already_single_host".to_owned());
    }

    if watchdog_plist.error.is_some() {
        issues.push("watchdog_plist_unreadable".to_owned());
    }
    if link_prod_plist.error.is_some() {
        issues.push("link_plist_unreadable".to_owned());
    }
    if legacy_link_plist.error.is_some() {
        issues.push("legacy_link_plist_unreadable".to_owned());
    }
    if supervisor_plist.error.is_some() {
        issues.push("supervisor_plist_unreadable".to_owned());
    }

    if broker.metadata_invalid.is_some()
        || broker
            .reason
            .as_deref()
            .is_some_and(|reason| reason != "broker_missing")
    {
        issues.push("broker_artifact_invalid".to_owned());
    }

    for file in runtime_control_files {
        if file.parse_error.is_some() {
            issues.push(format!("runtime_control_corrupt:{}", file.file_name));
        }
    }

    if generation_ledger.current_target_error.is_some() {
        issues.push("runtime_current_invalid".to_owned());
    } else if generation_ledger.current_generation.is_none() {
        issues.push("runtime_current_missing".to_owned());
    }
    if generation_ledger.ledger_error.is_some() {
        issues.push("generation_ledger_unreadable".to_owned());
    }
    if let (Some(current), Some(ledger_active)) = (
        generation_ledger.current_generation.as_deref(),
        generation_ledger.ledger_active_generation.as_deref(),
    ) && current != ledger_active
    {
        issues.push("generation_ledger_mismatch".to_owned());
    }

    issues
}

/// Durable step executor for [`MigrationJournal`].
/// Every mutating method requires a matching [`MutationLeaseGuard`], validates
/// all [`MigrationJournal`] invariants, and fsyncs journal/pointer writes.
#[cfg_attr(not(test), allow(dead_code))] // P1-4D/P1-4F migration execution seam
pub(crate) struct MigrationJournalExecutor;

#[cfg_attr(not(test), allow(dead_code))]
impl MigrationJournalExecutor {
    pub(crate) fn inspect_resume_state(config_dir: &Path) -> ResumeDecision {
        inspect_resume_state(config_dir)
    }

    pub(crate) fn open_planned(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        target_generation: &str,
        inventory: &PreflightInventory,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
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

        match inspect_resume_state(config_dir) {
            ResumeDecision::None | ResumeDecision::RolledBack { .. } => {}
            ResumeDecision::Blocked { reason, detail, .. } => {
                return Err(format!(
                    "cannot open new migration journal while existing state is blocked ({reason}): {detail}"
                ));
            }
            ResumeDecision::AlreadyCommitted { migration_id, .. } => {
                return Err(format!("migration '{migration_id}' is already committed"));
            }
            ResumeDecision::Resumable { migration_id, .. }
            | ResumeDecision::AwaitingTccAuthorization { migration_id, .. }
            | ResumeDecision::InterruptedPreCutover { migration_id, .. } => {
                return Err(format!(
                    "active migration journal '{migration_id}' already exists; resume or roll it back before opening another"
                ));
            }
        }

        let migration_id = generate_migration_id(now_ms)?;
        let steps = CANONICAL_STEPS
            .iter()
            .map(|step| MigrationStepRecord {
                step: *step,
                status: MigrationStepStatus::Pending,
                started_at_ms: None,
                completed_at_ms: None,
                detail: None,
                rollback_checkpoint: None,
            })
            .collect();

        let journal = MigrationJournal {
            schema_version: MIGRATION_JOURNAL_SCHEMA_VERSION,
            migration_id: migration_id.clone(),
            from_mode: HostOwnerMode::SeparateLaunchAgents,
            to_mode: HostOwnerMode::SingleHost,
            target_generation: target_generation.to_owned(),
            state: MigrationJournalState::Planned,
            cutover_committed: false,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            steps,
            rollback: RollbackMarkers {
                previous_generation,
                previous_owner_mode: inventory.owner_mode,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: inventory.broker.revision,
                reauthorization_may_be_required: true,
                legacy_four_process_restore_allowed: true,
            },
        };
        journal.validate().map_err(|errors| {
            format!("invalid planned migration journal: {}", errors.join("; "))
        })?;

        let persisted = PersistedMigrationJournal {
            journal,
            preflight_inventory: Some(inventory.clone()),
        };

        let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
        let journal_file = journal_filename(&migration_id);
        write_persisted_journal(config_dir, &migration_dir.join(&journal_file), &persisted)?;
        let pointer = ActiveJournalPointer {
            schema_version: ACTIVE_JOURNAL_SCHEMA_VERSION,
            migration_id,
            journal_file,
        };
        let pointer_bytes = serde_json::to_vec_pretty(&pointer)
            .map_err(|error| format!("cannot encode active migration pointer: {error}"))?;
        atomic_write_fsynced(
            config_dir,
            &migration_dir.join(ACTIVE_JOURNAL_FILE),
            &pointer_bytes,
        )?;
        Ok(persisted)
    }

    pub(crate) fn begin_step(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        step: MigrationStepKind,
        rollback_checkpoint: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;

        match persisted.journal.state {
            MigrationJournalState::Planned | MigrationJournalState::InProgress => {}
            MigrationJournalState::AwaitingTccAuthorization
                if step == MigrationStepKind::VerifyTccAuthorization => {}
            other => {
                return Err(format!(
                    "cannot begin step {step:?} when journal state is {other:?}"
                ));
            }
        }
        if let Some(active) = persisted
            .journal
            .steps
            .iter()
            .find(|record| record.status == MigrationStepStatus::InProgress)
        {
            return Err(format!(
                "cannot begin step {step:?} while step {:?} is still in_progress",
                active.step
            ));
        }

        let target_idx = step_index(&persisted.journal.steps, step)?;
        if persisted.journal.steps[target_idx].status != MigrationStepStatus::Pending {
            return Err(format!(
                "step {step:?} is {:?}, expected pending",
                persisted.journal.steps[target_idx].status
            ));
        }
        if persisted.journal.steps[..target_idx].iter().any(|record| {
            !matches!(
                record.status,
                MigrationStepStatus::Completed | MigrationStepStatus::Skipped
            )
        }) {
            return Err(format!(
                "cannot begin step {step:?} while prior steps remain unfinished"
            ));
        }
        if step == MigrationStepKind::CutoverServices {
            let tcc_done = persisted.journal.steps.iter().any(|record| {
                record.step == MigrationStepKind::VerifyTccAuthorization
                    && record.status == MigrationStepStatus::Completed
            });
            if !tcc_done {
                return Err(
                    "cutover_services requires verify_tcc_authorization to be completed first"
                        .to_owned(),
                );
            }
        }

        let record = &mut persisted.journal.steps[target_idx];
        record.status = MigrationStepStatus::InProgress;
        record.started_at_ms = Some(now_ms);
        record.completed_at_ms = None;
        if rollback_checkpoint.is_some() {
            record.rollback_checkpoint = rollback_checkpoint;
        }
        persisted.journal.state = MigrationJournalState::InProgress;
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

    pub(crate) fn complete_step(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        step: MigrationStepKind,
        detail: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;

        if persisted.journal.state != MigrationJournalState::InProgress {
            return Err(format!(
                "cannot complete step {step:?} when journal state is {:?}",
                persisted.journal.state
            ));
        }
        let target_idx = step_index(&persisted.journal.steps, step)?;
        let record = &mut persisted.journal.steps[target_idx];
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
            persisted.journal.cutover_committed = true;
            persisted
                .journal
                .rollback
                .legacy_four_process_restore_allowed = false;
            persisted.journal.state = MigrationJournalState::Committed;
        }
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);

        persisted.journal.validate().map_err(|errors| {
            format!(
                "invalid migration journal completion: {}",
                errors.join("; ")
            )
        })?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }

    pub(crate) fn pause_awaiting_tcc(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        detail: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;

        if persisted.journal.cutover_committed {
            return Err("cannot pause awaiting TCC after cutover_committed=true".to_owned());
        }
        if !matches!(
            persisted.journal.state,
            MigrationJournalState::Planned
                | MigrationJournalState::InProgress
                | MigrationJournalState::AwaitingTccAuthorization
        ) {
            return Err(format!(
                "cannot pause awaiting TCC when journal state is {:?}",
                persisted.journal.state
            ));
        }
        let cutover_idx = step_index(&persisted.journal.steps, MigrationStepKind::CutoverServices)?;
        if persisted.journal.steps[cutover_idx].status != MigrationStepStatus::Pending {
            return Err("cannot pause awaiting TCC once cutover_services has started".to_owned());
        }
        let verify_idx = step_index(
            &persisted.journal.steps,
            MigrationStepKind::VerifyTccAuthorization,
        )?;
        let verify_record = &mut persisted.journal.steps[verify_idx];
        if verify_record.status == MigrationStepStatus::Completed {
            return Err("verify_tcc_authorization is already completed".to_owned());
        }
        verify_record.status = MigrationStepStatus::Pending;
        verify_record.completed_at_ms = None;
        if detail.is_some() {
            verify_record.detail = detail;
        }
        persisted.journal.state = MigrationJournalState::AwaitingTccAuthorization;
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);

        persisted.journal.validate().map_err(|errors| {
            format!("invalid awaiting TCC journal state: {}", errors.join("; "))
        })?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }

    pub(crate) fn fail_step(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        step: MigrationStepKind,
        detail: String,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;

        if persisted.journal.cutover_committed
            || matches!(
                persisted.journal.state,
                MigrationJournalState::Committed | MigrationJournalState::RolledBack
            )
        {
            return Err(format!(
                "cannot mark step {step:?} failed when journal is {:?} (cutover_committed={})",
                persisted.journal.state, persisted.journal.cutover_committed
            ));
        }
        let target_idx = step_index(&persisted.journal.steps, step)?;
        let record = &mut persisted.journal.steps[target_idx];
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
        persisted.journal.state = MigrationJournalState::Failed;
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);

        persisted
            .journal
            .validate()
            .map_err(|errors| format!("invalid failed migration journal: {}", errors.join("; ")))?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }

    pub(crate) fn mark_rolling_back(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        detail: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;
        ensure_pre_commit_abort_allowed(&persisted.journal)?;

        for record in &mut persisted.journal.steps {
            if record.status == MigrationStepStatus::InProgress {
                record.status = MigrationStepStatus::RolledBack;
                record.completed_at_ms = None;
                if let Some(ref detail_text) = detail {
                    record.detail = Some(detail_text.clone());
                }
            }
        }
        persisted.journal.state = MigrationJournalState::RollingBack;
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);

        persisted
            .journal
            .validate()
            .map_err(|errors| format!("invalid rolling_back journal: {}", errors.join("; ")))?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }

    pub(crate) fn mark_rolled_back(
        config_dir: &Path,
        lease: &MutationLeaseGuard<'_>,
        migration_id: &str,
        detail: Option<String>,
        now_ms: u64,
    ) -> Result<PersistedMigrationJournal, String> {
        lease.verify_config_dir(config_dir)?;
        let (journal_path, mut persisted) =
            load_active_journal_for_mutation(config_dir, migration_id)?;
        ensure_pre_commit_abort_allowed(&persisted.journal)?;
        if persisted.journal.state != MigrationJournalState::RollingBack {
            return Err(format!(
                "mark_rolled_back requires journal state rolling_back (found {:?})",
                persisted.journal.state
            ));
        }

        for record in &mut persisted.journal.steps {
            if record.step != MigrationStepKind::Inventory
                && matches!(
                    record.status,
                    MigrationStepStatus::InProgress
                        | MigrationStepStatus::Completed
                        | MigrationStepStatus::Failed
                )
            {
                record.status = MigrationStepStatus::RolledBack;
                record.completed_at_ms = None;
                if let Some(ref detail_text) = detail {
                    record.detail = Some(detail_text.clone());
                }
            }
        }
        persisted.journal.state = MigrationJournalState::RolledBack;
        persisted.journal.updated_at_ms = now_ms.max(persisted.journal.created_at_ms);

        persisted
            .journal
            .validate()
            .map_err(|errors| format!("invalid rolled_back journal: {}", errors.join("; ")))?;
        write_persisted_journal(config_dir, &journal_path, &persisted)?;
        Ok(persisted)
    }
}

fn ensure_pre_commit_abort_allowed(journal: &MigrationJournal) -> Result<(), String> {
    if journal.cutover_committed
        || !journal.rollback.legacy_four_process_restore_allowed
        || journal.state == MigrationJournalState::Committed
    {
        return Err(
            "post-commit reverse migration is not permitted via pre-commit abort".to_owned(),
        );
    }
    if journal.state == MigrationJournalState::RolledBack {
        return Err("migration journal is already rolled_back".to_owned());
    }
    Ok(())
}

fn step_index(steps: &[MigrationStepRecord], step: MigrationStepKind) -> Result<usize, String> {
    steps
        .iter()
        .position(|record| record.step == step)
        .ok_or_else(|| format!("migration journal is missing step {step:?}"))
}

fn load_active_journal_for_mutation(
    config_dir: &Path,
    migration_id: &str,
) -> Result<(PathBuf, PersistedMigrationJournal), String> {
    if !single_host::is_safe_identifier(migration_id) {
        return Err("invalid migration_id".to_owned());
    }
    let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
    let pointer_path = migration_dir.join(ACTIVE_JOURNAL_FILE);
    let pointer_bytes = read_regular_bounded(&pointer_path, MAX_JOURNAL_BYTES)?
        .ok_or_else(|| "active-journal.json is missing".to_owned())?;
    let pointer: ActiveJournalPointer = serde_json::from_slice(&pointer_bytes)
        .map_err(|error| format!("active-journal.json is corrupt: {error}"))?;
    if pointer.schema_version != ACTIVE_JOURNAL_SCHEMA_VERSION
        || pointer.migration_id != migration_id
        || pointer.journal_file != journal_filename(migration_id)
    {
        return Err("active-journal.json does not match requested migration_id".to_owned());
    }
    let journal_path = migration_dir.join(&pointer.journal_file);
    let journal_bytes = read_regular_bounded(&journal_path, MAX_JOURNAL_BYTES)?
        .ok_or_else(|| "migration journal file is missing".to_owned())?;
    let persisted = PersistedMigrationJournal::parse_and_validate(&journal_bytes)?;
    if persisted.journal.migration_id != migration_id {
        return Err("migration journal id mismatch".to_owned());
    }
    Ok((journal_path, persisted))
}

fn write_persisted_journal(
    config_dir: &Path,
    path: &Path,
    persisted: &PersistedMigrationJournal,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(persisted)
        .map_err(|error| format!("cannot encode migration journal: {error}"))?;
    bytes.push(b'\n');
    atomic_write_fsynced(config_dir, path, &bytes)
}

fn journal_filename(migration_id: &str) -> String {
    format!("{JOURNAL_FILE_PREFIX}{migration_id}{JOURNAL_FILE_SUFFIX}")
}

#[cfg_attr(not(test), allow(dead_code))]
fn generate_migration_id(now_ms: u64) -> Result<String, String> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|error| format!("cannot generate random migration id: {error}"))?;
    let id = format!(
        "mig-{now_ms}-{}-{}",
        std::process::id(),
        hex_encode(&random)
    );
    if !single_host::is_safe_identifier(&id) {
        return Err("generated migration id failed safety validation".to_owned());
    }
    Ok(id)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn inspect_file_digest(
    path: &Path,
    max_bytes: usize,
) -> (bool, Option<String>, Option<u64>, Option<String>) {
    match read_regular_bounded(path, max_bytes) {
        Ok(None) => (false, None, None, None),
        Ok(Some(bytes)) => {
            let len = bytes.len() as u64;
            (true, Some(sha256_hex(&bytes)), Some(len), None)
        }
        Err(error) => (true, None, None, Some(error)),
    }
}

fn inspect_streaming_digest(
    path: &Path,
    max_bytes: u64,
) -> (bool, Option<String>, Option<u64>, Option<String>) {
    use std::io::Read;

    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (false, None, None, None);
        }
        Err(error) => {
            return (
                true,
                None,
                None,
                Some(format!("cannot inspect {}: {error}", path.display())),
            );
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return (
            true,
            None,
            None,
            Some(format!("{} must be a regular file", path.display())),
        );
    }
    let byte_len = metadata.len();
    if byte_len > max_bytes {
        return (
            true,
            None,
            None,
            Some(format!("{} exceeds {max_bytes} bytes", path.display())),
        );
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return (
                true,
                None,
                None,
                Some(format!("cannot open {}: {error}", path.display())),
            );
        }
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(error) => {
                return (
                    true,
                    None,
                    None,
                    Some(format!("cannot read {}: {error}", path.display())),
                );
            }
        }
    }
    (
        true,
        Some(hex_encode(&hasher.finalize())),
        Some(byte_len),
        None,
    )
}

fn validate_plist_dict(bytes: &[u8], label: &str) -> Result<(), String> {
    let value = plist::Value::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("cannot parse {label}: {error}"))?;
    if value.as_dictionary().is_none() {
        return Err(format!("{label} root is not a dictionary"));
    }
    Ok(())
}

fn read_regular_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(format!("{} exceeds {max_bytes} bytes", path.display()));
    }
    fs::read(path)
        .map(Some)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn ensure_secure_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!("{} must be a real directory", dir.display()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)
                .map_err(|create_err| format!("cannot create {}: {create_err}", dir.display()))?;
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", dir.display())),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot secure {}: {error}", dir.display()))?;
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn atomic_write_fsynced(config_dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    ensure_secure_dir(config_dir)?;
    let parent = path
        .parent()
        .ok_or_else(|| "migration artifact path must have a parent directory".to_owned())?;
    ensure_secure_dir(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(format!("refusing to replace symlink {}", path.display()));
    }

    let mut random = [0u8; 6];
    getrandom::fill(&mut random)
        .map_err(|error| format!("cannot generate temp filename suffix: {error}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "migration artifact path missing filename".to_owned())?;
    let tmp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        hex_encode(&random)
    ));

    let write_res = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|error| format!("cannot create temp file {}: {error}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("cannot write temp file {}: {error}", tmp.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync temp file {}: {error}", tmp.display()))?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }

    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "cannot atomically replace {}: {error}",
            path.display()
        ));
    }

    #[cfg(unix)]
    {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| {
                format!(
                    "cannot sync migration directory {}: {error}",
                    parent.display()
                )
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos_permissions::{PermissionReport, PermissionState};
    use crate::macos_privacy::DocumentsPermission;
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

    fn synthetic_valid_inventory(previous_generation: &str) -> PreflightInventory {
        PreflightInventory {
            captured_at_ms: 1_700_000_000_000,
            platform: std::env::consts::OS.to_owned(),
            owner_mode: HostOwnerMode::SeparateLaunchAgents,
            server_plist: PlistArtifactInventory {
                label: crate::instance::DEFAULT_SERVICE_LABEL.to_owned(),
                present: true,
                sha256: Some("aa".repeat(32)),
                byte_len: Some(256),
                loaded: Some(true),
                implementation: "rust".to_owned(),
                owned: Some(true),
                host_owner_marker: None,
                plist_generation: Some(previous_generation.to_owned()),
                error: None,
            },
            watchdog_plist: OptionalPlistInventory {
                label: "dev.herdr-mcp.watchdog".to_owned(),
                present: false,
                sha256: None,
                byte_len: None,
                loaded: Some(false),
                error: None,
            },
            link_prod_plist: LinkPlistInventory {
                label: LINK_PROD_LABEL.to_owned(),
                present: true,
                sha256: Some("bb".repeat(32)),
                byte_len: Some(256),
                loaded: Some(true),
                implementation: "rust".to_owned(),
                owned: Some(true),
                device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
                control_path: None,
                status_path: None,
                plist_generation: Some(previous_generation.to_owned()),
                error: None,
            },
            legacy_link_plist: OptionalLinkPlistInventory {
                label: LINK_LABEL.to_owned(),
                present: false,
                sha256: None,
                implementation: "absent".to_owned(),
                error: None,
            },
            supervisor_plist: SupervisorArtifactInventory {
                label: herdr_supervisor::LABEL.to_owned(),
                present: true,
                sha256: Some("cc".repeat(32)),
                byte_len: Some(256),
                loaded: Some(true),
                owned: Some(true),
                health_state: Some("healthy".to_owned()),
                desired_running: Some(true),
                error: None,
            },
            broker: BrokerPreflightInventory {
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
            generation_ledger: GenerationLedgerInventory {
                current_generation: Some(previous_generation.to_owned()),
                current_target_present: true,
                current_target_error: None,
                installed_generations: vec![previous_generation.to_owned()],
                state_db_present: false,
                ledger_active_generation: None,
                ledger_active_sha256: None,
                recorded_generation_count: None,
                ready_rollback_id: None,
                ledger_error: None,
            },
            tcc: TccPreflightSnapshot {
                authorization_state: TccAuthorizationState::Granted,
                ready: true,
                authorization_required: false,
                code_identity: None,
                runtime_code_identity: None,
                probe: Some("ok".to_owned()),
                probed_at_ms: Some(1_700_000_000_000),
                reason: None,
                next_action: None,
            },
            preflight_ok: true,
            preflight_issues: Vec::new(),
        }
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

        let inventory = capture_preflight_inventory(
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

        let lease = MigrationMutationLease::acquire(&config_dir).unwrap();
        let guard = MutationLeaseGuard::Migration(&lease);
        let id_a = generate_migration_id(1_700_000_001_000).unwrap();
        let id_b = generate_migration_id(1_700_000_001_000).unwrap();
        assert_ne!(id_a, id_b);

        let persisted = MigrationJournalExecutor::open_planned(
            &config_dir,
            &guard,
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
        let dup_err = MigrationJournalExecutor::open_planned(
            &config_dir,
            &guard,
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
        let inventory = capture_preflight_inventory(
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
        assert!(
            inventory
                .preflight_issues
                .iter()
                .any(|issue| issue == "runtime_current_missing")
        );

        let lease = MigrationMutationLease::acquire(&config_dir).unwrap();
        let guard = MutationLeaseGuard::Migration(&lease);
        let open_err = MigrationJournalExecutor::open_planned(
            &config_dir,
            &guard,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_001_000,
        )
        .unwrap_err();
        assert!(open_err.contains("blocking issues"));
        assert!(!config_dir.join(MIGRATION_DIR_NAME).exists());

        // Orphan journal file without active pointer -> blocked + unreadable without path leak.
        let migration_dir = config_dir.join(MIGRATION_DIR_NAME);
        fs::create_dir_all(&migration_dir).unwrap();
        fs::write(migration_dir.join("migration-journal-orphan.json"), b"{}").unwrap();
        let orphan_state = inspect_resume_state(&config_dir);
        assert!(matches!(
            orphan_state,
            ResumeDecision::Blocked {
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

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migration_mutation_lease_blocks_concurrent_holder_and_wrong_dir() {
        let root = unique_temp_dir("herdr-p14b-lease");
        let dir_a = root.join("cfg-a");
        let dir_b = root.join("cfg-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let lease_a = MigrationMutationLease::acquire(&dir_a).unwrap();
        let err = MigrationMutationLease::acquire(&dir_a)
            .err()
            .expect("concurrent lease acquisition in same dir must fail");
        assert!(err.contains("another service mutation is in progress"));

        let lease_b = MigrationMutationLease::acquire(&dir_b).unwrap();
        let wrong_guard = MutationLeaseGuard::Migration(&lease_b);
        let inv = synthetic_valid_inventory("rust-0123456789abcdef");
        let mismatch_err = MigrationJournalExecutor::open_planned(
            &dir_a,
            &wrong_guard,
            "rust-fedcba9876543210",
            &inv,
            1_700_000_000_000,
        )
        .unwrap_err();
        assert!(mismatch_err.contains("does not match target config_dir"));

        drop(lease_a);
        let reacquired = MigrationMutationLease::acquire(&dir_a).unwrap();
        drop(reacquired);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_journal_resume_and_post_commit_guard_fail_closed() {
        let root = unique_temp_dir("herdr-p14b-resume");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();

        let lease = MigrationMutationLease::acquire(&config_dir).unwrap();
        let guard = MutationLeaseGuard::Migration(&lease);
        let inventory = synthetic_valid_inventory("rust-0123456789abcdef");

        // 1. Open -> complete Inventory & StageGeneration -> resumable at StageHostService.
        let opened = MigrationJournalExecutor::open_planned(
            &config_dir,
            &guard,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_000_000,
        )
        .unwrap();
        let mig_id = opened.journal.migration_id;

        for step in [
            MigrationStepKind::Inventory,
            MigrationStepKind::StageGeneration,
        ] {
            MigrationJournalExecutor::begin_step(
                &config_dir,
                &guard,
                &mig_id,
                step,
                None,
                1_700_000_001_000,
            )
            .unwrap();
            MigrationJournalExecutor::complete_step(
                &config_dir,
                &guard,
                &mig_id,
                step,
                None,
                1_700_000_002_000,
            )
            .unwrap();
        }
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&config_dir),
            ResumeDecision::Resumable {
                next_step: MigrationStepKind::StageHostService,
                ..
            }
        ));

        // 2. Interrupt during StageHostService -> InterruptedPreCutover, projected in doctor.
        MigrationJournalExecutor::begin_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::StageHostService,
            Some("remove_staged_host_plist".to_owned()),
            1_700_000_003_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&config_dir),
            ResumeDecision::InterruptedPreCutover {
                interrupted_step: MigrationStepKind::StageHostService,
                pre_commit_abort_allowed: true,
                ..
            }
        ));
        let summary = probe_doctor_summary(&config_dir);
        assert_eq!(summary.status, "observed");
        assert_eq!(summary.resume_status, Some("interrupted_pre_cutover"));
        assert_eq!(
            summary.interrupted_step,
            Some(MigrationStepKind::StageHostService)
        );

        // Recover pre-cutover step, pause for TCC, verify CutoverServices cannot skip TCC.
        MigrationJournalExecutor::complete_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::StageHostService,
            None,
            1_700_000_004_000,
        )
        .unwrap();
        MigrationJournalExecutor::pause_awaiting_tcc(
            &config_dir,
            &guard,
            &mig_id,
            Some("awaiting_owner_click".to_owned()),
            1_700_000_005_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&config_dir),
            ResumeDecision::AwaitingTccAuthorization { .. }
        ));
        let skip_err = MigrationJournalExecutor::begin_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::CutoverServices,
            None,
            1_700_000_006_000,
        )
        .unwrap_err();
        assert!(skip_err.contains("AwaitingTccAuthorization"));

        // 3. Complete VerifyTccAuthorization, begin CutoverServices -> destructive interruption blocks.
        MigrationJournalExecutor::begin_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::VerifyTccAuthorization,
            None,
            1_700_000_007_000,
        )
        .unwrap();
        MigrationJournalExecutor::complete_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::VerifyTccAuthorization,
            Some("granted".to_owned()),
            1_700_000_008_000,
        )
        .unwrap();
        MigrationJournalExecutor::begin_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::CutoverServices,
            Some("restore_four_process_plists".to_owned()),
            1_700_000_009_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&config_dir),
            ResumeDecision::Blocked {
                reason: "interrupted_during_destructive_cutover",
                interrupted_step: Some(MigrationStepKind::CutoverServices),
                pre_commit_abort_allowed: Some(true),
                ..
            }
        ));

        // 4. Complete CutoverServices & VerifyPostCutover -> Committed; pre-commit abort now refused.
        MigrationJournalExecutor::complete_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::CutoverServices,
            None,
            1_700_000_010_000,
        )
        .unwrap();
        MigrationJournalExecutor::begin_step(
            &config_dir,
            &guard,
            &mig_id,
            MigrationStepKind::VerifyPostCutover,
            None,
            1_700_000_011_000,
        )
        .unwrap();
        let committed = MigrationJournalExecutor::complete_step(
            &config_dir,
            &guard,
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
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&config_dir),
            ResumeDecision::AlreadyCommitted { .. }
        ));
        let abort_err = MigrationJournalExecutor::mark_rolling_back(
            &config_dir,
            &guard,
            &mig_id,
            Some("should_be_refused".to_owned()),
            1_700_000_013_000,
        )
        .unwrap_err();
        assert!(abort_err.contains("not permitted"));

        // 5. Separate pre-commit rollback flow succeeds on an uncommitted journal.
        let cfg_rb = root.join("cfg-rb");
        fs::create_dir_all(&cfg_rb).unwrap();
        let lease_rb = MigrationMutationLease::acquire(&cfg_rb).unwrap();
        let guard_rb = MutationLeaseGuard::Migration(&lease_rb);
        let rb_opened = MigrationJournalExecutor::open_planned(
            &cfg_rb,
            &guard_rb,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_000_000,
        )
        .unwrap();
        MigrationJournalExecutor::begin_step(
            &cfg_rb,
            &guard_rb,
            &rb_opened.journal.migration_id,
            MigrationStepKind::Inventory,
            None,
            1_700_000_001_000,
        )
        .unwrap();
        MigrationJournalExecutor::mark_rolling_back(
            &cfg_rb,
            &guard_rb,
            &rb_opened.journal.migration_id,
            Some("aborted_pre_cutover".to_owned()),
            1_700_000_002_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&cfg_rb),
            ResumeDecision::Blocked {
                reason: "migration_rollback_interrupted",
                ..
            }
        ));
        MigrationJournalExecutor::mark_rolled_back(
            &cfg_rb,
            &guard_rb,
            &rb_opened.journal.migration_id,
            Some("restored".to_owned()),
            1_700_000_003_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&cfg_rb),
            ResumeDecision::RolledBack { .. }
        ));

        // 6. Step failure blocks further progression until explicitly aborted pre-commit.
        let failed_opened = MigrationJournalExecutor::open_planned(
            &cfg_rb,
            &guard_rb,
            "rust-fedcba9876543210",
            &inventory,
            1_700_000_004_000,
        )
        .unwrap();
        MigrationJournalExecutor::fail_step(
            &cfg_rb,
            &guard_rb,
            &failed_opened.journal.migration_id,
            MigrationStepKind::Inventory,
            "simulated_inventory_failure".to_owned(),
            1_700_000_005_000,
        )
        .unwrap();
        assert!(matches!(
            MigrationJournalExecutor::inspect_resume_state(&cfg_rb),
            ResumeDecision::Blocked {
                reason: "migration_failed_requires_resolution",
                interrupted_step: Some(MigrationStepKind::Inventory),
                ..
            }
        ));

        let _ = fs::remove_dir_all(&root);
    }
}
