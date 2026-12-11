//! Read-only single-host facts, inventory, and migration journal model (P1-0).
//!
//! This module defines the data model and read-only inventory projection that
//! later P1 slices build on. It never mutates launchd, plists, `runtime/current`,
//! TCC permissions, credentials, or production state, and it never executes
//! migration journal steps.

use crate::config::{Config, normalize_device_id};
use crate::herdr_supervisor;
use crate::instance::InstanceId;
use crate::link::ownership::{self as link_ownership, LINK_PROD_LABEL, LinkImplementation};
use crate::link::telemetry as link_telemetry;
#[cfg(any(target_os = "macos", test))]
use crate::macos_permissions::authorization_required;
use crate::macos_permissions::{PermissionReport, PermissionState};
use crate::macos_privacy::DocumentsPermission;
use crate::paths::RuntimePaths;
use crate::service_manager::{self, ServiceLayout};
use crate::tcc_auth::{self, RuntimeCodeIdentity, RuntimeTccAuthSnapshot};
use crate::tcc_broker::{self, BrokerCodeIdentity};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Schema version for [`SingleHostState`].
pub const SINGLE_HOST_STATE_SCHEMA_VERSION: u32 = 1;
/// Schema version for [`MigrationJournal`].
pub const MIGRATION_JOURNAL_SCHEMA_VERSION: u32 = 1;

/// Top-level ownership topology across MCP, Link, supervisor, and TCC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOwnerMode {
    /// Legacy 4-process topology: separate LaunchAgents plus stable TCC broker.
    SeparateLaunchAgents,
    SeparateLinuxOwners,
    /// Legacy Windows topology: separate runtime and Link process records.
    SeparateWindowsOwners,
    /// Target P1 topology: one long-lived host owns all four subsystems.
    SingleHost,
    /// Partial or split ownership (e.g. mid-migration or mixed legacy/host).
    Mixed,
    /// No managed owner artifacts observed.
    Absent,
    /// Ownership could not be determined fail-closed (e.g. unreadable plist).
    Unknown,
}

/// Per-subsystem owner classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubsystemOwner {
    SeparateLaunchAgent,
    SeparateBroker,
    SingleHost,
    LegacyNode,
    Unmanaged,
    Absent,
    Unknown,
}

/// Explicit owner marker recording both overall topology and per-subsystem owners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerMarker {
    pub mode: HostOwnerMode,
    pub mcp: SubsystemOwner,
    pub link: SubsystemOwner,
    pub supervisor: SubsystemOwner,
    pub tcc: SubsystemOwner,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Fail-closed subsystem health classification.
/// `Unknown` is never promoted to `Ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubsystemHealthState {
    Ready,
    Degraded,
    Stopped,
    Absent,
    Unknown,
}

/// Per-subsystem read-only health and ownership facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemHealth {
    pub state: SubsystemHealthState,
    pub loaded: Option<bool>,
    pub running: Option<bool>,
    pub owned: Option<bool>,
    pub owner: SubsystemOwner,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Per-subsystem inventory for the four processes converging into single-host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemsHealth {
    pub mcp: SubsystemHealth,
    pub link: SubsystemHealth,
    pub supervisor: SubsystemHealth,
    pub tcc: SubsystemHealth,
}

/// TCC authorization verdict. Missing or unprobed inputs stay `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccAuthorizationState {
    Granted,
    Required,
    PendingVerification,
    AuthorizationLost,
    Unknown,
    NotApplicable,
}

impl TccAuthorizationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Required => "required",
            Self::PendingVerification => "pending_verification",
            Self::AuthorizationLost => "authorization_lost",
            Self::Unknown => "unknown",
            Self::NotApplicable => "not_applicable",
        }
    }

    pub fn requires_authorization(self) -> bool {
        matches!(
            self,
            Self::Required | Self::PendingVerification | Self::AuthorizationLost
        )
    }
}

/// Read-only facts about the stable TCC broker, reusing [`tcc_broker::BrokerCodeIdentity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrokerInventory {
    pub installed: bool,
    pub revision: Option<u32>,
    pub candidate_revision: u32,
    pub update_available: bool,
    pub update_requires_reauthorization: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_invalid: Option<String>,
    #[serde(serialize_with = "serialize_option_code_identity")]
    pub identity: Option<BrokerCodeIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Read-only TCC authorization and runtime code-identity facts.
///
/// The same shape is persisted in the migration preflight inventory, so it is
/// both serialized (redacted identity projection) and deserialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TccInventory {
    pub authorization_state: TccAuthorizationState,
    /// Strictly `authorization_state == Granted`; `Unknown` is never ready.
    pub ready: bool,
    pub authorization_required: bool,
    #[serde(serialize_with = "serialize_option_code_identity", default)]
    pub code_identity: Option<BrokerCodeIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_code_identity: Option<RuntimeCodeIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_identity_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

/// Top-level read-only single-host inventory snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SingleHostState {
    pub schema_version: u32,
    pub platform: &'static str,
    /// PID of the running single-host process when observed via live `/health`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
    pub owner: OwnerMarker,
    pub subsystems: SubsystemsHealth,
    pub active_generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_generation_reason: Option<String>,
    /// Non-secret enrolled Link device id (`dev_...`), never credentials.
    pub link_device_id: Option<String>,
    pub broker: BrokerInventory,
    pub tcc: TccInventory,
    pub migration_journal: crate::migration_journal::MigrationJournalSummary,
}

/// Live single-host subsystem snapshot returned inside `GET /health` by
/// `herdr-mcp host run` (P1-1).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct LiveSingleHostSubsystem {
    pub(crate) state: SubsystemHealthState,
    pub(crate) running: bool,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct LiveSingleHostSubsystems {
    pub(crate) mcp: LiveSingleHostSubsystem,
    pub(crate) link: LiveSingleHostSubsystem,
    pub(crate) supervisor: LiveSingleHostSubsystem,
    pub(crate) tcc: LiveSingleHostSubsystem,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct LiveSingleHostHealth {
    pub(crate) pid: u32,
    pub(crate) subsystems: LiveSingleHostSubsystems,
}

pub(crate) fn serialize_option_code_identity<S>(
    identity: &Option<BrokerCodeIdentity>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match identity {
        None => serializer.serialize_none(),
        Some(identity) => {
            struct CodeIdentityView<'a>(&'a BrokerCodeIdentity);
            impl Serialize for CodeIdentityView<'_> {
                fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
                where
                    S: Serializer,
                {
                    let mut state = serializer.serialize_struct("BrokerCodeIdentity", 3)?;
                    state.serialize_field("mode", &self.0.mode)?;
                    state.serialize_field("identifier", &self.0.identifier)?;
                    state.serialize_field("team", &self.0.team)?;
                    state.end()
                }
            }
            serializer.serialize_some(&CodeIdentityView(identity))
        }
    }
}

/// Lifecycle state of a 4-process -> single-host migration journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationJournalState {
    Planned,
    InProgress,
    AwaitingTccAuthorization,
    Committed,
    RollingBack,
    RolledBack,
    Failed,
}

/// Ordered migration steps matching P1-design §4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStepKind {
    Inventory,
    StageGeneration,
    StageHostService,
    VerifyTccAuthorization,
    CutoverServices,
    VerifyPostCutover,
}

impl MigrationStepKind {
    fn ordinal(self) -> u8 {
        match self {
            Self::Inventory => 0,
            Self::StageGeneration => 1,
            Self::StageHostService => 2,
            Self::VerifyTccAuthorization => 3,
            Self::CutoverServices => 4,
            Self::VerifyPostCutover => 5,
        }
    }
}

/// Execution status of one migration journal step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStepStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    RolledBack,
    Skipped,
}

/// Persisted record for a single migration step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationStepRecord {
    pub step: MigrationStepKind,
    pub status: MigrationStepStatus,
    pub started_at_ms: Option<u64>,
    pub completed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Rollback marker naming what must be undone if this step was applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_checkpoint: Option<String>,
}

/// Rollback markers retained across a 4-process -> single-host migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackMarkers {
    pub previous_generation: String,
    pub previous_owner_mode: HostOwnerMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_server_plist_backup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_link_plist_backup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_supervisor_plist_backup: Option<String>,
    pub previous_broker_revision: Option<u32>,
    /// True when rolling back across a TCC identity boundary may require user
    /// reauthorization on macOS.
    pub reauthorization_may_be_required: bool,
    /// Legacy 4-process plist restore is permitted ONLY while single-host
    /// cutover has not yet committed.
    pub legacy_four_process_restore_allowed: bool,
}

/// Migration journal format (old 4-process -> single-host).
///
/// Type, serialization, and validation only in P1-0; nothing executes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationJournal {
    pub schema_version: u32,
    pub migration_id: String,
    pub from_mode: HostOwnerMode,
    pub to_mode: HostOwnerMode,
    pub target_generation: String,
    pub state: MigrationJournalState,
    pub cutover_committed: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub steps: Vec<MigrationStepRecord>,
    pub rollback: RollbackMarkers,
}

impl MigrationJournal {
    /// Validate structural, ordering, TCC-gate, and rollback-marker invariants.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.schema_version != MIGRATION_JOURNAL_SCHEMA_VERSION {
            errors.push(format!(
                "unsupported migration journal schema_version {} (expected {MIGRATION_JOURNAL_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if !is_safe_identifier(&self.migration_id) {
            errors.push("migration_id must be a non-empty safe identifier".to_owned());
        }
        if !matches!(
            (self.from_mode, self.to_mode),
            (
                HostOwnerMode::SeparateLaunchAgents
                    | HostOwnerMode::SeparateLinuxOwners
                    | HostOwnerMode::SeparateWindowsOwners,
                HostOwnerMode::SingleHost
            ) | (
                HostOwnerMode::SingleHost,
                HostOwnerMode::SeparateLinuxOwners
                    | HostOwnerMode::SeparateLaunchAgents
                    | HostOwnerMode::SeparateWindowsOwners
            )
        ) {
            errors.push("unsupported migration owner transition".to_owned());
        }
        if !is_valid_managed_generation(&self.target_generation) {
            errors.push(format!(
                "target_generation '{}' is not a valid managed rust-* generation id",
                self.target_generation
            ));
        }
        if !is_valid_managed_generation(&self.rollback.previous_generation) {
            errors.push(format!(
                "rollback.previous_generation '{}' is not a valid managed rust-* generation id",
                self.rollback.previous_generation
            ));
        }
        if self.rollback.previous_owner_mode != self.from_mode {
            errors.push("rollback.previous_owner_mode must match from_mode".to_owned());
        }
        if self.updated_at_ms < self.created_at_ms {
            errors.push("updated_at_ms must not precede created_at_ms".to_owned());
        }
        if self.cutover_committed && self.rollback.legacy_four_process_restore_allowed {
            errors.push(
                "legacy_four_process_restore_allowed must be false once cutover_committed is true"
                    .to_owned(),
            );
        }
        if self.steps.is_empty() {
            errors.push("steps must not be empty".to_owned());
        }

        let mut seen = BTreeSet::new();
        let mut last_ordinal: Option<u8> = None;
        let mut saw_uncompleted_prior = false;
        let mut tcc_verified = false;
        let mut cutover_completed = false;
        let mut verify_post_cutover_completed = false;

        for record in &self.steps {
            if !seen.insert(record.step) {
                errors.push(format!("duplicate migration step {:?}", record.step));
            }
            let ordinal = record.step.ordinal();
            if let Some(prev) = last_ordinal
                && ordinal < prev
            {
                errors.push(format!(
                    "migration step {:?} is out of canonical order",
                    record.step
                ));
            }
            last_ordinal = Some(ordinal);

            if let (Some(started), Some(completed)) = (record.started_at_ms, record.completed_at_ms)
                && completed < started
            {
                errors.push(format!(
                    "migration step {:?} completed_at_ms precedes started_at_ms",
                    record.step
                ));
            }
            if record.status == MigrationStepStatus::Completed && record.completed_at_ms.is_none() {
                errors.push(format!(
                    "completed migration step {:?} requires completed_at_ms",
                    record.step
                ));
            }

            let active_or_done = matches!(
                record.status,
                MigrationStepStatus::InProgress | MigrationStepStatus::Completed
            );
            if active_or_done && saw_uncompleted_prior {
                errors.push(format!(
                    "migration step {:?} cannot start or complete while a prior step is unfinished",
                    record.step
                ));
            }

            if record.step == MigrationStepKind::VerifyTccAuthorization
                && record.status == MigrationStepStatus::Completed
            {
                tcc_verified = true;
            }
            if record.step == MigrationStepKind::CutoverServices {
                if active_or_done && !tcc_verified {
                    errors.push(
                        "cutover_services requires verify_tcc_authorization to be completed first"
                            .to_owned(),
                    );
                }
                if record.status == MigrationStepStatus::Completed {
                    cutover_completed = true;
                }
            }
            if record.step == MigrationStepKind::VerifyPostCutover
                && record.status == MigrationStepStatus::Completed
            {
                verify_post_cutover_completed = true;
            }

            if !matches!(
                record.status,
                MigrationStepStatus::Completed | MigrationStepStatus::Skipped
            ) {
                saw_uncompleted_prior = true;
            }
        }

        if self.state == MigrationJournalState::Committed {
            if !self.cutover_committed {
                errors.push("committed journal must set cutover_committed=true".to_owned());
            }
            if !cutover_completed || !verify_post_cutover_completed {
                errors.push(
                    "committed journal requires cutover_services and verify_post_cutover completed"
                        .to_owned(),
                );
            }
        }
        if self.cutover_committed && !cutover_completed {
            errors.push("cutover_committed=true requires cutover_services completed".to_owned());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Parse JSON bytes and validate the resulting [`MigrationJournal`].
    #[allow(dead_code)]
    pub fn parse_and_validate(bytes: &[u8]) -> Result<Self, String> {
        let journal: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid migration journal JSON: {error}"))?;
        journal
            .validate()
            .map_err(|errors| format!("invalid migration journal: {}", errors.join("; ")))?;
        Ok(journal)
    }
}

pub(crate) fn is_safe_identifier(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed == value
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
}

pub(crate) fn is_valid_managed_generation(value: &str) -> bool {
    is_safe_identifier(value) && value.starts_with("rust-") && value.len() > "rust-".len()
}

/// Optional live probe observations injected by `doctor` or tests.
/// Anything left `None` stays `unknown` and is never promoted to ready/granted.
#[derive(Default)]
pub(crate) struct SingleHostLiveProbes<'a> {
    pub(crate) mcp_loaded: Option<bool>,
    pub(crate) mcp_running: Option<bool>,
    pub(crate) link_loaded: Option<bool>,
    pub(crate) link_running: Option<bool>,
    pub(crate) supervisor_loaded: Option<bool>,
    pub(crate) supervisor_running: Option<bool>,
    pub(crate) permission_report: Option<&'a Result<PermissionReport, String>>,
    pub(crate) documents_permission: Option<&'a DocumentsPermission>,
    pub(crate) runtime_tcc_auth: Option<&'a RuntimeTccAuthSnapshot>,
    pub(crate) live_single_host: Option<&'a LiveSingleHostHealth>,
}

/// Read-only inventory collected by `doctor --json` reusing data `doctor` already probed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_doctor_inventory(
    paths: &RuntimePaths,
    config: &Config,
    runtime_healthy: bool,
    service_status: Option<&Value>,
    link_status_report: Option<&Value>,
    permissions: &Result<PermissionReport, String>,
    documents_permission: &DocumentsPermission,
    runtime_tcc_auth: &RuntimeTccAuthSnapshot,
    live_single_host: Option<&LiveSingleHostHealth>,
) -> SingleHostState {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.config_dir.clone());
    let mcp_loaded = service_status
        .and_then(|value| value.get("loaded"))
        .and_then(Value::as_bool);
    let mcp_running = service_status
        .and_then(|value| value.get("healthy"))
        .and_then(Value::as_bool)
        .or(Some(runtime_healthy));
    let link_loaded = link_status_report.and_then(extract_link_prod_loaded);
    let supervisor_loaded = herdr_supervisor::live_loaded();
    let probes = SingleHostLiveProbes {
        mcp_loaded,
        mcp_running,
        link_loaded,
        link_running: None,
        supervisor_loaded,
        supervisor_running: None,
        permission_report: Some(permissions),
        documents_permission: Some(documents_permission),
        runtime_tcc_auth: Some(runtime_tcc_auth),
        live_single_host,
    };
    collect_inventory_in(
        &home,
        &paths.config_dir,
        &paths.instance,
        Some(config),
        &probes,
    )
}

fn extract_link_prod_loaded(report: &Value) -> Option<bool> {
    report
        .get("agents")
        .and_then(Value::as_array)?
        .iter()
        .find(|agent| agent.get("label").and_then(Value::as_str) == Some(LINK_PROD_LABEL))
        .and_then(|agent| agent.get("loaded"))
        .and_then(Value::as_bool)
}

/// Pure read-only inventory over an explicit `(home, config_dir, instance)` layout.
///
/// Reuses existing module inspections (`service_manager`, `herdr_supervisor`,
/// `link::ownership`, `link::telemetry`, `tcc_broker`, `macos_permissions`, `config`).
/// Never writes files, never mutates launchd, and never leaks secrets.
pub(crate) fn collect_inventory_in(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
    config: Option<&Config>,
    probes: &SingleHostLiveProbes<'_>,
) -> SingleHostState {
    let service_snapshot = service_manager::inspect_service_artifacts(home, config_dir, instance);
    let supervisor_snapshot = herdr_supervisor::inspect_artifacts_for_label(
        home,
        config_dir,
        &instance.supervisor_label(),
    );
    collect_inventory_with_snapshots(
        home,
        config_dir,
        instance,
        config,
        probes,
        service_snapshot,
        supervisor_snapshot,
    )
}

fn collect_inventory_with_snapshots(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
    config: Option<&Config>,
    probes: &SingleHostLiveProbes<'_>,
    service_snapshot: service_manager::ServiceArtifactSnapshot,
    supervisor_snapshot: herdr_supervisor::SupervisorArtifactSnapshot,
) -> SingleHostState {
    let loaded_config = if config.is_none() {
        Config::load_for_instance(&config_dir.join("config.json"), instance).ok()
    } else {
        None
    };
    let effective_config = config.or(loaded_config.as_ref());

    let is_single_host_service = service_snapshot
        .service_layout
        .is_some_and(ServiceLayout::is_single_host)
        && service_snapshot.plist_error.is_none();

    let mcp = build_mcp_health(&service_snapshot, is_single_host_service, probes);
    let (link, link_plist_device_id) = build_link_health(
        home,
        config_dir,
        instance,
        is_single_host_service,
        &mcp,
        probes,
    );
    let supervisor = build_supervisor_health_from_snapshot(
        supervisor_snapshot,
        is_single_host_service,
        &mcp,
        probes,
    );

    let broker = build_broker_inventory(config_dir);
    let (tcc_inventory, tcc_health) =
        build_tcc_inventory_and_health(config_dir, &broker, is_single_host_service, &mcp, probes);

    let (active_generation, active_generation_reason) =
        resolve_active_generation(&service_snapshot);

    let link_device_id = effective_config
        .and_then(|cfg| cfg.edge_device_id.clone())
        .or_else(|| {
            link_plist_device_id.as_deref().and_then(|raw| {
                normalize_device_id(raw)
                    .ok()
                    .or_else(|| Some(raw.to_owned()))
            })
        });

    let owner = classify_owner_marker(
        is_single_host_service || probes.live_single_host.is_some(),
        &mcp,
        &link,
        &supervisor,
        &tcc_health,
    );

    let migration_journal = crate::migration_journal::probe_doctor_summary(config_dir);

    SingleHostState {
        schema_version: SINGLE_HOST_STATE_SCHEMA_VERSION,
        platform: std::env::consts::OS,
        host_pid: probes.live_single_host.map(|live| live.pid),
        owner,
        subsystems: SubsystemsHealth {
            mcp,
            link,
            supervisor,
            tcc: tcc_health,
        },
        active_generation,
        active_generation_reason,
        link_device_id,
        broker,
        tcc: tcc_inventory,
        migration_journal,
    }
}

fn resolve_active_generation(
    snapshot: &service_manager::ServiceArtifactSnapshot,
) -> (Option<String>, Option<String>) {
    if let Some(error) = &snapshot.current_target_error {
        return (None, Some(error.clone()));
    }
    if let Some(generation) = &snapshot.current_generation {
        return (Some(generation.clone()), None);
    }
    if snapshot.current_target_present {
        return (None, Some("runtime_current_unmanaged_target".to_owned()));
    }
    (None, Some("runtime_current_missing".to_owned()))
}

fn build_mcp_health(
    snapshot: &service_manager::ServiceArtifactSnapshot,
    is_single_host_service: bool,
    probes: &SingleHostLiveProbes<'_>,
) -> SubsystemHealth {
    if let Some(error) = &snapshot.plist_error {
        return SubsystemHealth {
            state: SubsystemHealthState::Unknown,
            loaded: probes.mcp_loaded,
            running: probes.mcp_running,
            owned: None,
            owner: SubsystemOwner::Unknown,
            label: Some(snapshot.label.clone()),
            reason: Some(format!("service_plist_unreadable: {error}")),
        };
    }

    if let Some(live) = probes.live_single_host
        && (is_single_host_service
            || snapshot.implementation == "missing"
            || snapshot.platform_unsupported_reason.is_some())
    {
        return SubsystemHealth {
            state: live.subsystems.mcp.state,
            loaded: Some(true),
            running: Some(live.subsystems.mcp.running),
            owned: Some(true),
            owner: SubsystemOwner::SingleHost,
            label: Some(if is_single_host_service {
                snapshot.label.clone()
            } else {
                format!("single-host:pid={}", live.pid)
            }),
            reason: live.subsystems.mcp.reason.clone(),
        };
    }

    if let Some(reason) = &snapshot.platform_unsupported_reason {
        return SubsystemHealth {
            state: SubsystemHealthState::Unknown,
            loaded: probes.mcp_loaded,
            running: probes.mcp_running,
            owned: None,
            owner: SubsystemOwner::Unknown,
            label: Some(snapshot.label.clone()),
            reason: Some(reason.clone()),
        };
    }

    let (owner, owned) = if is_single_host_service {
        (SubsystemOwner::SingleHost, Some(true))
    } else {
        match snapshot.implementation {
            "rust" => (SubsystemOwner::SeparateLaunchAgent, Some(true)),
            "node" => (SubsystemOwner::LegacyNode, Some(false)),
            "missing" => (SubsystemOwner::Absent, Some(false)),
            "other" => (SubsystemOwner::Unmanaged, Some(false)),
            _ => (SubsystemOwner::Unknown, None),
        }
    };

    let (state, reason) = if owner == SubsystemOwner::Absent && probes.mcp_loaded != Some(true) {
        (
            SubsystemHealthState::Absent,
            Some("service_plist_missing".to_owned()),
        )
    } else if owned.is_none() {
        (
            SubsystemHealthState::Unknown,
            Some("service_ownership_unknown".to_owned()),
        )
    } else if probes.mcp_loaded.is_none() || probes.mcp_running.is_none() {
        (
            SubsystemHealthState::Unknown,
            Some("mcp_live_probe_not_run".to_owned()),
        )
    } else if owned == Some(true)
        && probes.mcp_loaded == Some(true)
        && probes.mcp_running == Some(true)
    {
        (SubsystemHealthState::Ready, None)
    } else if probes.mcp_loaded == Some(false) && probes.mcp_running == Some(false) {
        (
            SubsystemHealthState::Stopped,
            Some("service_not_loaded".to_owned()),
        )
    } else if owned == Some(false) {
        (
            SubsystemHealthState::Degraded,
            Some(format!(
                "service_not_owned_by_rust_runtime:{}",
                snapshot.implementation
            )),
        )
    } else {
        (
            SubsystemHealthState::Degraded,
            Some("service_loaded_or_running_mismatch".to_owned()),
        )
    };

    SubsystemHealth {
        state,
        loaded: probes.mcp_loaded,
        running: probes.mcp_running,
        owned,
        owner,
        label: Some(snapshot.label.clone()),
        reason,
    }
}

fn build_link_health(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
    is_single_host_service: bool,
    mcp: &SubsystemHealth,
    probes: &SingleHostLiveProbes<'_>,
) -> (SubsystemHealth, Option<String>) {
    let link_prod_label = instance.link_prod_label();
    let legacy_link_label = instance.legacy_link_label();
    let prod =
        link_ownership::assess_agent(home, &link_prod_label, probes.link_loaded.unwrap_or(false));
    let legacy = link_ownership::assess_agent(home, &legacy_link_label, false);

    // `link_ownership::assess_agent` swallows plist parse failures by returning
    // empty ProgramArguments. Re-check readability when the plist exists on disk
    // with empty ProgramArguments so corrupt/unreadable plists fail closed.
    let plist_error = if prod.present && prod.program_arguments.is_empty() {
        match plist::Value::from_file(&prod.plist_path) {
            Ok(value) if value.as_dictionary().is_none() => {
                Some("link plist root is not a dictionary".to_owned())
            }
            Ok(_) => None,
            Err(error) => Some(format!("cannot parse link plist: {error}")),
        }
    } else if !prod.present {
        match std::fs::symlink_metadata(&prod.plist_path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Some(format!(
                "cannot inspect link plist {}: {error}",
                prod.plist_path.display()
            )),
            _ => None,
        }
    } else {
        None
    };

    if let Some(error) = plist_error {
        return (
            SubsystemHealth {
                state: SubsystemHealthState::Unknown,
                loaded: probes.link_loaded,
                running: probes.link_running,
                owned: None,
                owner: SubsystemOwner::Unknown,
                label: Some(link_prod_label.clone()),
                reason: Some(format!("link_plist_unreadable: {error}")),
            },
            prod.workstation_id,
        );
    }

    let telemetry = link_telemetry::read(&config_dir.join(link_telemetry::TELEMETRY_FILE));
    let telemetry_state = telemetry
        .as_ref()
        .and_then(|value| value.get("transport_state"))
        .and_then(Value::as_str);

    // P1-4C: in single-host mode a live or reappearing external Link owner
    // (`link-prod`/legacy `link`) is a conflict, not a second owner to report as
    // ready. A live job is reported even when its plist is gone, so live host
    // health can never mask it. The in-process host Link refuses to connect while
    // the job is live.
    if is_single_host_service {
        let stale = if probes.link_loaded == Some(true) {
            Some((link_prod_label.as_str(), "launchd_loaded"))
        } else if prod.present {
            Some((link_prod_label.as_str(), "plist_present"))
        } else if legacy.present {
            Some((legacy_link_label.as_str(), "plist_present"))
        } else {
            None
        };
        if let Some((label, evidence)) = stale {
            return (
                SubsystemHealth {
                    state: SubsystemHealthState::Degraded,
                    loaded: probes.link_loaded,
                    running: probes.link_running,
                    owned: Some(false),
                    owner: SubsystemOwner::Unmanaged,
                    label: Some(label.to_owned()),
                    reason: Some(format!(
                        "{}:{label}:{evidence}",
                        crate::link::handover::HANDOVER_BLOCKED_REASON
                    )),
                },
                prod.workstation_id,
            );
        }
    }

    if let Some(live) = probes.live_single_host
        && !prod.present
        && !legacy.present
    {
        return (
            SubsystemHealth {
                state: live.subsystems.link.state,
                loaded: Some(true),
                running: Some(live.subsystems.link.running),
                owned: Some(true),
                owner: SubsystemOwner::SingleHost,
                label: mcp.label.clone(),
                reason: live.subsystems.link.reason.clone(),
            },
            prod.workstation_id,
        );
    }

    if is_single_host_service && !prod.present && !legacy.present {
        let running = probes.link_running.or(match telemetry_state {
            Some(link_telemetry::STATE_ONLINE) => Some(true),
            Some(link_telemetry::STATE_OFFLINE) => Some(false),
            _ => None,
        });
        let (state, reason) = if mcp.loaded == Some(true)
            && running == Some(true)
            && telemetry_state == Some(link_telemetry::STATE_ONLINE)
        {
            (SubsystemHealthState::Ready, None)
        } else if mcp.loaded == Some(false) {
            (
                SubsystemHealthState::Stopped,
                Some("single_host_not_loaded".to_owned()),
            )
        } else {
            (
                SubsystemHealthState::Unknown,
                Some("link_telemetry_not_online".to_owned()),
            )
        };
        return (
            SubsystemHealth {
                state,
                loaded: mcp.loaded,
                running,
                owned: Some(true),
                owner: SubsystemOwner::SingleHost,
                label: mcp.label.clone(),
                reason,
            },
            prod.workstation_id,
        );
    }

    let (owner, owned) = if prod.present {
        match prod.implementation {
            LinkImplementation::Rust
                if (link_ownership::program_points_at_managed_runtime_in(
                    &prod.program_arguments,
                    config_dir,
                ) || link_ownership::program_points_at_managed_runtime(
                    &prod.program_arguments,
                    home,
                )) && !link_ownership::program_points_at_repo_checkout(
                    &prod.program_arguments,
                ) =>
            {
                (SubsystemOwner::SeparateLaunchAgent, Some(true))
            }
            LinkImplementation::Node => (SubsystemOwner::LegacyNode, Some(false)),
            LinkImplementation::Rust | LinkImplementation::Unknown | LinkImplementation::Absent => {
                (SubsystemOwner::Unmanaged, Some(false))
            }
        }
    } else if legacy.present && legacy.implementation == LinkImplementation::Node {
        (SubsystemOwner::LegacyNode, Some(false))
    } else {
        (SubsystemOwner::Absent, Some(false))
    };

    let running = probes.link_running.or(match telemetry_state {
        Some(
            link_telemetry::STATE_ONLINE
            | link_telemetry::STATE_CONNECTING
            | link_telemetry::STATE_RECONNECTING,
        ) => Some(true),
        Some(link_telemetry::STATE_OFFLINE) => Some(false),
        _ => None,
    });

    let (state, reason) = if owner == SubsystemOwner::Absent && probes.link_loaded != Some(true) {
        (
            SubsystemHealthState::Absent,
            Some("link_plist_missing".to_owned()),
        )
    } else if probes.link_loaded.is_none() {
        (
            SubsystemHealthState::Unknown,
            Some("link_launchd_probe_not_run".to_owned()),
        )
    } else if probes.link_loaded == Some(false) {
        (
            SubsystemHealthState::Stopped,
            Some("link_not_loaded".to_owned()),
        )
    } else if owned != Some(true) {
        (
            SubsystemHealthState::Degraded,
            Some(format!(
                "link_not_owned_by_managed_rust_runtime:{}",
                prod.implementation.as_str()
            )),
        )
    } else {
        match telemetry_state {
            Some(link_telemetry::STATE_ONLINE) => (SubsystemHealthState::Ready, None),
            Some(link_telemetry::STATE_CONNECTING) => (
                SubsystemHealthState::Degraded,
                Some("link_transport_connecting".to_owned()),
            ),
            Some(link_telemetry::STATE_RECONNECTING) => (
                SubsystemHealthState::Degraded,
                Some("link_transport_reconnecting".to_owned()),
            ),
            Some(link_telemetry::STATE_OFFLINE) => (
                SubsystemHealthState::Degraded,
                Some("link_transport_offline".to_owned()),
            ),
            _ if probes.link_running == Some(true) => (SubsystemHealthState::Ready, None),
            _ => (
                SubsystemHealthState::Unknown,
                Some("link_telemetry_missing".to_owned()),
            ),
        }
    };

    (
        SubsystemHealth {
            state,
            loaded: probes.link_loaded,
            running,
            owned,
            owner,
            label: Some(link_prod_label),
            reason,
        },
        prod.workstation_id,
    )
}

fn build_supervisor_health_from_snapshot(
    snapshot: herdr_supervisor::SupervisorArtifactSnapshot,
    is_single_host_service: bool,
    mcp: &SubsystemHealth,
    probes: &SingleHostLiveProbes<'_>,
) -> SubsystemHealth {
    if let Some(error) = snapshot.plist_error {
        return SubsystemHealth {
            state: SubsystemHealthState::Unknown,
            loaded: probes.supervisor_loaded,
            running: probes.supervisor_running,
            owned: None,
            owner: SubsystemOwner::Unknown,
            label: Some(snapshot.label.clone()),
            reason: Some(format!("supervisor_plist_unreadable: {error}")),
        };
    }

    if let Some(live) = probes.live_single_host
        && !snapshot.plist_present
    {
        return SubsystemHealth {
            state: live.subsystems.supervisor.state,
            loaded: Some(true),
            running: Some(live.subsystems.supervisor.running),
            owned: Some(true),
            owner: SubsystemOwner::SingleHost,
            label: mcp.label.clone(),
            reason: live.subsystems.supervisor.reason.clone(),
        };
    }

    if let Some(reason) = snapshot.platform_unsupported_reason {
        return SubsystemHealth {
            state: SubsystemHealthState::Unknown,
            loaded: probes.supervisor_loaded,
            running: probes.supervisor_running,
            owned: None,
            owner: SubsystemOwner::Unknown,
            label: Some(snapshot.label.clone()),
            reason: Some(reason),
        };
    }

    if is_single_host_service && !snapshot.plist_present {
        let running = probes.supervisor_running.or_else(|| {
            snapshot
                .health_state
                .as_deref()
                .map(|state| state == "healthy")
        });
        let (state, reason) = if mcp.loaded == Some(true) && running == Some(true) {
            (SubsystemHealthState::Ready, None)
        } else if mcp.loaded == Some(false) {
            (
                SubsystemHealthState::Stopped,
                Some("single_host_not_loaded".to_owned()),
            )
        } else {
            (
                SubsystemHealthState::Unknown,
                Some("supervisor_state_unknown".to_owned()),
            )
        };
        return SubsystemHealth {
            state,
            loaded: mcp.loaded,
            running,
            owned: Some(true),
            owner: SubsystemOwner::SingleHost,
            label: mcp.label.clone(),
            reason,
        };
    }

    let (owner, owned) = if !snapshot.plist_present {
        (SubsystemOwner::Absent, Some(false))
    } else if snapshot.plist_owned == Some(true) {
        (SubsystemOwner::SeparateLaunchAgent, Some(true))
    } else if snapshot.plist_owned == Some(false) {
        (SubsystemOwner::Unmanaged, Some(false))
    } else {
        (SubsystemOwner::Unknown, None)
    };

    if let Some(error) = snapshot.state_error {
        return SubsystemHealth {
            state: SubsystemHealthState::Unknown,
            loaded: probes.supervisor_loaded,
            running: None,
            owned,
            owner,
            label: Some(snapshot.label.clone()),
            reason: Some(format!("supervisor_state_unreadable: {error}")),
        };
    }

    let running = probes.supervisor_running.or_else(|| {
        if probes.supervisor_loaded == Some(false) {
            return Some(false);
        }
        match snapshot.health_state.as_deref() {
            Some("healthy") if probes.supervisor_loaded == Some(true) => Some(true),
            Some("user_stopped") => Some(false),
            _ => None,
        }
    });

    let (state, reason) =
        if owner == SubsystemOwner::Absent && probes.supervisor_loaded != Some(true) {
            (
                SubsystemHealthState::Absent,
                Some("supervisor_plist_missing".to_owned()),
            )
        } else if probes.supervisor_loaded.is_none() {
            (
                SubsystemHealthState::Unknown,
                Some("supervisor_launchd_probe_not_run".to_owned()),
            )
        } else if probes.supervisor_loaded == Some(false)
            || snapshot.health_state.as_deref() == Some("user_stopped")
            || snapshot.desired_running == Some(false)
        {
            (
                SubsystemHealthState::Stopped,
                snapshot
                    .last_reason
                    .or_else(|| Some("supervisor_stopped".to_owned())),
            )
        } else if owned != Some(true) {
            (
                SubsystemHealthState::Degraded,
                Some("supervisor_plist_not_owned".to_owned()),
            )
        } else {
            match snapshot.health_state.as_deref() {
                Some("healthy") => (SubsystemHealthState::Ready, None),
                Some("unknown") | None => (
                    SubsystemHealthState::Unknown,
                    Some("supervisor_health_unknown".to_owned()),
                ),
                Some(other) => (
                    SubsystemHealthState::Degraded,
                    Some(
                        snapshot
                            .last_reason
                            .unwrap_or_else(|| format!("supervisor_state:{other}")),
                    ),
                ),
            }
        };

    SubsystemHealth {
        state,
        loaded: probes.supervisor_loaded,
        running,
        owned,
        owner,
        label: Some(snapshot.label),
        reason,
    }
}

fn build_broker_inventory(config_dir: &Path) -> BrokerInventory {
    let broker_file = tcc_broker::broker_path(config_dir);
    let installed = tcc_broker::status(&broker_file).is_some();
    let upgrade = tcc_broker::upgrade_status(config_dir);
    let reason = if !installed {
        match std::fs::symlink_metadata(&broker_file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Some("broker_missing".to_owned())
            }
            Err(error) => Some(format!("broker_unreadable: {error}")),
            Ok(meta) if meta.file_type().is_symlink() => Some("broker_is_symlink".to_owned()),
            Ok(_) => Some("broker_not_regular_file".to_owned()),
        }
    } else {
        upgrade
            .metadata_invalid
            .as_ref()
            .map(|detail| format!("broker_metadata_invalid: {detail}"))
    };

    BrokerInventory {
        installed,
        revision: upgrade.installed_revision,
        candidate_revision: upgrade.candidate_revision,
        update_available: upgrade.update_available,
        update_requires_reauthorization: upgrade.update_requires_reauthorization,
        metadata_invalid: upgrade.metadata_invalid,
        identity: upgrade.installed_identity,
        reason,
    }
}

fn build_tcc_inventory_and_health(
    config_dir: &Path,
    broker: &BrokerInventory,
    is_single_host_service: bool,
    mcp: &SubsystemHealth,
    probes: &SingleHostLiveProbes<'_>,
) -> (TccInventory, SubsystemHealth) {
    let current_binary = config_dir.join("runtime/current/herdr-mcp");
    let (code_identity, runtime_code_identity, code_identity_reason) =
        match std::fs::metadata(&current_binary) {
            Ok(meta) if meta.is_file() => (
                Some(tcc_broker::inspect_code_identity(&current_binary)),
                probes
                    .runtime_tcc_auth
                    .and_then(|auth| auth.code_identity.clone())
                    .or_else(|| Some(tcc_auth::inspect_runtime_code_identity(&current_binary))),
                None,
            ),
            Ok(_) => (
                None,
                probes
                    .runtime_tcc_auth
                    .and_then(|auth| auth.code_identity.clone()),
                Some("runtime_binary_not_regular_file".to_owned()),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                None,
                probes
                    .runtime_tcc_auth
                    .and_then(|auth| auth.code_identity.clone()),
                Some("runtime_binary_missing".to_owned()),
            ),
            Err(error) => (
                None,
                probes
                    .runtime_tcc_auth
                    .and_then(|auth| auth.code_identity.clone()),
                Some(format!("runtime_binary_unreadable: {error}")),
            ),
        };

    let single_host_tcc_active =
        (is_single_host_service || probes.live_single_host.is_some()) && !broker.installed;
    let (authorization_state, auth_reason) =
        classify_tcc_authorization(config_dir, broker, single_host_tcc_active, probes);
    let authorization_required = authorization_state.requires_authorization();
    let ready = authorization_state == TccAuthorizationState::Granted;
    let scope = probes
        .runtime_tcc_auth
        .map(|auth| auth.scope.clone())
        .or_else(|| {
            Some(
                if cfg!(target_os = "macos") {
                    "protected_roots"
                } else {
                    "not_applicable"
                }
                .to_owned(),
            )
        });
    let probe = probes.runtime_tcc_auth.map(|auth| auth.probe.clone());
    let probed_at_ms = probes.runtime_tcc_auth.and_then(|auth| auth.probed_at_ms);
    let next_action = if ready || authorization_state == TccAuthorizationState::NotApplicable {
        None
    } else {
        probes
            .runtime_tcc_auth
            .and_then(|auth| auth.next_step.clone().or_else(|| auth.next_action.clone()))
            .or_else(|| cfg!(target_os = "macos").then(|| tcc_auth::TCC_GRANT_NEXT_STEP.to_owned()))
    };
    let next_step = next_action.clone();

    let (owner, owned, loaded) = if single_host_tcc_active {
        (SubsystemOwner::SingleHost, Some(true), mcp.loaded)
    } else if broker.installed {
        if broker.metadata_invalid.is_some() {
            (SubsystemOwner::Unknown, None, None)
        } else {
            (SubsystemOwner::SeparateBroker, Some(true), None)
        }
    } else if broker.reason.as_deref() == Some("broker_missing") {
        (SubsystemOwner::Absent, Some(false), None)
    } else {
        (SubsystemOwner::Unknown, None, None)
    };

    let (health_state, health_reason) = match authorization_state {
        TccAuthorizationState::Granted
            if owned == Some(true) && broker.metadata_invalid.is_none() =>
        {
            (SubsystemHealthState::Ready, None)
        }
        TccAuthorizationState::Granted => (
            SubsystemHealthState::Unknown,
            broker
                .reason
                .clone()
                .or_else(|| Some("tcc_owner_unverified".to_owned())),
        ),
        TccAuthorizationState::Required
        | TccAuthorizationState::PendingVerification
        | TccAuthorizationState::AuthorizationLost => (
            SubsystemHealthState::Degraded,
            auth_reason
                .clone()
                .or_else(|| Some("tcc_authorization_required".to_owned())),
        ),
        TccAuthorizationState::Unknown | TccAuthorizationState::NotApplicable => (
            SubsystemHealthState::Unknown,
            auth_reason
                .clone()
                .or_else(|| broker.reason.clone())
                .or_else(|| Some("tcc_authorization_unknown".to_owned())),
        ),
    };

    let tcc_inventory = TccInventory {
        authorization_state,
        ready,
        authorization_required,
        code_identity,
        runtime_code_identity,
        code_identity_reason,
        scope,
        probe,
        probed_at_ms,
        reason: auth_reason,
        next_action,
        next_step,
    };
    let tcc_health = SubsystemHealth {
        state: health_state,
        loaded,
        // Broker is spawned on demand; never fabricate running=true without direct proof.
        running: if let Some(live) = probes.live_single_host
            && !broker.installed
        {
            Some(live.subsystems.tcc.running)
        } else if is_single_host_service && !broker.installed {
            mcp.running
        } else {
            None
        },
        owned,
        owner,
        label: if single_host_tcc_active {
            mcp.label.clone()
        } else {
            None
        },
        reason: health_reason,
    };
    (tcc_inventory, tcc_health)
}

fn classify_tcc_authorization(
    config_dir: &Path,
    broker: &BrokerInventory,
    is_single_host_service: bool,
    probes: &SingleHostLiveProbes<'_>,
) -> (TccAuthorizationState, Option<String>) {
    if !cfg!(target_os = "macos") {
        return (
            TccAuthorizationState::NotApplicable,
            Some(format!("tcc_not_applicable_on_{}", std::env::consts::OS)),
        );
    }
    // TCC authorization markers are macOS-only; nothing below reads `config_dir`
    // in a non-macOS non-test build.
    #[cfg(not(any(target_os = "macos", test)))]
    let _ = config_dir;

    #[cfg(any(target_os = "macos", test))]
    match authorization_required(config_dir) {
        Ok(true) => {
            return (
                TccAuthorizationState::Required,
                Some("authorization_required_marker_present".to_owned()),
            );
        }
        Ok(false) => {}
        Err(error) => {
            return (
                TccAuthorizationState::Unknown,
                Some(format!("authorization_marker_unreadable: {error}")),
            );
        }
    }

    if let Some(runtime_auth) = probes.runtime_tcc_auth {
        match runtime_auth.authorization_state {
            TccAuthorizationState::Required
            | TccAuthorizationState::PendingVerification
            | TccAuthorizationState::AuthorizationLost => {
                return (
                    runtime_auth.authorization_state,
                    runtime_auth
                        .reason
                        .clone()
                        .or_else(|| Some("tcc_authorization_required".to_owned())),
                );
            }
            TccAuthorizationState::Unknown | TccAuthorizationState::NotApplicable => {
                return (
                    runtime_auth.authorization_state,
                    runtime_auth
                        .reason
                        .clone()
                        .or_else(|| Some("tcc_probe_unknown".to_owned())),
                );
            }
            TccAuthorizationState::Granted => {
                if probes.permission_report.is_none() && probes.documents_permission.is_none() {
                    return (TccAuthorizationState::Granted, None);
                }
            }
        }
    }

    if !is_single_host_service && !broker.installed {
        return (
            TccAuthorizationState::Unknown,
            broker
                .reason
                .clone()
                .or_else(|| Some("broker_missing".to_owned())),
        );
    }

    if broker.metadata_invalid.is_some() {
        return (
            TccAuthorizationState::Unknown,
            broker
                .reason
                .clone()
                .or_else(|| Some("broker_metadata_invalid".to_owned())),
        );
    }

    if let Some(permission_result) = probes.permission_report {
        match permission_result {
            Err(error) => {
                return (
                    TccAuthorizationState::Unknown,
                    Some(format!("permissions_probe_error: {error}")),
                );
            }
            Ok(report) => match report.state {
                #[cfg(any(target_os = "macos", test))]
                PermissionState::Granted => {
                    return match probes.documents_permission {
                        Some(DocumentsPermission::Unavailable) => (
                            TccAuthorizationState::Required,
                            Some("documents_permission_unavailable".to_owned()),
                        ),
                        Some(DocumentsPermission::TimedOut) => (
                            TccAuthorizationState::Required,
                            Some("documents_permission_prompt_pending".to_owned()),
                        ),
                        Some(DocumentsPermission::ProbeFailed(detail)) => (
                            TccAuthorizationState::Unknown,
                            Some(format!("documents_probe_failed: {detail}")),
                        ),
                        _ => (TccAuthorizationState::Granted, None),
                    };
                }
                #[cfg(any(target_os = "macos", test))]
                PermissionState::Denied => {
                    return (
                        TccAuthorizationState::Required,
                        Some("tcc_permission_denied".to_owned()),
                    );
                }
                #[cfg(any(target_os = "macos", test))]
                PermissionState::Timeout => {
                    return (
                        TccAuthorizationState::Required,
                        Some("tcc_probe_timed_out_prompt_pending".to_owned()),
                    );
                }
                #[cfg(any(target_os = "macos", test))]
                PermissionState::NeedsSetup => {
                    if !report.broker_installed && !is_single_host_service {
                        return (
                            TccAuthorizationState::Unknown,
                            Some("broker_missing".to_owned()),
                        );
                    }
                    return (
                        TccAuthorizationState::Required,
                        Some("tcc_setup_required".to_owned()),
                    );
                }
                #[cfg(any(target_os = "macos", test))]
                PermissionState::Unknown => {
                    return (
                        TccAuthorizationState::Unknown,
                        Some("tcc_probe_unknown".to_owned()),
                    );
                }
                #[cfg(any(not(target_os = "macos"), test))]
                PermissionState::NotApplicable => {
                    return (
                        TccAuthorizationState::Unknown,
                        Some("tcc_not_applicable".to_owned()),
                    );
                }
            },
        }
    }

    match probes.documents_permission {
        Some(DocumentsPermission::Unavailable) => (
            TccAuthorizationState::Required,
            Some("documents_permission_unavailable".to_owned()),
        ),
        Some(DocumentsPermission::TimedOut) => (
            TccAuthorizationState::Required,
            Some("documents_permission_prompt_pending".to_owned()),
        ),
        Some(DocumentsPermission::ProbeFailed(detail)) => (
            TccAuthorizationState::Unknown,
            Some(format!("documents_probe_failed: {detail}")),
        ),
        _ => (
            TccAuthorizationState::Unknown,
            Some("tcc_probe_not_run".to_owned()),
        ),
    }
}

fn classify_owner_marker(
    is_single_host_service: bool,
    mcp: &SubsystemHealth,
    link: &SubsystemHealth,
    supervisor: &SubsystemHealth,
    tcc: &SubsystemHealth,
) -> OwnerMarker {
    let owners = [mcp.owner, link.owner, supervisor.owner, tcc.owner];
    let has_unknown = owners.contains(&SubsystemOwner::Unknown);
    let has_single_host = is_single_host_service || owners.contains(&SubsystemOwner::SingleHost);
    let has_separate = owners.iter().any(|owner| {
        matches!(
            owner,
            SubsystemOwner::SeparateLaunchAgent | SubsystemOwner::SeparateBroker
        )
    });
    let has_legacy_or_unmanaged = owners.iter().any(|owner| {
        matches!(
            owner,
            SubsystemOwner::LegacyNode | SubsystemOwner::Unmanaged
        )
    });
    let all_absent = owners.iter().all(|owner| *owner == SubsystemOwner::Absent);

    let (mode, reason) = if has_unknown {
        let mut unknown_parts = Vec::new();
        if mcp.owner == SubsystemOwner::Unknown {
            unknown_parts.push("mcp");
        }
        if link.owner == SubsystemOwner::Unknown {
            unknown_parts.push("link");
        }
        if supervisor.owner == SubsystemOwner::Unknown {
            unknown_parts.push("supervisor");
        }
        if tcc.owner == SubsystemOwner::Unknown {
            unknown_parts.push("tcc");
        }
        (
            HostOwnerMode::Unknown,
            Some(format!(
                "unverifiable_subsystems:{}",
                unknown_parts.join(",")
            )),
        )
    } else if all_absent {
        (
            HostOwnerMode::Absent,
            Some("no_managed_owners_present".to_owned()),
        )
    } else if has_single_host && !has_separate && !has_legacy_or_unmanaged {
        (HostOwnerMode::SingleHost, None)
    } else if has_separate && !has_single_host && !has_legacy_or_unmanaged {
        (HostOwnerMode::SeparateLaunchAgents, None)
    } else {
        (
            HostOwnerMode::Mixed,
            Some("mixed_or_partial_subsystem_ownership".to_owned()),
        )
    };

    OwnerMarker {
        mode,
        mcp: mcp.owner,
        link: link.owner,
        supervisor: supervisor.owner,
        tcc: tcc.owner,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    use plist::{Dictionary, Value as PlistValue};
    use std::fs;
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

    #[cfg(target_os = "macos")]
    #[test]
    fn single_host_inventory_and_journal_main_path_from_four_process_temp_layout() {
        let root = unique_temp_dir("herdr-p10-main");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let launch_agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();

        // 1. Installed runtime generation + `runtime/current` symlink.
        let generation_id = "rust-0123456789abcdef";
        let gen_dir = config_dir.join("runtime/generations").join(generation_id);
        fs::create_dir_all(&gen_dir).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let gen_binary = gen_dir.join("herdr-mcp");
        fs::copy(&current_exe, &gen_binary).unwrap();
        symlink(
            PathBuf::from("generations").join(generation_id),
            config_dir.join("runtime/current"),
        )
        .unwrap();
        let current_binary = config_dir.join("runtime/current/herdr-mcp");

        // 2. MCP server LaunchAgent plist (includes a secret token that must NEVER leak).
        let sentinel_secret = "secret-runtime-token-must-not-appear-in-inventory";
        let mut server_env = Dictionary::new();
        server_env.insert(
            "HERDR_MCP_SERVICE_IMPL".into(),
            PlistValue::String("rust-v1".into()),
        );
        server_env.insert(
            "HERDR_MCP_RUNTIME_GENERATION".into(),
            PlistValue::String(generation_id.into()),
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

        // 3. Link LaunchAgent plist + online telemetry + non-secret config device_id.
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut link_env = Dictionary::new();
        link_env.insert(
            "HERDR_WORKSTATION_ID".into(),
            PlistValue::String(device_id.into()),
        );
        link_env.insert(
            "HERDR_RUNTIME_GENERATION".into(),
            PlistValue::String(generation_id.into()),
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
        let mut telemetry = link_telemetry::LinkTransportTelemetry::default();
        telemetry.record_online(1_700_000_000_000);
        fs::write(
            config_dir.join(link_telemetry::TELEMETRY_FILE),
            serde_json::to_vec(&telemetry.to_json(1_700_000_000_100)).unwrap(),
        )
        .unwrap();

        // 4. Supervisor LaunchAgent plist + healthy state.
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

        // 5. Installed stable TCC broker + valid metadata.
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

        let state = collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            Some(&cfg),
            &probes,
        );

        assert_eq!(state.schema_version, SINGLE_HOST_STATE_SCHEMA_VERSION);
        assert_eq!(state.owner.mode, HostOwnerMode::SeparateLaunchAgents);
        assert_eq!(state.owner.mcp, SubsystemOwner::SeparateLaunchAgent);
        assert_eq!(state.owner.link, SubsystemOwner::SeparateLaunchAgent);
        assert_eq!(state.owner.supervisor, SubsystemOwner::SeparateLaunchAgent);
        assert_eq!(state.owner.tcc, SubsystemOwner::SeparateBroker);
        assert_eq!(state.active_generation.as_deref(), Some(generation_id));
        assert_eq!(state.link_device_id.as_deref(), Some(device_id));

        assert_eq!(state.subsystems.mcp.state, SubsystemHealthState::Ready);
        assert_eq!(state.subsystems.mcp.owned, Some(true));
        assert_eq!(state.subsystems.mcp.loaded, Some(true));
        assert_eq!(state.subsystems.mcp.running, Some(true));

        assert_eq!(state.subsystems.link.state, SubsystemHealthState::Ready);
        assert_eq!(state.subsystems.link.owned, Some(true));
        assert_eq!(state.subsystems.link.loaded, Some(true));
        assert_eq!(state.subsystems.link.running, Some(true));

        assert_eq!(
            state.subsystems.supervisor.state,
            SubsystemHealthState::Ready
        );
        assert_eq!(state.subsystems.supervisor.owned, Some(true));
        assert_eq!(state.subsystems.supervisor.loaded, Some(true));
        assert_eq!(state.subsystems.supervisor.running, Some(true));

        assert_eq!(state.subsystems.tcc.state, SubsystemHealthState::Ready);
        assert_eq!(state.subsystems.tcc.owned, Some(true));
        assert!(state.broker.installed);
        assert_eq!(
            state.broker.revision,
            Some(tcc_broker::BROKER_COMPAT_REVISION)
        );
        assert!(state.broker.identity.is_some());
        assert_eq!(
            state.tcc.authorization_state,
            TccAuthorizationState::Granted
        );
        assert!(!state.tcc.authorization_required);
        assert!(state.tcc.code_identity.is_some());

        let serialized = serde_json::to_string(&state).unwrap();
        assert!(
            !serialized.contains(sentinel_secret),
            "inventory JSON must never serialize HERDR_MCP_TOKEN"
        );

        // Without live probes, nothing may report Ready or Granted.
        let unprobed = collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            Some(&cfg),
            &SingleHostLiveProbes::default(),
        );
        assert_eq!(unprobed.subsystems.mcp.state, SubsystemHealthState::Unknown);
        assert_eq!(
            unprobed.subsystems.link.state,
            SubsystemHealthState::Unknown
        );
        assert_eq!(
            unprobed.subsystems.supervisor.state,
            SubsystemHealthState::Unknown
        );
        assert_eq!(unprobed.subsystems.tcc.state, SubsystemHealthState::Unknown);
        assert_eq!(
            unprobed.tcc.authorization_state,
            TccAuthorizationState::Unknown
        );
        assert!(unprobed.tcc.reason.is_some());

        // Migration journal serde round-trip + validation.
        let journal = MigrationJournal {
            schema_version: MIGRATION_JOURNAL_SCHEMA_VERSION,
            migration_id: "mig-20261206-001".to_owned(),
            from_mode: HostOwnerMode::SeparateLaunchAgents,
            to_mode: HostOwnerMode::SingleHost,
            target_generation: "rust-fedcba9876543210".to_owned(),
            state: MigrationJournalState::Committed,
            cutover_committed: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_010_000,
            steps: vec![
                MigrationStepRecord {
                    step: MigrationStepKind::Inventory,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_000_000),
                    completed_at_ms: Some(1_700_000_001_000),
                    detail: None,
                    rollback_checkpoint: None,
                },
                MigrationStepRecord {
                    step: MigrationStepKind::StageGeneration,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_001_000),
                    completed_at_ms: Some(1_700_000_002_000),
                    detail: None,
                    rollback_checkpoint: Some("retain_previous_generation".to_owned()),
                },
                MigrationStepRecord {
                    step: MigrationStepKind::StageHostService,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_002_000),
                    completed_at_ms: Some(1_700_000_004_000),
                    detail: None,
                    rollback_checkpoint: Some("remove_candidate_host_plist".to_owned()),
                },
                MigrationStepRecord {
                    step: MigrationStepKind::VerifyTccAuthorization,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_004_000),
                    completed_at_ms: Some(1_700_000_006_000),
                    detail: Some("protected_probe_passed".to_owned()),
                    rollback_checkpoint: None,
                },
                MigrationStepRecord {
                    step: MigrationStepKind::CutoverServices,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_006_000),
                    completed_at_ms: Some(1_700_000_008_000),
                    detail: None,
                    rollback_checkpoint: Some(
                        "switch_current_back_to_previous_generation".to_owned(),
                    ),
                },
                MigrationStepRecord {
                    step: MigrationStepKind::VerifyPostCutover,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_700_000_008_000),
                    completed_at_ms: Some(1_700_000_010_000),
                    detail: None,
                    rollback_checkpoint: None,
                },
            ],
            rollback: RollbackMarkers {
                previous_generation: generation_id.to_owned(),
                previous_owner_mode: HostOwnerMode::SeparateLaunchAgents,
                previous_server_plist_backup: Some("backups/server.plist".to_owned()),
                previous_link_plist_backup: Some("backups/link-prod.plist".to_owned()),
                previous_supervisor_plist_backup: Some("backups/herdr-supervisor.plist".to_owned()),
                previous_broker_revision: Some(tcc_broker::BROKER_COMPAT_REVISION),
                reauthorization_may_be_required: true,
                legacy_four_process_restore_allowed: false,
            },
        };
        let encoded = serde_json::to_vec(&journal).unwrap();
        let parsed = MigrationJournal::parse_and_validate(&encoded).unwrap();
        assert_eq!(parsed, journal);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn single_host_inventory_and_journal_fail_closed_on_missing_broker_and_unreadable_plist() {
        let root = unique_temp_dir("herdr-p10-fail");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let launch_agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&launch_agents).unwrap();

        // Write corrupt/unreadable plists for server, link-prod, and supervisor;
        // leave broker and runtime/current missing.
        fs::write(
            launch_agents.join(format!("{}.plist", crate::instance::DEFAULT_SERVICE_LABEL)),
            b"<plist><not-valid-xml",
        )
        .unwrap();
        fs::write(
            launch_agents.join(format!("{LINK_PROD_LABEL}.plist")),
            b"not-a-plist-at-all",
        )
        .unwrap();
        fs::write(
            launch_agents.join(format!("{}.plist", herdr_supervisor::LABEL)),
            b"<<<corrupt>>>",
        )
        .unwrap();

        let state = collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            None,
            &SingleHostLiveProbes::default(),
        );

        assert_eq!(state.owner.mode, HostOwnerMode::Unknown);
        assert!(state.owner.reason.is_some());

        assert_eq!(state.subsystems.mcp.state, SubsystemHealthState::Unknown);
        assert_eq!(state.subsystems.mcp.owned, None);
        assert!(
            state
                .subsystems
                .mcp
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("service_plist_unreadable"))
        );

        assert_eq!(state.subsystems.link.state, SubsystemHealthState::Unknown);
        assert_eq!(state.subsystems.link.owned, None);
        assert!(
            state
                .subsystems
                .link
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("link_plist_unreadable"))
        );

        assert_eq!(
            state.subsystems.supervisor.state,
            SubsystemHealthState::Unknown
        );
        assert_eq!(state.subsystems.supervisor.owned, None);
        assert!(
            state
                .subsystems
                .supervisor
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("supervisor_plist_unreadable"))
        );

        assert!(!state.broker.installed);
        assert_eq!(state.broker.revision, None);
        assert_eq!(state.broker.identity, None);
        assert_eq!(state.broker.reason.as_deref(), Some("broker_missing"));

        assert_eq!(state.subsystems.tcc.state, SubsystemHealthState::Unknown);
        assert_eq!(state.subsystems.tcc.owned, Some(false));
        assert_eq!(
            state.tcc.authorization_state,
            TccAuthorizationState::Unknown
        );
        assert_eq!(state.tcc.reason.as_deref(), Some("broker_missing"));
        assert_eq!(state.tcc.code_identity, None);
        assert_eq!(
            state.tcc.code_identity_reason.as_deref(),
            Some("runtime_binary_missing")
        );

        assert_eq!(state.active_generation, None);
        assert_eq!(
            state.active_generation_reason.as_deref(),
            Some("runtime_current_missing")
        );

        // Journal validation rejects unsafe/inconsistent state:
        // cutover_committed=true with legacy_four_process_restore_allowed=true,
        // cutover before TCC verification, and non-managed target generation.
        let invalid_journal = MigrationJournal {
            schema_version: MIGRATION_JOURNAL_SCHEMA_VERSION,
            migration_id: "mig-bad-001".to_owned(),
            from_mode: HostOwnerMode::SeparateLaunchAgents,
            to_mode: HostOwnerMode::SingleHost,
            target_generation: "target/debug/herdr-mcp".to_owned(),
            state: MigrationJournalState::Committed,
            cutover_committed: true,
            created_at_ms: 2_000,
            updated_at_ms: 1_000,
            steps: vec![
                MigrationStepRecord {
                    step: MigrationStepKind::VerifyTccAuthorization,
                    status: MigrationStepStatus::Pending,
                    started_at_ms: None,
                    completed_at_ms: None,
                    detail: None,
                    rollback_checkpoint: None,
                },
                MigrationStepRecord {
                    step: MigrationStepKind::CutoverServices,
                    status: MigrationStepStatus::Completed,
                    started_at_ms: Some(1_500),
                    completed_at_ms: Some(1_600),
                    detail: None,
                    rollback_checkpoint: None,
                },
            ],
            rollback: RollbackMarkers {
                previous_generation: "rust-0123456789abcdef".to_owned(),
                previous_owner_mode: HostOwnerMode::SeparateLaunchAgents,
                previous_server_plist_backup: None,
                previous_link_plist_backup: None,
                previous_supervisor_plist_backup: None,
                previous_broker_revision: None,
                reauthorization_may_be_required: true,
                legacy_four_process_restore_allowed: true,
            },
        };
        let errors = invalid_journal.validate().unwrap_err();
        assert!(errors.iter().any(|e| e.contains("target_generation")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("legacy_four_process_restore_allowed"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("verify_tcc_authorization"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn non_macos_live_single_host_projects_single_host_while_corrupt_plist_fails_closed() {
        let root = unique_temp_dir("herdr-p11-non-macos-owner");
        let home = root.join("home");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        let instance = InstanceId::parse("p11linux").unwrap();
        let cfg = Config::missing_file_default_for_instance(&instance);

        let live = LiveSingleHostHealth {
            pid: 42424,
            subsystems: LiveSingleHostSubsystems {
                mcp: LiveSingleHostSubsystem {
                    state: SubsystemHealthState::Ready,
                    running: true,
                    reason: None,
                },
                link: LiveSingleHostSubsystem {
                    state: SubsystemHealthState::Ready,
                    running: true,
                    reason: None,
                },
                supervisor: LiveSingleHostSubsystem {
                    state: SubsystemHealthState::Ready,
                    running: true,
                    reason: None,
                },
                tcc: LiveSingleHostSubsystem {
                    state: SubsystemHealthState::Unknown,
                    running: true,
                    reason: Some("in_process_readonly_active_tcc_unverified".to_owned()),
                },
            },
        };

        // 1. Live single-host on non-macOS (no LaunchAgent plists) must derive SingleHost.
        let live_probes = SingleHostLiveProbes {
            live_single_host: Some(&live),
            ..SingleHostLiveProbes::default()
        };
        let state = collect_inventory_with_snapshots(
            &home,
            &config_dir,
            &instance,
            Some(&cfg),
            &live_probes,
            service_manager::ServiceArtifactSnapshot::unsupported_platform(&instance, "linux"),
            herdr_supervisor::SupervisorArtifactSnapshot::unsupported_platform("linux"),
        );
        assert_eq!(state.host_pid, Some(42424));
        assert_eq!(state.owner.mode, HostOwnerMode::SingleHost);
        assert_eq!(state.subsystems.mcp.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.mcp.state, SubsystemHealthState::Ready);
        assert_eq!(
            state.subsystems.mcp.label.as_deref(),
            Some("single-host:pid=42424")
        );
        assert_eq!(state.subsystems.link.owner, SubsystemOwner::SingleHost);
        assert_eq!(
            state.subsystems.supervisor.owner,
            SubsystemOwner::SingleHost
        );
        assert_eq!(
            state.subsystems.supervisor.state,
            SubsystemHealthState::Ready
        );
        assert_eq!(state.subsystems.tcc.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.tcc.running, Some(true));
        assert_eq!(state.subsystems.tcc.state, SubsystemHealthState::Unknown);

        // 2. Without live_single_host, non-macOS stays fail-closed Unknown (never Absent/Ready).
        let unprobed = collect_inventory_with_snapshots(
            &home,
            &config_dir,
            &instance,
            Some(&cfg),
            &SingleHostLiveProbes::default(),
            service_manager::ServiceArtifactSnapshot::unsupported_platform(&instance, "linux"),
            herdr_supervisor::SupervisorArtifactSnapshot::unsupported_platform("linux"),
        );
        assert_eq!(unprobed.owner.mode, HostOwnerMode::Unknown);
        assert_eq!(unprobed.subsystems.mcp.owner, SubsystemOwner::Unknown);
        assert_eq!(unprobed.subsystems.mcp.state, SubsystemHealthState::Unknown);
        assert_eq!(
            unprobed.subsystems.supervisor.owner,
            SubsystemOwner::Unknown
        );
        assert_eq!(
            unprobed.subsystems.supervisor.state,
            SubsystemHealthState::Unknown
        );

        // 3. A genuine corrupt/unreadable plist on disk still fails closed even with live_single_host.
        let mut corrupt_service =
            service_manager::ServiceArtifactSnapshot::unsupported_platform(&instance, "macos");
        corrupt_service.implementation = "unknown";
        corrupt_service.platform_unsupported_reason = None;
        corrupt_service.plist_error = Some("corrupt plist xml".to_owned());
        let mut corrupt_supervisor =
            herdr_supervisor::SupervisorArtifactSnapshot::unsupported_platform("macos");
        corrupt_supervisor.plist_present = true;
        corrupt_supervisor.platform_unsupported_reason = None;
        corrupt_supervisor.plist_error = Some("corrupt supervisor plist".to_owned());
        let corrupt = collect_inventory_with_snapshots(
            &home,
            &config_dir,
            &instance,
            Some(&cfg),
            &live_probes,
            corrupt_service,
            corrupt_supervisor,
        );
        assert_eq!(corrupt.owner.mode, HostOwnerMode::Unknown);
        assert_eq!(corrupt.subsystems.mcp.owner, SubsystemOwner::Unknown);
        assert_eq!(corrupt.subsystems.supervisor.owner, SubsystemOwner::Unknown);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_host_app_layout_classifies_as_single_host_owner() {
        let root = unique_temp_dir("herdr-tcc3-s3-single-host-app");
        let home = root.join("home");
        let config_dir = root.join("cfg");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        let instance = InstanceId::parse("tcc3app").unwrap();
        let cfg = Config::missing_file_default_for_instance(&instance);

        let snapshot = service_manager::ServiceArtifactSnapshot {
            label: instance.service_label(),
            implementation: "rust",
            service_layout: Some(ServiceLayout::SingleHostAppV1),
            plist_generation: Some("rust-0123456789abcdef".to_owned()),
            current_generation: Some("rust-0123456789abcdef".to_owned()),
            current_target_present: true,
            current_target_error: None,
            plist_error: None,
            platform_unsupported_reason: None,
        };
        let probes = SingleHostLiveProbes {
            mcp_loaded: Some(true),
            mcp_running: Some(true),
            ..SingleHostLiveProbes::default()
        };
        let mut sup = herdr_supervisor::SupervisorArtifactSnapshot::unsupported_platform("macos");
        sup.platform_unsupported_reason = None;
        let state = collect_inventory_with_snapshots(
            &home,
            &config_dir,
            &instance,
            Some(&cfg),
            &probes,
            snapshot,
            sup,
        );
        assert_eq!(state.owner.mode, HostOwnerMode::SingleHost);
        assert_eq!(state.subsystems.mcp.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.link.owner, SubsystemOwner::SingleHost);
        assert_eq!(
            state.subsystems.supervisor.owner,
            SubsystemOwner::SingleHost
        );
        assert_eq!(state.subsystems.tcc.owner, SubsystemOwner::SingleHost);

        let _ = fs::remove_dir_all(&root);
    }
}
