//! Compatibility-bridge worker routing and production declaration source.
//!
//! Reads the bridge declaration from the Sigstore-verified target `runtime-manifest.json`
//! independently of local layout, runs read-only local observations and full dual-release
//! qualification before any credential lookup or Edge CAS consumption, re-checks everything
//! under `ServiceMutationLease`, conditionally claims the queued job, persists a local
//! program-transaction journal, switches `runtime/current` and the split plist without
//! touching `state.db`, the TCC broker, or Link, and exits 75 with `business_admitted=false`.

use super::{
    ATTESTATION_MAX_BYTES, BINARY_MAX_BYTES,
    edge_cas::{EdgeCasClient, EdgeCasOutcome, EdgeCasRequest},
    legacy_pair::{
        self, ActiveAttempt, Envelope, LiveAttempt, OnDisk, TargetBridgeDeclaration,
        VerifiedTargetManifest,
    },
    release_plan::parse_release_plan,
    sha256_bytes, update_redirect_allowed, valid_sha256,
};
use crate::{
    paths::RuntimePaths,
    platform_observe_macos::{self, LifetimeId, ObserveError, ProcessObservation, VnodeId},
    release_trust::{self, ReleaseIdentity},
    service_manager::{self, ServiceLayout, ServiceMutationLease},
    state_store::{GenerationTransitionRecord, StateStore},
    updater_store::{
        BRIDGE_CHOSEN_DETAIL_PREFIX, BRIDGE_CLAIM_DETAIL_PREFIX, FileObjectIdentity,
        FinishBridgeInstallOutcome, UpdateJobRecord, UpdateJobSnapshot, UpdateStore,
    },
};
use plist::Value as PlistValue;
use reqwest::blocking::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use url::Url;

const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const PLIST_MAX_BYTES: usize = 256 * 1024;
const JOURNAL_MAX_BYTES: usize = 64 * 1024;
const RUNTIME_MANIFEST_NAME: &str = "runtime-manifest.json";
const BRIDGE_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const BRIDGE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(not(test))]
const LAUNCHCTL_MAX_BYTES: usize = 64 * 1024;
const STOCK_DEAD_WORKER_RECOVERY_DETAIL: &str = "previous update worker is no longer running";
const HANDOFF_RECOVERY_START_INTERVAL_SECS: u64 = 15;
const HANDOFF_RECOVERY_MAX_ATTEMPTS: u32 = 20;
const HANDOFF_RECOVERY_STATE_SCHEMA_VERSION: u64 = 1;
const HANDOFF_TARGET_CRASHLOOP_PID_CHANGES: u32 = 2;

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[cfg(test)]
pub(super) trait ProofSource {
    /// Independently issued claim for this exact job id, not proof of eligibility.
    fn claimed_job(&self) -> &str;
    fn verify(
        &self,
        paths: &RuntimePaths,
        job: &UpdateJobRecord,
    ) -> Result<legacy_pair::VerifiedProofSummary, legacy_pair::Refusal>;
    /// Returned capability is strictly for installation layout selection, never business DB.
    fn consume<'a>(
        &'a self,
        proof: &legacy_pair::VerifiedProofSummary,
    ) -> Result<Box<dyn LayoutTransaction + 'a>, String>;
}

#[cfg(test)]
pub(super) trait LayoutTransaction {
    fn choose(&self) -> Result<Choice, String>;
    fn complete(&self) -> Result<(), String> {
        Ok(())
    }
    /// Valid ONLY when installation authority proves pre-choice / zero business admission.
    fn restore_program_selection(&self) -> Result<(), String>;
}

#[cfg(test)]
pub(super) enum Choice {
    DurablePendingOwner,
    ProvenNotChosen,
}

pub(super) enum PreMutationDecision {
    Handled(Result<ExitCode, String>),
    NoDeclarationVerified {
        target_manifest: Box<VerifiedTargetManifest>,
        target_platform: String,
        stock_legacy_source: bool,
    },
    UnverifiedManifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BridgeTxPhase {
    Claiming,
    Claimed,
    Chosen,
    OwnerConfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObservedOwnerIdentity {
    pub(super) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) start_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) start_usec: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BridgeHandoffRecoveryState {
    schema_version: u64,
    job_id: String,
    label: String,
    plist_path: String,
    worker_binary: String,
    target_sha256: String,
    max_attempts: u32,
    attempts: u32,
    created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_attempt_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_target_owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_target_owner_start_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_target_owner_start_usec: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    target_pid_changes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BridgeProgramTxJournal {
    pub(super) schema_version: u64,
    pub(super) job_id: String,
    pub(super) instance: String,
    pub(super) epoch: u64,
    pub(super) edge_serial: u64,
    pub(super) pair_digest: String,
    pub(super) source_sha256: String,
    pub(super) target_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) target_platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) target_asset_name: Option<String>,
    pub(super) source_generation: String,
    pub(super) target_generation: String,
    pub(super) install_dev: u64,
    pub(super) install_ino: u64,
    pub(super) store_dev: u64,
    pub(super) store_ino: u64,
    pub(super) service_label: String,
    pub(super) source_plist_sha256: String,
    pub(super) target_plist_sha256: String,
    pub(super) claimed_worker_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) initial_worker_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_owner_start_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_owner_start_usec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_owner_start_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_owner_start_usec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_owner_vnode_dev: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_owner_vnode_ino: Option<u64>,
    pub(super) phase: BridgeTxPhase,
    #[serde(default)]
    pub(super) edge_complete_confirmed: bool,
    pub(super) business_admitted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) handoff_completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handoff_observed_owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) handoff_observed_owner_pids: Vec<ObservedOwnerIdentity>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) handoff_source_owner_exit_proven: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handoff_observed_owner_start_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handoff_observed_owner_start_usec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handoff_retry_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handoff_restore_reason: Option<String>,
}

/// Historical bridge journals written before `target_version` was recorded were created
/// exclusively for 1.5.0 bridges. A missing `target_version` therefore retains its
/// historical `"1.5.0"` meaning and may only match a 1.5.0 binary and 1.5.0 job; it must
/// never silently adopt another 1.5.x release version.
const LEGACY_MISSING_JOURNAL_TARGET_VERSION: &str = "1.5.0";

fn journal_effective_target_version(journal: &BridgeProgramTxJournal) -> &str {
    journal
        .target_version
        .as_deref()
        .unwrap_or(LEGACY_MISSING_JOURNAL_TARGET_VERSION)
}

fn active_target_version_for_runtime() -> String {
    #[cfg(test)]
    if let Some(version) = active_lab_target_version() {
        return version;
    }
    legacy_pair::compiled_bridge_target_version().to_owned()
}

struct DeclaredBridgeSpec {
    target: String,
    source_sha256: String,
    target_sha256: String,
    qualification_asset: String,
    qualification_sha256: String,
}

struct PinnedLocalSplitState {
    instance_key: String,
    config_path: PathBuf,
    config_file: File,
    business_store_file: File,
    installed_file: File,
    staged_file: File,
    staged_identity: FileObjectIdentity,
    install_identity: FileObjectIdentity,
    store_identity: FileObjectIdentity,
    installed_identity: FileObjectIdentity,
    service_label: String,
    plist_path: PathBuf,
    source_plist_bytes: Vec<u8>,
    source_plist_sha256: String,
    target_plist_bytes: Vec<u8>,
    target_plist_sha256: String,
}

impl PinnedLocalSplitState {
    fn same_object_identities(&self, other: &Self) -> bool {
        self.install_identity == other.install_identity
            && self.store_identity == other.store_identity
            && self.installed_identity == other.installed_identity
            && self.staged_identity == other.staged_identity
            && self.service_label == other.service_label
            && self.source_plist_sha256 == other.source_plist_sha256
            && self.target_plist_sha256 == other.target_plist_sha256
    }
}

pub(super) fn evaluate_edge_cas_consume(
    client: &EdgeCasClient,
    req: &EdgeCasRequest,
) -> Result<(u64, bool), String> {
    match client.consume(req)? {
        EdgeCasOutcome::Granted {
            serial,
            idempotent_replay,
        } => Ok((serial, idempotent_replay)),
        EdgeCasOutcome::Spent { .. } => Err("spent".to_owned()),
        EdgeCasOutcome::Stale { .. } => Err("stale".to_owned()),
    }
}

pub(super) fn evaluate_pre_mutation(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
) -> PreMutationDecision {
    #[cfg(test)]
    if let Some(decision) = evaluate_lab_pre_mutation(paths, job_id, snapshot) {
        return decision;
    }

    let expected_target_version = active_target_version_for_runtime();
    evaluate_pre_mutation_for_version(paths, job_id, snapshot, &expected_target_version)
}

fn evaluate_pre_mutation_for_version(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
    expected_target_version: &str,
) -> PreMutationDecision {
    if let Some(decision) = try_handle_existing_bridge_journal(
        paths,
        job_id,
        snapshot,
        None,
        true,
        expected_target_version,
    ) {
        return decision;
    }

    let Some(snapshot) = snapshot else {
        return PreMutationDecision::UnverifiedManifest;
    };
    let Ok(target_platform) = super::current_target() else {
        return PreMutationDecision::UnverifiedManifest;
    };
    let job = &snapshot.job;
    if job.target != target_platform
        || Version::parse(&job.version).is_err()
        || !valid_sha256(&job.sha256)
    {
        return PreMutationDecision::UnverifiedManifest;
    }
    let Ok(local_source_sha256) = read_local_current_binary_sha256(paths) else {
        return PreMutationDecision::UnverifiedManifest;
    };
    let Ok((manifest, fetched_manifest)) =
        load_classification_target_manifest(paths, job, target_platform)
    else {
        return PreMutationDecision::UnverifiedManifest;
    };
    evaluate_verified_manifest(
        paths,
        snapshot,
        manifest,
        fetched_manifest,
        target_platform,
        local_source_sha256,
        None,
        expected_target_version,
    )
}

pub(super) fn has_bridge_journal_or_corrupt(paths: &RuntimePaths) -> bool {
    !matches!(read_existing_bridge_journal(&paths.config_dir), Ok(None))
}

fn journal_has_contradictory_handoff_flags(journal: &BridgeProgramTxJournal) -> bool {
    journal.handoff_completed
        && (journal.handoff_restore_reason.is_some()
            || journal.handoff_retry_reason.is_some()
            || matches!(
                journal.phase,
                BridgeTxPhase::Claiming | BridgeTxPhase::Claimed
            ))
}

pub(super) fn has_pending_bridge_handoff_journal(paths: &RuntimePaths) -> Result<bool, String> {
    let Some(journal) = read_existing_bridge_journal(&paths.config_dir)? else {
        return Ok(false);
    };
    if journal_has_contradictory_handoff_flags(&journal) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    Ok(journal.phase == BridgeTxPhase::Chosen && !journal.business_admitted)
}

pub(super) fn recover_pending_bridge_handoff_before_release_check(
    paths: &RuntimePaths,
) -> Result<Option<ExitCode>, String> {
    let Some(journal) = read_existing_bridge_journal(&paths.config_dir)? else {
        return Ok(None);
    };
    if journal_has_contradictory_handoff_flags(&journal) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if journal.phase != BridgeTxPhase::Chosen || journal.business_admitted {
        return Ok(None);
    }
    let snapshot = UpdateStore::read_existing_job_snapshot(paths, &journal.job_id)?;
    let expected_target_version = active_target_version_for_runtime();
    handoff_existing_bridge_journal_for_version(
        paths,
        &journal.job_id,
        snapshot.as_ref(),
        &expected_target_version,
    )
    .map(Some)
}

pub(super) fn handoff_existing_bridge_journal_for_active_recovery(
    paths: &RuntimePaths,
    active_job: Option<&UpdateJobRecord>,
) -> Result<Option<ExitCode>, String> {
    let expected_target_version = active_target_version_for_runtime();
    handoff_existing_bridge_journal_for_active_recovery_for_version(
        paths,
        active_job,
        &expected_target_version,
    )
}

fn handoff_existing_bridge_journal_for_active_recovery_for_version(
    paths: &RuntimePaths,
    active_job: Option<&UpdateJobRecord>,
    expected_target_version: &str,
) -> Result<Option<ExitCode>, String> {
    let Some(journal) = read_existing_bridge_journal(&paths.config_dir)? else {
        return Ok(None);
    };
    let dispatch_job_id = match active_job {
        Some(active) if active.job_id != journal.job_id && active.state == "queued" => {
            validate_journal_invariants(paths, &journal, expected_target_version)?;
            verify_job_matches_journal_target_identity(
                paths,
                active,
                &journal,
                expected_target_version,
            )?;
            active.job_id.clone()
        }
        _ => journal.job_id.clone(),
    };
    let snapshot = UpdateStore::read_existing_job_snapshot(paths, &dispatch_job_id)?;
    handoff_existing_bridge_journal_for_version(
        paths,
        &dispatch_job_id,
        snapshot.as_ref(),
        expected_target_version,
    )
    .map(Some)
}

pub(super) fn handoff_existing_bridge_journal(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
) -> Result<ExitCode, String> {
    let expected_target_version = active_target_version_for_runtime();
    handoff_existing_bridge_journal_for_version(paths, job_id, snapshot, &expected_target_version)
}

fn handoff_existing_bridge_journal_for_version(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
    expected_target_version: &str,
) -> Result<ExitCode, String> {
    #[cfg(test)]
    let lab_ctx = LAB.with(|slot| match &*slot.borrow() {
        Some(LabHook::DeclaredBridge(ctx)) => Some(ctx.clone()),
        _ => None,
    });
    #[cfg(test)]
    let harness = lab_ctx.as_deref();
    #[cfg(not(test))]
    let harness: Option<&DeclaredBridgeTestContext> = None;

    match try_handle_existing_bridge_journal(
        paths,
        job_id,
        snapshot,
        harness,
        false,
        expected_target_version,
    ) {
        Some(PreMutationDecision::Handled(result)) => result,
        _ => Err("legacy_bridge_refused:conflicting_journal".to_owned()),
    }
}

pub(super) fn recheck_under_lock(
    paths: &RuntimePaths,
    decision: &PreMutationDecision,
) -> Result<bool, String> {
    if read_existing_bridge_journal(&paths.config_dir)?.is_some() {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let PreMutationDecision::NoDeclarationVerified {
        target_manifest,
        target_platform,
        ..
    } = decision
    else {
        return Ok(false);
    };
    let local_source_sha256 = read_local_current_binary_sha256(paths)
        .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
    match legacy_pair::inspect_target_declaration(
        target_manifest,
        target_platform,
        local_source_sha256.as_deref(),
    ) {
        TargetBridgeDeclaration::NotDeclared => Ok(legacy_pair::is_stock_legacy_source_sha256(
            target_platform,
            local_source_sha256.as_deref(),
        )),
        TargetBridgeDeclaration::Declared { .. } => {
            Err("legacy_bridge_refused:declaration_changed_under_lock".to_owned())
        }
        TargetBridgeDeclaration::DeclaredInvalid(refusal) => {
            Err(format!("legacy_bridge_refused:{}", refusal.code()))
        }
    }
}

pub(super) fn is_local_identity_refusal(error: &str) -> bool {
    error == "legacy_bridge_refused:local_identity"
        || error.starts_with("legacy_bridge_refused:local_identity:")
}

fn try_handle_existing_bridge_journal(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
    test_harness: Option<&DeclaredBridgeTestContext>,
    allow_retire_for_fresh_attempt: bool,
    expected_target_version: &str,
) -> Option<PreMutationDecision> {
    let journal = match read_existing_bridge_journal(&paths.config_dir) {
        Ok(Some(journal)) => journal,
        Ok(None) => return None,
        Err(error) => return Some(PreMutationDecision::Handled(Err(error))),
    };
    if journal.job_id != job_id {
        return converge_different_job_with_existing_journal(
            paths,
            job_id,
            snapshot,
            journal,
            test_harness,
            allow_retire_for_fresh_attempt,
            expected_target_version,
        );
    }
    Some(PreMutationDecision::Handled(continue_bridge_from_journal(
        paths,
        snapshot,
        journal,
        test_harness,
        None,
        expected_target_version,
    )))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_verified_manifest(
    paths: &RuntimePaths,
    snapshot: &UpdateJobSnapshot,
    target_manifest: VerifiedTargetManifest,
    fetched_target_manifest: Option<(Vec<u8>, Vec<u8>)>,
    target_platform: &str,
    local_source_sha256: Option<String>,
    test_harness: Option<&DeclaredBridgeTestContext>,
    expected_target_version: &str,
) -> PreMutationDecision {
    match legacy_pair::inspect_target_declaration(
        &target_manifest,
        target_platform,
        local_source_sha256.as_deref(),
    ) {
        TargetBridgeDeclaration::NotDeclared => PreMutationDecision::NoDeclarationVerified {
            target_manifest: Box::new(target_manifest),
            target_platform: target_platform.to_owned(),
            stock_legacy_source: legacy_pair::is_stock_legacy_source_sha256(
                target_platform,
                local_source_sha256.as_deref(),
            ),
        },
        TargetBridgeDeclaration::DeclaredInvalid(refusal) => {
            PreMutationDecision::Handled(Err(format!("legacy_bridge_refused:{}", refusal.code())))
        }
        TargetBridgeDeclaration::Declared {
            target,
            source_commit: _,
            source_sha256,
            target_sha256,
            qualification_asset,
            qualification_sha256,
        } => PreMutationDecision::Handled(run_declared_bridge(
            paths,
            snapshot,
            target_manifest,
            fetched_target_manifest,
            DeclaredBridgeSpec {
                target,
                source_sha256,
                target_sha256,
                qualification_asset,
                qualification_sha256,
            },
            test_harness,
            expected_target_version,
        )),
    }
}

fn run_declared_bridge(
    paths: &RuntimePaths,
    preflight_snapshot: &UpdateJobSnapshot,
    target_manifest: VerifiedTargetManifest,
    fetched_target_manifest: Option<(Vec<u8>, Vec<u8>)>,
    decl: DeclaredBridgeSpec,
    test_harness: Option<&DeclaredBridgeTestContext>,
    expected_target_version: &str,
) -> Result<ExitCode, String> {
    let record_step = |_step: &'static str| {
        #[cfg(test)]
        if let Some(harness) = test_harness {
            harness.record_step(_step);
        }
    };

    // Step 1: local read-only checks (zero writes, zero helper launch, zero Edge calls, zero network).
    record_step("local_observe");
    let allow_named = test_harness.is_some_and(|h| {
        #[cfg(test)]
        {
            h.allow_named_instance
        }
        #[cfg(not(test))]
        match *h {}
    });
    if !paths.instance.is_default() && !allow_named {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:attempt".to_owned());
    };
    let expected_tag = format!("v{bridge_version}");
    let job = &preflight_snapshot.job;
    if job.state != "queued"
        || job.version != bridge_version
        || target_manifest.plan.version.to_string() != bridge_version
        || target_manifest.plan.tag != expected_tag
        || job.target != decl.target
        || job.sha256 != decl.target_sha256
    {
        return Err("legacy_bridge_refused:attempt".to_owned());
    }
    if job.state_schema_source != crate::state_store::SCHEMA_VERSION
        || job.state_schema_target != crate::state_store::SCHEMA_VERSION
    {
        return Err("legacy_bridge_refused:incompatible".to_owned());
    }
    let epoch = u64::try_from(job.created_at)
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(|| "legacy_bridge_refused:attempt".to_owned())?;

    crate::update_scheduler::ensure_updates_allowed()
        .map_err(|error| format!("legacy_bridge_refused:updates_disabled:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;

    let source_generation = format!("rust-{}", &decl.source_sha256[..16]);
    let target_generation = format!("rust-{}", &decl.target_sha256[..16]);
    if source_generation == target_generation {
        return Err("legacy_bridge_refused:incompatible".to_owned());
    }

    let preflight_existing_journal = read_existing_bridge_journal(&paths.config_dir)?;
    if preflight_existing_journal.is_some() || is_bridge_claim_detail(job.detail.as_deref()) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    validate_fresh_job_pid(job.worker_pid)?;

    let pinned = pin_local_split_state(paths, job, &decl, &source_generation, &target_generation)?;

    let owner_pid = resolve_running_owner_pid(
        &pinned.config_path,
        &pinned.service_label,
        test_harness,
        false,
    )?;
    let owner_s1 = observe_owner_pid(owner_pid)?;
    let worker_s1 = observe_worker_self(&pinned.staged_file, test_harness)?;
    let owner_s2 = observe_owner_pid(owner_pid)?;
    let worker_s2 = observe_worker_self(&pinned.staged_file, test_harness)?;

    let live = LiveAttempt::from_platform_observations(
        job.job_id.clone(),
        pinned.instance_key.clone(),
        pinned.config_path.clone(),
        &pinned.config_file,
        &pinned.business_store_file,
        &owner_s1,
        &owner_s2,
        decl.source_sha256.clone(),
        &pinned.installed_file,
        &worker_s1,
        &worker_s2,
        decl.target_sha256.clone(),
        &pinned.staged_file,
        ServiceLayout::SplitCandidateV1,
        source_generation.clone(),
        epoch,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    let active = ActiveAttempt::from_observed_job(job.job_id.clone(), &pinned.config_file, epoch)
        .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    let disk = OnDisk {
        instance: &pinned.instance_key,
        config_path: &pinned.config_path,
        config: &pinned.config_file,
        business_store: &pinned.business_store_file,
        installed: &pinned.installed_file,
        staged: &pinned.staged_file,
        layout: ServiceLayout::SplitCandidateV1,
        generation: &source_generation,
    };

    // Step 2: full dual-release qualification BEFORE credential read or Edge consume.
    record_step("dual_qualify");
    let proof_material = acquire_dual_release_material(
        &decl,
        job,
        &target_manifest,
        fetched_target_manifest,
        test_harness,
    )?;
    let summary = verify_dual_release_material(
        &decl.target,
        bridge_version,
        &proof_material,
        &live,
        &active,
        &disk,
        job,
        test_harness,
    )?;
    let expected_install_id = format!(
        "{}:{}",
        pinned.install_identity.dev, pinned.install_identity.ino
    );
    if summary.job_id() != job.job_id
        || summary.source_sha256() != decl.source_sha256
        || summary.target_sha256() != decl.target_sha256
        || summary.install_id() != expected_install_id
        || summary.epoch() != epoch
    {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    // Step 3: credential read (installed-helper mode ONLY).
    record_step("credential_read");
    let cas_override = test_harness.and_then(|h| {
        #[cfg(test)]
        {
            h.cas_client_override.clone()
        }
        #[cfg(not(test))]
        match *h {}
    });
    let cas_client = match cas_override {
        Some(client) => client,
        None => EdgeCasClient::from_paths(paths)
            .map_err(|error| format!("legacy_bridge_refused:{}", error.code()))?,
    };

    // Step 4: Edge CAS consume.
    record_step("edge_consume");
    let cas_req = EdgeCasRequest {
        attempt_id: summary.job_id().to_owned(),
        instance: pinned.instance_key.clone(),
        epoch: summary.epoch(),
        pair_digest: summary.qualifier_sha256().to_owned(),
    };
    let (edge_serial, _idempotent_replay) = evaluate_edge_cas_consume(&cas_client, &cas_req)
        .map_err(|error| format!("legacy_bridge_refused:consume:{error}"))?;

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.crash_after_consume_before_lease()
    {
        return Err(
            "legacy_bridge_refused:uncertain_commit:simulated_crash_after_consume_before_claim"
                .to_owned(),
        );
    }

    // Step 5: Under ServiceMutationLease, re-check everything and conditionally claim the job.
    let lease = ServiceMutationLease::acquire(&pinned.config_path)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    record_step("lease_recheck");

    crate::update_scheduler::ensure_updates_allowed()
        .map_err(|error| format!("legacy_bridge_refused:updates_disabled:{error}"))?;
    ensure_no_conflicting_app_tx(&pinned.config_path)?;

    let under_lease_snapshot = UpdateStore::read_existing_job_snapshot(paths, &job.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    if under_lease_snapshot.store_identity != preflight_snapshot.store_identity
        || !immutable_job_fields_match(job, &under_lease_snapshot.job)
    {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }

    let expected_claim_detail =
        bridge_claim_detail_marker(epoch, edge_serial, summary.qualifier_sha256());
    let expected_journal = BridgeProgramTxJournal {
        schema_version: 1,
        job_id: job.job_id.clone(),
        instance: pinned.instance_key.clone(),
        epoch,
        edge_serial,
        pair_digest: summary.qualifier_sha256().to_owned(),
        source_sha256: decl.source_sha256.clone(),
        target_sha256: decl.target_sha256.clone(),
        target_version: Some(job.version.clone()),
        target_platform: Some(decl.target.clone()),
        target_asset_name: Some(job.asset_name.clone()),
        source_generation: source_generation.clone(),
        target_generation: target_generation.clone(),
        install_dev: pinned.install_identity.dev,
        install_ino: pinned.install_identity.ino,
        store_dev: pinned.store_identity.dev,
        store_ino: pinned.store_identity.ino,
        service_label: pinned.service_label.clone(),
        source_plist_sha256: pinned.source_plist_sha256.clone(),
        target_plist_sha256: pinned.target_plist_sha256.clone(),
        claimed_worker_pid: std::process::id(),
        initial_worker_pid: under_lease_snapshot.job.worker_pid,
        source_owner_pid: u32::try_from(owner_s1.lifetime.pid).ok(),
        source_owner_start_sec: Some(owner_s1.lifetime.started.seconds),
        source_owner_start_usec: Some(owner_s1.lifetime.started.micros),
        confirmed_owner_pid: None,
        confirmed_owner_start_sec: None,
        confirmed_owner_start_usec: None,
        confirmed_owner_vnode_dev: None,
        confirmed_owner_vnode_ino: None,
        phase: BridgeTxPhase::Claiming,
        edge_complete_confirmed: false,
        business_admitted: false,
        handoff_completed: false,
        handoff_observed_owner_pid: None,
        handoff_observed_owner_pids: Vec::new(),
        handoff_source_owner_exit_proven: false,
        handoff_observed_owner_start_sec: None,
        handoff_observed_owner_start_usec: None,
        handoff_retry_reason: None,
        handoff_restore_reason: None,
    };

    if read_existing_bridge_journal(&pinned.config_path)?.is_some()
        || is_bridge_claim_detail(under_lease_snapshot.job.detail.as_deref())
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if under_lease_snapshot
        .job
        .worker_pid
        .is_some_and(|pid| pid != std::process::id())
    {
        return Err("legacy_bridge_refused:attempt".to_owned());
    }

    let under_lease_pinned = pin_local_split_state(
        paths,
        &under_lease_snapshot.job,
        &decl,
        &source_generation,
        &target_generation,
    )?;
    if !pinned.same_object_identities(&under_lease_pinned) {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let under_lease_owner_pid = resolve_running_owner_pid(
        &under_lease_pinned.config_path,
        &under_lease_pinned.service_label,
        test_harness,
        true,
    )?;
    if under_lease_owner_pid != owner_pid {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    let owner_recheck = observe_owner_pid(under_lease_owner_pid)?;
    let worker_recheck = observe_worker_self(&under_lease_pinned.staged_file, test_harness)?;
    if owner_recheck.lifetime != owner_s1.lifetime
        || owner_recheck.text_vnode != owner_s1.text_vnode
        || worker_recheck.lifetime != worker_s1.lifetime
        || worker_recheck.text_vnode != worker_s1.text_vnode
    {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }

    let rechecked_live = LiveAttempt::from_platform_observations(
        under_lease_snapshot.job.job_id.clone(),
        under_lease_pinned.instance_key.clone(),
        under_lease_pinned.config_path.clone(),
        &under_lease_pinned.config_file,
        &under_lease_pinned.business_store_file,
        &owner_s1,
        &owner_recheck,
        decl.source_sha256.clone(),
        &under_lease_pinned.installed_file,
        &worker_s1,
        &worker_recheck,
        decl.target_sha256.clone(),
        &under_lease_pinned.staged_file,
        ServiceLayout::SplitCandidateV1,
        source_generation.clone(),
        epoch,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    let rechecked_active = ActiveAttempt::from_observed_job(
        under_lease_snapshot.job.job_id.clone(),
        &under_lease_pinned.config_file,
        epoch,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    let rechecked_disk = OnDisk {
        instance: &under_lease_pinned.instance_key,
        config_path: &under_lease_pinned.config_path,
        config: &under_lease_pinned.config_file,
        business_store: &under_lease_pinned.business_store_file,
        installed: &under_lease_pinned.installed_file,
        staged: &under_lease_pinned.staged_file,
        layout: ServiceLayout::SplitCandidateV1,
        generation: &source_generation,
    };
    let rechecked_summary = verify_dual_release_material(
        &decl.target,
        bridge_version,
        &proof_material,
        &rechecked_live,
        &rechecked_active,
        &rechecked_disk,
        &under_lease_snapshot.job,
        test_harness,
    )?;
    if rechecked_summary.qualifier_sha256() != summary.qualifier_sha256()
        || rechecked_summary.source_sha256() != decl.source_sha256
        || rechecked_summary.target_sha256() != decl.target_sha256
        || rechecked_summary.install_id() != expected_install_id
    {
        return Err("legacy_bridge_refused:qualification".to_owned());
    }

    // Step 6a: Persist source plist backup and `Claiming` journal BEFORE conditional DB claim.
    record_step("journal_claiming");
    let tx_dir = under_lease_pinned.config_path.join("update/bridge-tx");
    service_manager::ensure_secure_dir(&tx_dir)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    service_manager::sync_dir(&under_lease_pinned.config_path.join("update"))
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    let backup_plist_path = tx_dir.join(format!("source-plist-{}.bak", job.job_id));
    service_manager::atomic_write_fsynced_with_parent_sync(
        &backup_plist_path,
        &under_lease_pinned.source_plist_bytes,
        0o600,
        || {},
        service_manager::sync_dir,
    )
    .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    let journal_path = tx_dir.join("active.json");
    write_bridge_journal(&journal_path, &expected_journal)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;

    // Step 6b: Conditionally claim the queued job in UpdateStore with the bridge marker.
    record_step("claim_job");
    let (claimed_store, claimed_job) = UpdateStore::open_and_claim_bridge_queued_job(
        paths,
        &under_lease_snapshot,
        Some(under_lease_pinned.staged_identity),
        std::process::id(),
        None,
        &expected_claim_detail,
        super::now_ms_i64(),
    )
    .map_err(|error| format!("legacy_bridge_refused:claim:{error}"))?;
    drop(claimed_store);
    if claimed_job.detail.as_deref() != Some(expected_claim_detail.as_str())
        || claimed_job.worker_pid != Some(std::process::id())
    {
        return Err("legacy_bridge_refused:claim:claim marker missing after commit".to_owned());
    }
    let final_claimed_pid = claimed_job.worker_pid.unwrap_or_else(std::process::id);

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_claim_before_claimed_journal()
    {
        std::process::exit(76);
    }

    // Step 6c: Persist `Claimed` journal (fsync) and immutable target generation.
    record_step("journal_persist");
    let claimed_journal = BridgeProgramTxJournal {
        claimed_worker_pid: final_claimed_pid,
        phase: BridgeTxPhase::Claimed,
        ..expected_journal
    };
    write_bridge_journal(&journal_path, &claimed_journal)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;

    install_immutable_target_generation(
        &under_lease_pinned.config_path,
        &target_generation,
        &under_lease_pinned.staged_file,
        &decl.target_sha256,
    )
    .map_err(|error| format!("legacy_bridge_refused:stage_generation:{error}"))?;

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.crash_after_journal_before_choose()
    {
        return Err(
            "legacy_bridge_refused:uncertain_commit:simulated_crash_before_choose".to_owned(),
        );
    }

    // Step 7: Register bounded recovery BEFORE the first irreversible program switch,
    // then choose program (runtime/current + split plist; broker, Link, and state.db untouched).
    let launchd = resolve_bridge_launchd_ops(&under_lease_pinned.config_path, test_harness)?;
    schedule_bridge_recovery_before_switch(paths, &claimed_journal, launchd.as_ref())?;
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_recovery_scheduled_before_choose()
    {
        std::process::exit(83);
    }

    record_step("choose_program");
    let chosen_journal = match commit_program_choice(
        &under_lease_pinned,
        &target_generation,
        &journal_path,
        &claimed_journal,
        false,
        test_harness,
    ) {
        Ok(chosen) => chosen,
        Err(error) => {
            cleanup_pre_switch_recovery_on_choice_abort(
                &under_lease_pinned.config_path,
                &claimed_journal,
                launchd.as_ref(),
            );
            return Err(format!("legacy_bridge_refused:uncertain_commit:{error}"));
        }
    };

    // Step 8: Edge complete only AFTER program choice is durable; exit 75 with business_admitted=false.
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_chosen_before_edge_complete()
    {
        std::process::exit(84);
    }
    record_step("edge_complete");
    let (final_journal, grant_completion) = complete_and_record_chosen_journal(
        paths,
        &cas_client,
        &cas_req,
        edge_serial,
        &journal_path,
        chosen_journal,
    );
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_chosen_confirmed_before_row_reconcile()
    {
        std::process::exit(80);
    }
    reconcile_handoff_in_progress_job_row(paths, &final_journal, grant_completion, bridge_version)?;
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_row_reconcile_before_handoff()
    {
        std::process::exit(82);
    }

    // Perform the launchd handoff for the split server job while still holding
    // `ServiceMutationLease`, then reconcile `program_chosen_pending_new_owner`
    // and release the lease before exiting 75 so the newly bootstrapped 1.5 owner
    // can acquire it immediately.
    record_step("launchd_handoff");
    let handoff_journal = handoff_launchd_owner(
        paths,
        &final_journal,
        grant_completion,
        launchd.as_ref(),
        test_harness,
    )?;
    reconcile_chosen_job_row(paths, &handoff_journal, grant_completion, bridge_version)?;
    drop(lease);

    write_bridge_pending_json(&job.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

pub(super) fn bridge_chosen_detail_marker(
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
) -> String {
    format!(
        "{BRIDGE_CHOSEN_DETAIL_PREFIX}epoch={}:serial={}:pair={}:edge_complete={grant_completion}",
        journal.epoch, journal.edge_serial, journal.pair_digest
    )
}

fn bridge_chosen_wait_retry_detail_marker(
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
) -> String {
    format!(
        "{}:handoff_retry=wait_owner_exited_unproven",
        bridge_chosen_detail_marker(journal, grant_completion)
    )
}

fn complete_and_record_chosen_journal(
    _paths: &RuntimePaths,
    cas_client: &EdgeCasClient,
    cas_req: &EdgeCasRequest,
    edge_serial: u64,
    journal_path: &Path,
    chosen_journal: BridgeProgramTxJournal,
) -> (BridgeProgramTxJournal, &'static str) {
    match cas_client.complete(cas_req, edge_serial) {
        Ok(()) => {
            let confirmed = BridgeProgramTxJournal {
                phase: BridgeTxPhase::Chosen,
                edge_complete_confirmed: true,
                business_admitted: false,
                ..chosen_journal.clone()
            };
            match write_bridge_journal(journal_path, &confirmed) {
                Ok(()) => (confirmed, "confirmed"),
                Err(error) => {
                    eprintln!(
                        "[herdr-mcp update] Edge CAS completion succeeded, but journal confirmation update failed: {error}"
                    );
                    (chosen_journal, "unconfirmed")
                }
            }
        }
        Err(error) => {
            eprintln!(
                "[herdr-mcp update] bridge program selection persisted, but Edge CAS completion was not confirmed: {error}"
            );
            (chosen_journal, "unconfirmed")
        }
    }
}

fn chosen_row_already_reconciled(
    existing: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
) -> bool {
    let target_detail = bridge_chosen_detail_marker(journal, grant_completion);
    let confirmed_detail = bridge_chosen_detail_marker(journal, "confirmed");
    existing.state == "program_chosen_pending_new_owner"
        && (existing.detail.as_deref() == Some(target_detail.as_str())
            || (grant_completion == "unconfirmed"
                && existing.detail.as_deref() == Some(confirmed_detail.as_str())))
}

fn validate_chosen_reconcile_job_identity(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    expected_target_version: &str,
) -> Result<(UpdateStore, UpdateJobRecord), String> {
    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    };
    if journal_effective_target_version(journal) != bridge_version {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    let store = UpdateStore::open(paths)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    let existing = store
        .update_job(&journal.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    if existing.job_id != journal.job_id
        || existing.version != bridge_version
        || existing.target != target_platform
        || existing.sha256 != journal.target_sha256
        || journal
            .target_asset_name
            .as_deref()
            .is_some_and(|asset| existing.asset_name != asset)
        || u64::try_from(existing.created_at).ok() != Some(journal.epoch)
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if existing.state_schema_source != crate::state_store::SCHEMA_VERSION
        || existing.state_schema_target != crate::state_store::SCHEMA_VERSION
    {
        return Err("legacy_bridge_refused:incompatible".to_owned());
    }
    Ok((store, existing))
}

fn handoff_in_progress_row_already_reconciled(
    existing: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
) -> bool {
    let target_detail = bridge_chosen_detail_marker(journal, grant_completion);
    let confirmed_detail = bridge_chosen_detail_marker(journal, "confirmed");
    (existing.state == "installing"
        && (existing.detail.as_deref() == Some(target_detail.as_str())
            || (grant_completion == "unconfirmed"
                && existing.detail.as_deref() == Some(confirmed_detail.as_str()))))
        || (journal.handoff_completed
            && chosen_row_already_reconciled(existing, journal, grant_completion))
}

fn reconcile_handoff_in_progress_job_row(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
    expected_target_version: &str,
) -> Result<bool, String> {
    let (mut store, existing) =
        validate_chosen_reconcile_job_identity(paths, journal, expected_target_version)?;
    if store
        .active_update_job()
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .is_some_and(|active| active.job_id != journal.job_id)
    {
        return Ok(false);
    }
    if handoff_in_progress_row_already_reconciled(&existing, journal, grant_completion) {
        return Ok(false);
    }

    let expected_claim =
        bridge_claim_detail_marker(journal.epoch, journal.edge_serial, &journal.pair_digest);
    let expected_unconfirmed = bridge_chosen_detail_marker(journal, "unconfirmed");
    let expected_wait_retry_confirmed =
        bridge_chosen_wait_retry_detail_marker(journal, "confirmed");
    let expected_wait_retry_unconfirmed =
        bridge_chosen_wait_retry_detail_marker(journal, "unconfirmed");
    let eligible = (existing.state == "queued"
        && existing.detail.as_deref() == Some(expected_claim.as_str())
        && existing.worker_pid == Some(journal.claimed_worker_pid))
        || (matches!(
            existing.state.as_str(),
            "installing" | "program_chosen_pending_new_owner"
        ) && (existing.detail.as_deref() == Some(expected_unconfirmed.as_str())
            || existing.detail.as_deref() == Some(expected_wait_retry_confirmed.as_str())
            || existing.detail.as_deref() == Some(expected_wait_retry_unconfirmed.as_str())))
        || (existing.state == "failed"
            && existing.detail.as_deref() == Some(STOCK_DEAD_WORKER_RECOVERY_DETAIL)
            && existing.worker_pid == Some(journal.claimed_worker_pid));
    if !eligible {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let target_detail = bridge_chosen_detail_marker(journal, grant_completion);
    let reconciled = store
        .reconcile_handoff_in_progress_job_if_unchanged(
            &existing,
            &target_detail,
            super::now_ms_i64(),
            || Ok(read_existing_bridge_journal(&paths.config_dir)?.as_ref() == Some(journal)),
        )
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    if !reconciled {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }
    Ok(true)
}

fn reconcile_chosen_job_row(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
    expected_target_version: &str,
) -> Result<bool, String> {
    let (mut store, existing) =
        validate_chosen_reconcile_job_identity(paths, journal, expected_target_version)?;
    if chosen_row_already_reconciled(&existing, journal, grant_completion) {
        return Ok(false);
    }

    let expected_claim =
        bridge_claim_detail_marker(journal.epoch, journal.edge_serial, &journal.pair_digest);
    let expected_confirmed = bridge_chosen_detail_marker(journal, "confirmed");
    let expected_unconfirmed = bridge_chosen_detail_marker(journal, "unconfirmed");
    let expected_wait_retry_confirmed =
        bridge_chosen_wait_retry_detail_marker(journal, "confirmed");
    let expected_wait_retry_unconfirmed =
        bridge_chosen_wait_retry_detail_marker(journal, "unconfirmed");
    let eligible = (existing.state == "installing"
        && (existing.detail.as_deref() == Some(expected_confirmed.as_str())
            || existing.detail.as_deref() == Some(expected_unconfirmed.as_str())
            || existing.detail.as_deref() == Some(expected_wait_retry_confirmed.as_str())
            || existing.detail.as_deref() == Some(expected_wait_retry_unconfirmed.as_str())))
        || (existing.state == "queued"
            && existing.detail.as_deref() == Some(expected_claim.as_str())
            && existing.worker_pid == Some(journal.claimed_worker_pid))
        || (existing.state == "program_chosen_pending_new_owner"
            && (existing.detail.as_deref() == Some(expected_unconfirmed.as_str())
                || existing.detail.as_deref() == Some(expected_wait_retry_confirmed.as_str())
                || existing.detail.as_deref() == Some(expected_wait_retry_unconfirmed.as_str())))
        || (existing.state == "failed"
            && existing.detail.as_deref() == Some(STOCK_DEAD_WORKER_RECOVERY_DETAIL)
            && existing.worker_pid == Some(journal.claimed_worker_pid));
    if !eligible {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let target_detail = bridge_chosen_detail_marker(journal, grant_completion);
    let reconciled = store
        .reconcile_chosen_job_if_unchanged(&existing, &target_detail, super::now_ms_i64(), || {
            Ok(read_existing_bridge_journal(&paths.config_dir)?.as_ref() == Some(journal))
        })
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    if !reconciled {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }
    Ok(true)
}

fn ensure_no_conflicting_app_tx(config_dir: &Path) -> Result<(), String> {
    service_manager::ensure_no_conflicting_app_transaction(config_dir)
        .map_err(|_| "legacy_bridge_refused:conflicting_transaction".to_owned())
}

pub(super) fn is_bridge_claim_detail(detail: Option<&str>) -> bool {
    detail.is_some_and(|value| value.starts_with(BRIDGE_CLAIM_DETAIL_PREFIX))
}

pub(super) fn is_bridge_chosen_detail(detail: Option<&str>) -> bool {
    detail.is_some_and(|value| value.starts_with(BRIDGE_CHOSEN_DETAIL_PREFIX))
}

pub(super) fn bridge_claim_detail_marker(
    epoch: u64,
    edge_serial: u64,
    pair_digest: &str,
) -> String {
    format!("{BRIDGE_CLAIM_DETAIL_PREFIX}epoch={epoch}:serial={edge_serial}:pair={pair_digest}")
}

fn validate_fresh_job_pid(worker_pid: Option<u32>) -> Result<(), String> {
    match worker_pid {
        None => Ok(()),
        Some(pid) if pid == std::process::id() => Ok(()),
        Some(_) => Err("legacy_bridge_refused:attempt".to_owned()),
    }
}

fn validate_journal_base_invariants(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    expected_target_version: &str,
) -> Result<(), String> {
    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    };
    let instance_key = paths.instance.name().unwrap_or("default");
    if journal.schema_version != 1
        || !super::valid_job_id(&journal.job_id)
        || journal.instance != instance_key
        || journal.epoch == 0
        || journal.edge_serial == 0
        || journal.claimed_worker_pid == 0
        || journal.initial_worker_pid == Some(0)
        || journal.source_owner_pid == Some(0)
        || journal.source_owner_start_sec.is_some() != journal.source_owner_start_usec.is_some()
        || journal.handoff_observed_owner_pid == Some(0)
        || journal.handoff_observed_owner_start_sec.is_some()
            != journal.handoff_observed_owner_start_usec.is_some()
        || (journal.handoff_observed_owner_start_sec.is_some()
            && journal.handoff_observed_owner_pid.is_none())
        || journal
            .handoff_observed_owner_pids
            .iter()
            .any(|ident| ident.pid == 0 || ident.start_sec.is_some() != ident.start_usec.is_some())
        || journal_has_contradictory_handoff_flags(journal)
        || ((journal.handoff_restore_reason.is_some() || journal.handoff_retry_reason.is_some())
            && journal.phase != BridgeTxPhase::Chosen)
        || journal.service_label.is_empty()
        || !valid_sha256(&journal.pair_digest)
        || !valid_sha256(&journal.source_sha256)
        || !valid_sha256(&journal.target_sha256)
        || !valid_sha256(&journal.source_plist_sha256)
        || !valid_sha256(&journal.target_plist_sha256)
        || journal_effective_target_version(journal) != bridge_version
        || journal
            .target_platform
            .as_deref()
            .is_some_and(|platform| super::current_target().ok() != Some(platform))
        || journal
            .target_asset_name
            .as_deref()
            .is_some_and(|asset| !super::valid_asset_name(asset))
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let expected_source_gen = format!("rust-{}", &journal.source_sha256[..16]);
    let expected_target_gen = format!("rust-{}", &journal.target_sha256[..16]);
    if journal.source_generation != expected_source_gen
        || journal.target_generation != expected_target_gen
        || journal.source_generation == journal.target_generation
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    Ok(())
}

fn validate_journal_invariants(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    expected_target_version: &str,
) -> Result<(), String> {
    if journal.phase == BridgeTxPhase::OwnerConfirmed {
        return Err("legacy_bridge_refused:owner_already_confirmed".to_owned());
    }
    validate_journal_base_invariants(paths, journal, expected_target_version)?;
    if journal.business_admitted
        || journal.confirmed_owner_pid.is_some()
        || journal.confirmed_owner_start_sec.is_some()
        || journal.confirmed_owner_start_usec.is_some()
        || journal.confirmed_owner_vnode_dev.is_some()
        || journal.confirmed_owner_vnode_ino.is_some()
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    Ok(())
}

fn continue_bridge_from_journal(
    paths: &RuntimePaths,
    preflight_snapshot: Option<&UpdateJobSnapshot>,
    journal: BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
    superseding_j2: Option<&UpdateJobSnapshot>,
    expected_target_version: &str,
) -> Result<ExitCode, String> {
    let record_step = |_step: &'static str| {
        #[cfg(test)]
        if let Some(harness) = test_harness {
            harness.record_step(_step);
        }
    };

    let allow_named = test_harness.is_some_and(|h| {
        #[cfg(test)]
        {
            h.allow_named_instance
        }
        #[cfg(not(test))]
        match *h {}
    });
    if !paths.instance.is_default() && !allow_named {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    validate_journal_invariants(paths, &journal, expected_target_version)?;

    if journal.phase == BridgeTxPhase::OwnerConfirmed {
        return Err("legacy_bridge_refused:owner_already_confirmed".to_owned());
    }
    if journal.phase == BridgeTxPhase::Chosen {
        return handle_chosen_direct_reentry(
            paths,
            preflight_snapshot,
            &journal,
            test_harness,
            expected_target_version,
        );
    }

    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    };
    record_step("journal_reentry");
    let preflight_snapshot =
        preflight_snapshot.ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    let job = &preflight_snapshot.job;
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    let preflight_stock_overwritten = is_stock_v141_dead_worker_overwrite(job, &journal, paths);
    if job.job_id != journal.job_id
        || (job.state != "queued" && !preflight_stock_overwritten)
        || job.version != bridge_version
        || journal_effective_target_version(&journal) != bridge_version
        || job.target != target_platform
        || job.sha256 != journal.target_sha256
        || journal
            .target_asset_name
            .as_deref()
            .is_some_and(|asset| job.asset_name != asset)
        || u64::try_from(job.created_at).ok() != Some(journal.epoch)
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if job.state_schema_source != crate::state_store::SCHEMA_VERSION
        || job.state_schema_target != crate::state_store::SCHEMA_VERSION
    {
        return Err("legacy_bridge_refused:incompatible".to_owned());
    }

    crate::update_scheduler::ensure_updates_allowed()
        .map_err(|error| format!("legacy_bridge_refused:updates_disabled:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;

    let _preflight_claim_state = classify_resume_claim_state(paths, job, &journal)?;

    record_step("local_observe");
    let pinned = pin_local_split_state_for_resume(
        paths,
        job,
        &journal,
        superseding_j2.map(|s| &s.job),
        test_harness,
    )?;
    let owner_pid = resolve_running_owner_pid(
        &pinned.config_path,
        &pinned.service_label,
        test_harness,
        false,
    )?;
    let owner_s1 = observe_owner_pid(owner_pid)?;
    let worker_s1 = observe_worker_self(&pinned.staged_file, test_harness)?;
    let owner_s2 = observe_owner_pid(owner_pid)?;
    let worker_s2 = observe_worker_self(&pinned.staged_file, test_harness)?;

    let _live = LiveAttempt::from_platform_observations(
        job.job_id.clone(),
        pinned.instance_key.clone(),
        pinned.config_path.clone(),
        &pinned.config_file,
        &pinned.business_store_file,
        &owner_s1,
        &owner_s2,
        journal.source_sha256.clone(),
        &pinned.installed_file,
        &worker_s1,
        &worker_s2,
        journal.target_sha256.clone(),
        &pinned.staged_file,
        ServiceLayout::SplitCandidateV1,
        journal.source_generation.clone(),
        journal.epoch,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;

    record_step("credential_read");
    let cas_override = test_harness.and_then(|h| {
        #[cfg(test)]
        {
            h.cas_client_override.clone()
        }
        #[cfg(not(test))]
        match *h {}
    });
    let cas_client = match cas_override {
        Some(client) => client,
        None => EdgeCasClient::from_paths(paths)
            .map_err(|error| format!("legacy_bridge_refused:{}", error.code()))?,
    };

    record_step("edge_consume");
    let cas_req = EdgeCasRequest {
        attempt_id: journal.job_id.clone(),
        instance: journal.instance.clone(),
        epoch: journal.epoch,
        pair_digest: journal.pair_digest.clone(),
    };
    let (edge_serial, _idempotent_replay) = evaluate_edge_cas_consume(&cas_client, &cas_req)
        .map_err(|error| format!("legacy_bridge_refused:consume:{error}"))?;
    if edge_serial != journal.edge_serial {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let lease = ServiceMutationLease::acquire(&pinned.config_path)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    record_step("lease_recheck");

    crate::update_scheduler::ensure_updates_allowed()
        .map_err(|error| format!("legacy_bridge_refused:updates_disabled:{error}"))?;
    ensure_no_conflicting_app_tx(&pinned.config_path)?;

    let existing_journal = read_existing_bridge_journal(&pinned.config_path)?
        .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if existing_journal != journal {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let under_lease_snapshot = UpdateStore::read_existing_job_snapshot(paths, &job.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    let under_lease_stock_overwritten =
        is_stock_v141_dead_worker_overwrite(&under_lease_snapshot.job, &journal, paths);
    if under_lease_snapshot.store_identity != preflight_snapshot.store_identity
        || !resume_job_matches_under_lease(
            job,
            &under_lease_snapshot.job,
            under_lease_stock_overwritten,
        )
    {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }
    let under_lease_j2 = match superseding_j2 {
        Some(j2_preflight) => {
            let j2_now = UpdateStore::read_existing_job_snapshot(paths, &j2_preflight.job.job_id)
                .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
                .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
            if j2_now.store_identity != j2_preflight.store_identity
                || !j2_matches_under_lease(&j2_preflight.job, &j2_now.job, true)
            {
                return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
            }
            let j2_staged_identity = verify_job_matches_journal_target_identity(
                paths,
                &j2_now.job,
                &existing_journal,
                bridge_version,
            )?;
            let expected_dead_j2_pid = match j2_now.job.worker_pid {
                Some(0) => return Err("legacy_bridge_refused:attempt".to_owned()),
                Some(pid) if pid != std::process::id() => {
                    prove_previous_executor_gone(pid)?;
                    Some(pid)
                }
                _ => None,
            };
            Some((j2_now, expected_dead_j2_pid, j2_staged_identity))
        }
        None => None,
    };
    let resume_claim_state =
        classify_resume_claim_state(paths, &under_lease_snapshot.job, &journal)?;

    let under_lease_pinned = pin_local_split_state_for_resume(
        paths,
        &under_lease_snapshot.job,
        &journal,
        under_lease_j2.as_ref().map(|(s, _, _)| &s.job),
        test_harness,
    )?;
    if !pinned.same_object_identities(&under_lease_pinned) {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let under_lease_owner_pid = resolve_running_owner_pid(
        &under_lease_pinned.config_path,
        &under_lease_pinned.service_label,
        test_harness,
        true,
    )?;
    if under_lease_owner_pid != owner_pid {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    let owner_recheck = observe_owner_pid(under_lease_owner_pid)?;
    let worker_recheck = observe_worker_self(&under_lease_pinned.staged_file, test_harness)?;
    if owner_recheck.lifetime != owner_s1.lifetime
        || owner_recheck.text_vnode != owner_s1.text_vnode
        || worker_recheck.lifetime != worker_s1.lifetime
        || worker_recheck.text_vnode != worker_s1.text_vnode
    {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    let _rechecked_live = LiveAttempt::from_platform_observations(
        under_lease_snapshot.job.job_id.clone(),
        under_lease_pinned.instance_key.clone(),
        under_lease_pinned.config_path.clone(),
        &under_lease_pinned.config_file,
        &under_lease_pinned.business_store_file,
        &owner_s1,
        &owner_recheck,
        journal.source_sha256.clone(),
        &under_lease_pinned.installed_file,
        &worker_s1,
        &worker_recheck,
        journal.target_sha256.clone(),
        &under_lease_pinned.staged_file,
        ServiceLayout::SplitCandidateV1,
        journal.source_generation.clone(),
        journal.epoch,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;

    let journal_path = under_lease_pinned
        .config_path
        .join("update/bridge-tx/active.json");
    let expected_claim_detail =
        bridge_claim_detail_marker(journal.epoch, journal.edge_serial, &journal.pair_digest);
    let claimed_journal = match journal.phase {
        BridgeTxPhase::Chosen | BridgeTxPhase::OwnerConfirmed => {
            unreachable!("handled before lease")
        }
        BridgeTxPhase::Claiming => {
            let claimed_pid = match resume_claim_state {
                ResumeClaimState::Committed { claimed_pid } => claimed_pid,
                ResumeClaimState::Uncommitted {
                    expected_dead_db_pid,
                } => {
                    let reclaiming_journal = BridgeProgramTxJournal {
                        claimed_worker_pid: std::process::id(),
                        initial_worker_pid: journal.initial_worker_pid.or(expected_dead_db_pid),
                        phase: BridgeTxPhase::Claiming,
                        ..journal.clone()
                    };
                    write_bridge_journal(&journal_path, &reclaiming_journal)
                        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
                    record_step("claim_job");
                    let (claimed_store, claimed_job) =
                        UpdateStore::open_and_claim_bridge_queued_job(
                            paths,
                            &under_lease_snapshot,
                            Some(under_lease_pinned.staged_identity),
                            std::process::id(),
                            expected_dead_db_pid,
                            &expected_claim_detail,
                            super::now_ms_i64(),
                        )
                        .map_err(|error| format!("legacy_bridge_refused:claim:{error}"))?;
                    drop(claimed_store);
                    if claimed_job.detail.as_deref() != Some(expected_claim_detail.as_str())
                        || claimed_job.worker_pid != Some(std::process::id())
                    {
                        return Err(
                            "legacy_bridge_refused:claim:claim marker missing after commit"
                                .to_owned(),
                        );
                    }
                    let pid = claimed_job.worker_pid.unwrap_or_else(std::process::id);

                    #[cfg(test)]
                    if let Some(harness) = test_harness
                        && harness.exit_after_claim_before_claimed_journal()
                    {
                        std::process::exit(76);
                    }
                    pid
                }
            };

            record_step("journal_persist");
            let updated = BridgeProgramTxJournal {
                claimed_worker_pid: claimed_pid,
                phase: BridgeTxPhase::Claimed,
                ..journal.clone()
            };
            write_bridge_journal(&journal_path, &updated)
                .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
            updated
        }
        BridgeTxPhase::Claimed => journal.clone(),
    };

    install_immutable_target_generation(
        &under_lease_pinned.config_path,
        &claimed_journal.target_generation,
        &under_lease_pinned.staged_file,
        &claimed_journal.target_sha256,
    )
    .map_err(|error| format!("legacy_bridge_refused:stage_generation:{error}"))?;

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.crash_after_journal_before_choose()
    {
        return Err(
            "legacy_bridge_refused:uncertain_commit:simulated_crash_before_choose".to_owned(),
        );
    }

    let launchd = resolve_bridge_launchd_ops(&under_lease_pinned.config_path, test_harness)?;
    schedule_bridge_recovery_before_switch(paths, &claimed_journal, launchd.as_ref())?;
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_recovery_scheduled_before_choose()
    {
        std::process::exit(83);
    }

    record_step("choose_program");
    let chosen_journal = match commit_program_choice(
        &under_lease_pinned,
        &claimed_journal.target_generation,
        &journal_path,
        &claimed_journal,
        matches!(journal.phase, BridgeTxPhase::Claimed),
        test_harness,
    ) {
        Ok(chosen) => chosen,
        Err(error) => {
            cleanup_pre_switch_recovery_on_choice_abort(
                &under_lease_pinned.config_path,
                &claimed_journal,
                launchd.as_ref(),
            );
            return Err(format!("legacy_bridge_refused:uncertain_commit:{error}"));
        }
    };

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_chosen_before_edge_complete()
    {
        std::process::exit(84);
    }
    record_step("edge_complete");
    let (final_journal, grant_completion) = complete_and_record_chosen_journal(
        paths,
        &cas_client,
        &cas_req,
        claimed_journal.edge_serial,
        &journal_path,
        chosen_journal,
    );
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_chosen_confirmed_before_row_reconcile()
    {
        std::process::exit(80);
    }
    reconcile_handoff_in_progress_job_row(paths, &final_journal, grant_completion, bridge_version)?;
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.exit_after_row_reconcile_before_handoff()
    {
        std::process::exit(82);
    }
    record_step("launchd_handoff");
    let final_journal = handoff_launchd_owner(
        paths,
        &final_journal,
        grant_completion,
        launchd.as_ref(),
        test_harness,
    )?;
    reconcile_chosen_job_row(paths, &final_journal, grant_completion, bridge_version)?;
    if let Some((j2_now, expected_dead_j2_pid, j2_staged_identity)) = under_lease_j2.as_ref() {
        let supersede_detail = format!(
            "superseded by bridged program choice for {}",
            final_journal.job_id
        );
        let mut store = UpdateStore::open(paths)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        let superseded = store
            .supersede_queued_job_if_unchanged(
                &j2_now.job,
                std::process::id(),
                *expected_dead_j2_pid,
                &supersede_detail,
                super::now_ms_i64(),
                || {
                    if read_existing_bridge_journal(&paths.config_dir)?.as_ref()
                        != Some(&final_journal)
                    {
                        return Ok(false);
                    }
                    if let Some(dead_pid) = *expected_dead_j2_pid
                        && prove_previous_executor_gone(dead_pid).is_err()
                    {
                        return Ok(false);
                    }
                    if j2_staged_file_identity(paths, &j2_now.job).ok() != Some(*j2_staged_identity)
                    {
                        return Ok(false);
                    }
                    Ok(true)
                },
            )
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        drop(store);
        if !superseded {
            return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
        }
        super::cleanup_staging(
            paths,
            Path::new(&j2_now.job.binary_path),
            &j2_now.job.job_id,
        );
    }
    drop(lease);
    write_bridge_pending_json(&final_journal.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn handle_chosen_direct_reentry(
    paths: &RuntimePaths,
    preflight_snapshot: Option<&UpdateJobSnapshot>,
    journal: &BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
    expected_target_version: &str,
) -> Result<ExitCode, String> {
    ensure_no_conflicting_app_tx(&paths.config_dir)?;
    let launchd = resolve_bridge_launchd_ops(&paths.config_dir, test_harness)?;
    if journal.handoff_restore_reason.is_none() && journal.edge_complete_confirmed {
        let row_snapshot = match preflight_snapshot {
            Some(snapshot) if snapshot.job.job_id == journal.job_id => Some(snapshot.job.clone()),
            _ => UpdateStore::read_existing_job_snapshot(paths, &journal.job_id)
                .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
                .map(|snapshot| snapshot.job),
        };
        if row_snapshot
            .as_ref()
            .is_some_and(|row| chosen_row_already_reconciled(row, journal, "confirmed"))
        {
            match inspect_target_handoff_state(launchd.as_ref(), journal) {
                TargetHandoffObservation::TargetLive => {
                    return Err(
                        "legacy_bridge_refused:uncertain_commit:program_already_chosen".to_owned(),
                    );
                }
                TargetHandoffObservation::Unknown(err) => {
                    return Err(format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:{err}"
                    ));
                }
                TargetHandoffObservation::TargetNotLive => {}
            }
        }
    }

    let lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;
    let current_journal = read_existing_bridge_journal(&paths.config_dir)?
        .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if current_journal != *journal {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if current_journal.handoff_restore_reason.is_some() {
        let plist_path = resolve_split_plist_path(&current_journal)
            .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
        let restore_err = complete_handoff_restore_under_lease(
            paths,
            &current_journal,
            &plist_path,
            launchd.as_ref(),
            false,
            test_harness,
        );
        drop(lease);
        return Err(restore_err);
    }
    if current_journal.handoff_completed {
        match inspect_target_handoff_state(launchd.as_ref(), &current_journal) {
            TargetHandoffObservation::TargetLive => {
                if current_journal.edge_complete_confirmed {
                    let store = UpdateStore::open(paths)
                        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
                    let existing = store
                        .update_job(&current_journal.job_id)
                        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
                    if existing.as_ref().is_some_and(|row| {
                        chosen_row_already_reconciled(row, &current_journal, "confirmed")
                    }) {
                        return Err(
                            "legacy_bridge_refused:uncertain_commit:program_already_chosen"
                                .to_owned(),
                        );
                    }
                    drop(store);
                }
            }
            TargetHandoffObservation::Unknown(err) => {
                return Err(format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:{err}"
                ));
            }
            TargetHandoffObservation::TargetNotLive => {
                let res = begin_and_complete_post_handoff_source_restore_under_lease(
                    paths,
                    &current_journal,
                    launchd.as_ref(),
                    "post_handoff_target_not_live",
                    false,
                    test_harness,
                );
                drop(lease);
                return match res {
                    Ok(ExitCode::SUCCESS) => {
                        Err("legacy_bridge_refused:owner_already_confirmed".to_owned())
                    }
                    Ok(code) => Ok(code),
                    Err(err) => Err(err),
                };
            }
        }
    } else if current_journal.edge_complete_confirmed {
        let store = UpdateStore::open(paths)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        let existing = store
            .update_job(&current_journal.job_id)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        if existing
            .as_ref()
            .is_some_and(|row| chosen_row_already_reconciled(row, &current_journal, "confirmed"))
        {
            match inspect_target_handoff_state(launchd.as_ref(), &current_journal) {
                TargetHandoffObservation::TargetLive => {
                    return Err(
                        "legacy_bridge_refused:uncertain_commit:program_already_chosen".to_owned(),
                    );
                }
                TargetHandoffObservation::Unknown(err) => {
                    return Err(format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:{err}"
                    ));
                }
                TargetHandoffObservation::TargetNotLive => {}
            }
        }
        drop(store);
    }

    verify_chosen_on_disk_readonly(paths, &current_journal)?;

    let (confirmed, grant_completion) = if current_journal.edge_complete_confirmed {
        (current_journal, "confirmed")
    } else if current_journal.handoff_completed {
        let cas_override = test_harness.and_then(|h| {
            #[cfg(test)]
            {
                h.cas_client_override.clone()
            }
            #[cfg(not(test))]
            match *h {}
        });
        let cas_client = match cas_override {
            Some(client) => client,
            None => EdgeCasClient::from_paths(paths)
                .map_err(|error| format!("legacy_bridge_refused:{}", error.code()))?,
        };
        let cas_req = EdgeCasRequest {
            attempt_id: current_journal.job_id.clone(),
            instance: current_journal.instance.clone(),
            epoch: current_journal.epoch,
            pair_digest: current_journal.pair_digest.clone(),
        };
        cas_client
            .complete(&cas_req, current_journal.edge_serial)
            .map_err(|error| {
                format!("legacy_bridge_refused:uncertain_commit:complete_unconfirmed:{error}")
            })?;

        let confirmed = BridgeProgramTxJournal {
            edge_complete_confirmed: true,
            business_admitted: false,
            ..current_journal.clone()
        };
        let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
        write_bridge_journal(&journal_path, &confirmed)
            .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
        (confirmed, "confirmed")
    } else {
        let cas_override = test_harness.and_then(|h| {
            #[cfg(test)]
            {
                h.cas_client_override.clone()
            }
            #[cfg(not(test))]
            match *h {}
        });
        let cas_client_res = match cas_override {
            Some(client) => Ok(client),
            None => EdgeCasClient::from_paths(paths)
                .map_err(|error| format!("legacy_bridge_refused:{}", error.code())),
        };
        match cas_client_res {
            Ok(cas_client) => {
                let cas_req = EdgeCasRequest {
                    attempt_id: current_journal.job_id.clone(),
                    instance: current_journal.instance.clone(),
                    epoch: current_journal.epoch,
                    pair_digest: current_journal.pair_digest.clone(),
                };
                let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
                complete_and_record_chosen_journal(
                    paths,
                    &cas_client,
                    &cas_req,
                    current_journal.edge_serial,
                    &journal_path,
                    current_journal,
                )
            }
            Err(error) => {
                eprintln!(
                    "[herdr-mcp update] bridge program selection persisted, but Edge CAS client was unavailable for completion retry: {error}"
                );
                (current_journal, "unconfirmed")
            }
        }
    };
    reconcile_handoff_in_progress_job_row(
        paths,
        &confirmed,
        grant_completion,
        expected_target_version,
    )?;
    #[cfg(test)]
    if let Some(harness) = test_harness {
        harness.record_step("launchd_handoff");
    }
    let handoff_journal = handoff_launchd_owner(
        paths,
        &confirmed,
        grant_completion,
        launchd.as_ref(),
        test_harness,
    )?;
    reconcile_chosen_job_row(
        paths,
        &handoff_journal,
        grant_completion,
        expected_target_version,
    )?;
    drop(lease);
    write_bridge_pending_json(&handoff_journal.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn verify_chosen_on_disk_readonly(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
) -> Result<(), String> {
    let home = crate::paths::home_dir()
        .ok_or_else(|| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_dir(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let canonical_config = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    if canonical_config != paths.config_dir {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let snap =
        service_manager::inspect_service_artifacts(&home, &paths.config_dir, &paths.instance);
    if snap.plist_error.is_some() || snap.current_target_error.is_some() {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }
    if snap.service_layout != Some(ServiceLayout::SplitCandidateV1) {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    if snap.label != journal.service_label {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }
    let plist_path = launch_agents.join(format!("{}.plist", snap.label));
    let plist_bytes = read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist")
        .map_err(|_| "legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned())?;
    if sha256_bytes(&plist_bytes) != journal.target_plist_sha256 {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned());
    }

    let runtime_dir = paths.config_dir.join("runtime");
    let current_link = runtime_dir.join("current");
    let current_meta = fs::symlink_metadata(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if !current_meta.file_type().is_symlink() {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }
    let actual_rel = fs::read_link(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if actual_rel != PathBuf::from("generations").join(&journal.target_generation) {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }

    let store_path = paths.config_dir.join("state.db");
    ensure_real_regular_file(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let config_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let store_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let install_identity = file_object_identity(&config_file)?;
    let store_identity = file_object_identity(&store_file)?;
    if install_identity.dev != journal.install_dev
        || install_identity.ino != journal.install_ino
        || store_identity.dev != journal.store_dev
        || store_identity.ino != journal.store_ino
    {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let target_bin = runtime_dir
        .join("generations")
        .join(&journal.target_generation)
        .join("herdr-mcp");
    ensure_real_regular_file(&target_bin)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
    let target_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target_bin)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
    verify_open_file_sha256(&target_file, &journal.target_sha256)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;

    Ok(())
}

fn j2_matches_under_lease(
    preflight: &UpdateJobRecord,
    under_lease: &UpdateJobRecord,
    allow_dead_worker_pid: bool,
) -> bool {
    let self_pid = std::process::id();
    let base_match = preflight.job_id == under_lease.job_id
        && preflight.version == under_lease.version
        && preflight.target == under_lease.target
        && preflight.asset_name == under_lease.asset_name
        && preflight.sha256 == under_lease.sha256
        && preflight.binary_path == under_lease.binary_path
        && preflight.state_schema_source == under_lease.state_schema_source
        && preflight.state_schema_target == under_lease.state_schema_target
        && preflight.state == "queued"
        && under_lease.state == "queued"
        && preflight.detail == under_lease.detail
        && preflight.created_at == under_lease.created_at;
    if !base_match {
        return false;
    }
    match (preflight.worker_pid, under_lease.worker_pid) {
        (None, None) => preflight.updated_at == under_lease.updated_at,
        (None, Some(pid)) => pid == self_pid && under_lease.updated_at >= preflight.updated_at,
        (Some(p1), Some(p2)) => {
            p1 == p2
                && p1 != 0
                && (allow_dead_worker_pid || p1 == self_pid)
                && preflight.updated_at == under_lease.updated_at
        }
        (Some(_), None) => false,
    }
}

fn validate_convergence_job_pid(worker_pid: Option<u32>) -> Result<(), String> {
    match worker_pid {
        None => Ok(()),
        Some(0) => Err("legacy_bridge_refused:attempt".to_owned()),
        Some(pid) if pid == std::process::id() => Ok(()),
        Some(prev_pid) => prove_previous_executor_gone(prev_pid),
    }
}

fn verify_j2_staged_file_matches_journal(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
) -> Result<FileObjectIdentity, String> {
    let staged_path = Path::new(&job.binary_path);
    if !super::binary_is_confined(paths, staged_path, &job.job_id) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let update_dir = paths.config_dir.join("update");
    let jobs_dir = update_dir.join("jobs");
    let job_dir = jobs_dir.join(&job.job_id);
    for dir in [
        paths.config_dir.as_path(),
        update_dir.as_path(),
        jobs_dir.as_path(),
        job_dir.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    }
    ensure_real_regular_file(staged_path)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(staged_path)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    verify_open_file_sha256(&file, &journal.target_sha256)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    file_object_identity(&file).map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())
}

fn j2_staged_file_identity(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
) -> Result<FileObjectIdentity, String> {
    let staged_path = Path::new(&job.binary_path);
    if !super::binary_is_confined(paths, staged_path, &job.job_id) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    ensure_real_regular_file(staged_path)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(staged_path)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    file_object_identity(&file).map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())
}

fn verify_job_matches_journal_target_identity(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
    expected_target_version: &str,
) -> Result<FileObjectIdentity, String> {
    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    };
    let target_platform = super::current_target()
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let expected_platform = journal
        .target_platform
        .as_deref()
        .unwrap_or(target_platform);
    let expected_version = journal_effective_target_version(journal);
    if expected_version != bridge_version {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let expected_asset_name = match journal.target_asset_name.as_deref() {
        Some(asset) => asset.to_owned(),
        None => {
            let j1 = UpdateStore::read_existing_job_snapshot(paths, &journal.job_id)
                .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?
                .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?
                .job;
            if j1.version != expected_version
                || j1.target != expected_platform
                || j1.sha256 != journal.target_sha256
                || !super::valid_asset_name(&j1.asset_name)
            {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
            j1.asset_name
        }
    };
    if job.target != target_platform
        || job.target != expected_platform
        || job.version != bridge_version
        || job.version != expected_version
        || !super::valid_asset_name(&job.asset_name)
        || job.asset_name != expected_asset_name
        || !valid_sha256(&job.sha256)
        || job.sha256 != journal.target_sha256
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    verify_j2_staged_file_matches_journal(paths, job, journal)
}

fn validate_j2_for_convergence<'a>(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&'a UpdateJobSnapshot>,
    journal: &BridgeProgramTxJournal,
    is_post_switch_convergence: bool,
    expected_target_version: &str,
) -> Result<&'a UpdateJobSnapshot, String> {
    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    };
    let j2_snapshot =
        snapshot.ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    let j2 = &j2_snapshot.job;
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    if j2.job_id != job_id
        || j2.state != "queued"
        || j2.version != bridge_version
        || journal_effective_target_version(journal) != bridge_version
        || j2.target != target_platform
        || !valid_sha256(&j2.sha256)
        || is_bridge_claim_detail(j2.detail.as_deref())
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if j2.state_schema_source != crate::state_store::SCHEMA_VERSION
        || j2.state_schema_target != crate::state_store::SCHEMA_VERSION
    {
        return Err("legacy_bridge_refused:incompatible".to_owned());
    }
    if is_post_switch_convergence {
        verify_job_matches_journal_target_identity(paths, j2, journal, bridge_version)?;
    }
    let j2_epoch = u64::try_from(j2.created_at)
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(|| "legacy_bridge_refused:attempt".to_owned())?;
    let _ = j2_epoch;
    if is_post_switch_convergence {
        validate_convergence_job_pid(j2.worker_pid)?;
    } else {
        validate_fresh_job_pid(j2.worker_pid)?;
    }
    Ok(j2_snapshot)
}

fn converge_different_job_with_existing_journal(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
    journal: BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
    allow_retire_for_fresh_attempt: bool,
    expected_target_version: &str,
) -> Option<PreMutationDecision> {
    let allow_named = test_harness.is_some_and(|h| {
        #[cfg(test)]
        {
            h.allow_named_instance
        }
        #[cfg(not(test))]
        match *h {}
    });
    if !paths.instance.is_default() && !allow_named {
        return Some(PreMutationDecision::Handled(Err(
            "legacy_bridge_refused:unknown_owner".to_owned(),
        )));
    }
    if let Err(err) = validate_journal_invariants(paths, &journal, expected_target_version) {
        return Some(PreMutationDecision::Handled(Err(err)));
    }
    if let Err(err) = crate::update_scheduler::ensure_updates_allowed() {
        return Some(PreMutationDecision::Handled(Err(format!(
            "legacy_bridge_refused:updates_disabled:{err}"
        ))));
    }
    if let Err(err) = ensure_no_conflicting_app_tx(&paths.config_dir) {
        return Some(PreMutationDecision::Handled(Err(err)));
    }
    if journal.phase == BridgeTxPhase::Chosen && journal.handoff_restore_reason.is_some() {
        let j2_snapshot = match validate_j2_for_convergence(
            paths,
            job_id,
            snapshot,
            &journal,
            false,
            expected_target_version,
        ) {
            Ok(snap) => snap,
            Err(err) => return Some(PreMutationDecision::Handled(Err(err))),
        };
        let _ = j2_snapshot;
        let lease = match ServiceMutationLease::acquire(&paths.config_dir) {
            Ok(lease) => lease,
            Err(error) => {
                return Some(PreMutationDecision::Handled(Err(format!(
                    "legacy_bridge_refused:lease:{error}"
                ))));
            }
        };
        if let Err(err) = ensure_no_conflicting_app_tx(&paths.config_dir) {
            return Some(PreMutationDecision::Handled(Err(err)));
        }
        let current_journal = match read_existing_bridge_journal(&paths.config_dir) {
            Ok(Some(current)) if current == journal => current,
            Ok(_) => {
                return Some(PreMutationDecision::Handled(Err(
                    "legacy_bridge_refused:conflicting_journal".to_owned(),
                )));
            }
            Err(err) => return Some(PreMutationDecision::Handled(Err(err))),
        };
        let launchd = match resolve_bridge_launchd_ops(&paths.config_dir, test_harness) {
            Ok(launchd) => launchd,
            Err(err) => return Some(PreMutationDecision::Handled(Err(err))),
        };
        let plist_path = match resolve_split_plist_path(&current_journal) {
            Ok(path) => path,
            Err(err) => {
                return Some(PreMutationDecision::Handled(Err(format!(
                    "legacy_bridge_refused:local_identity:{err}"
                ))));
            }
        };
        let restore_err = complete_handoff_restore_under_lease(
            paths,
            &current_journal,
            &plist_path,
            launchd.as_ref(),
            false,
            test_harness,
        );
        drop(lease);
        if allow_retire_for_fresh_attempt
            && matches!(read_existing_bridge_journal(&paths.config_dir), Ok(None))
        {
            return None;
        }
        return Some(PreMutationDecision::Handled(Err(restore_err)));
    }
    let is_post_switch_convergence = journal.phase == BridgeTxPhase::Chosen
        || (journal.phase == BridgeTxPhase::Claimed && current_points_to_target(paths, &journal));
    let j2_snapshot = match validate_j2_for_convergence(
        paths,
        job_id,
        snapshot,
        &journal,
        is_post_switch_convergence,
        expected_target_version,
    ) {
        Ok(snap) => snap,
        Err(err) => return Some(PreMutationDecision::Handled(Err(err))),
    };

    // Branch 1b: J1 already Chosen — never touch current/plist, retry unconfirmed complete if
    // needed, reconcile J1 row, and supersede J2 so status never stays stuck in_progress.
    if journal.phase == BridgeTxPhase::Chosen {
        return Some(PreMutationDecision::Handled(converge_j2_onto_chosen_j1(
            paths,
            j2_snapshot,
            journal,
            test_harness,
            expected_target_version,
        )));
    }

    // Branch 1a: J1 Claimed and current already switched to target (mid-choice) — finish J1's
    // choice with J1's grant tuple, then supersede J2. Never perform a second choice.
    if journal.phase == BridgeTxPhase::Claimed && current_points_to_target(paths, &journal) {
        let j1_snapshot = match UpdateStore::read_existing_job_snapshot(paths, &journal.job_id) {
            Ok(snap) => snap,
            Err(err) => {
                return Some(PreMutationDecision::Handled(Err(format!(
                    "legacy_bridge_refused:job_store:{err}"
                ))));
            }
        };
        return Some(PreMutationDecision::Handled(continue_bridge_from_journal(
            paths,
            j1_snapshot.as_ref(),
            journal,
            test_harness,
            Some(j2_snapshot),
            expected_target_version,
        )));
    }

    // Branch 1c: Pre-switch J1 (`Claiming`, or `Claimed` with current/plist still at source) and
    // J1's claimer is ProcessGone -> durably retire J1's journal and let J2 run fresh with its own epoch.
    if !allow_retire_for_fresh_attempt {
        return Some(PreMutationDecision::Handled(Err(
            "legacy_bridge_refused:conflicting_journal".to_owned(),
        )));
    }
    match retire_pre_switch_bridge_journal_for_j2(paths, j2_snapshot, &journal, test_harness) {
        Ok(()) => None,
        Err(err) => Some(PreMutationDecision::Handled(Err(err))),
    }
}

fn converge_j2_onto_chosen_j1(
    paths: &RuntimePaths,
    j2_snapshot: &UpdateJobSnapshot,
    journal: BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
    expected_target_version: &str,
) -> Result<ExitCode, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;
    let existing_journal = read_existing_bridge_journal(&paths.config_dir)?
        .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if existing_journal != journal || existing_journal.phase != BridgeTxPhase::Chosen {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let under_lease_j2 = UpdateStore::read_existing_job_snapshot(paths, &j2_snapshot.job.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    if under_lease_j2.store_identity != j2_snapshot.store_identity
        || !j2_matches_under_lease(&j2_snapshot.job, &under_lease_j2.job, true)
    {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }
    let j2_staged_identity = verify_job_matches_journal_target_identity(
        paths,
        &under_lease_j2.job,
        &existing_journal,
        expected_target_version,
    )?;
    let expected_dead_j2_pid = match under_lease_j2.job.worker_pid {
        Some(0) => return Err("legacy_bridge_refused:attempt".to_owned()),
        Some(pid) if pid != std::process::id() => {
            prove_previous_executor_gone(pid)?;
            Some(pid)
        }
        _ => None,
    };

    verify_chosen_on_disk_readonly(paths, &existing_journal)?;

    let (final_journal, grant_completion) = if existing_journal.edge_complete_confirmed {
        (existing_journal, "confirmed")
    } else {
        let cas_override = test_harness.and_then(|h| {
            #[cfg(test)]
            {
                h.cas_client_override.clone()
            }
            #[cfg(not(test))]
            match *h {}
        });
        let cas_client_res = match cas_override {
            Some(client) => Ok(client),
            None => EdgeCasClient::from_paths(paths)
                .map_err(|error| format!("legacy_bridge_refused:{}", error.code())),
        };
        match cas_client_res {
            Ok(cas_client) => {
                let cas_req = EdgeCasRequest {
                    attempt_id: existing_journal.job_id.clone(),
                    instance: existing_journal.instance.clone(),
                    epoch: existing_journal.epoch,
                    pair_digest: existing_journal.pair_digest.clone(),
                };
                let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
                complete_and_record_chosen_journal(
                    paths,
                    &cas_client,
                    &cas_req,
                    existing_journal.edge_serial,
                    &journal_path,
                    existing_journal,
                )
            }
            Err(error) => {
                eprintln!(
                    "[herdr-mcp update] bridge program selection persisted, but Edge CAS client was unavailable for completion retry: {error}"
                );
                (existing_journal, "unconfirmed")
            }
        }
    };

    reconcile_handoff_in_progress_job_row(
        paths,
        &final_journal,
        grant_completion,
        expected_target_version,
    )?;
    let launchd = resolve_bridge_launchd_ops(&paths.config_dir, test_harness)?;
    let final_journal = handoff_launchd_owner(
        paths,
        &final_journal,
        grant_completion,
        launchd.as_ref(),
        test_harness,
    )?;
    reconcile_chosen_job_row(
        paths,
        &final_journal,
        grant_completion,
        expected_target_version,
    )?;
    let supersede_detail = format!(
        "superseded by bridged program choice for {}",
        final_journal.job_id
    );
    let mut store = UpdateStore::open(paths)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    let superseded = store
        .supersede_queued_job_if_unchanged(
            &under_lease_j2.job,
            std::process::id(),
            expected_dead_j2_pid,
            &supersede_detail,
            super::now_ms_i64(),
            || {
                if read_existing_bridge_journal(&paths.config_dir)?.as_ref() != Some(&final_journal)
                {
                    return Ok(false);
                }
                if let Some(dead_pid) = expected_dead_j2_pid
                    && prove_previous_executor_gone(dead_pid).is_err()
                {
                    return Ok(false);
                }
                if j2_staged_file_identity(paths, &under_lease_j2.job).ok()
                    != Some(j2_staged_identity)
                {
                    return Ok(false);
                }
                Ok(true)
            },
        )
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    drop(store);
    if !superseded {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }
    super::cleanup_staging(
        paths,
        Path::new(&under_lease_j2.job.binary_path),
        &under_lease_j2.job.job_id,
    );
    drop(lease);
    write_bridge_pending_json(&final_journal.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn retire_pre_switch_bridge_journal_for_j2(
    paths: &RuntimePaths,
    j2_snapshot: &UpdateJobSnapshot,
    journal: &BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<(), String> {
    let j2 = &j2_snapshot.job;
    let j2_epoch = u64::try_from(j2.created_at)
        .ok()
        .filter(|&value| value > journal.epoch)
        .ok_or_else(|| "legacy_bridge_refused:attempt".to_owned())?;
    let _ = j2_epoch;
    let j2_binary = Path::new(&j2.binary_path);
    if !super::binary_is_confined(paths, j2_binary, &j2.job_id) {
        return Err("legacy_bridge_refused:attempt".to_owned());
    }
    ensure_real_regular_file(j2_binary).map_err(|_| "legacy_bridge_refused:attempt".to_owned())?;

    let _lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;
    let existing_journal = read_existing_bridge_journal(&paths.config_dir)?
        .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if existing_journal != *journal
        || !matches!(
            existing_journal.phase,
            BridgeTxPhase::Claiming | BridgeTxPhase::Claimed
        )
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let under_lease_j2 = UpdateStore::read_existing_job_snapshot(paths, &j2.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    if under_lease_j2.store_identity != j2_snapshot.store_identity
        || !j2_matches_under_lease(j2, &under_lease_j2.job, false)
    {
        return Err("legacy_bridge_refused:job_changed_under_lock".to_owned());
    }

    // Verify source runtime/current and split plist have not been switched yet, and identities match.
    let home = crate::paths::home_dir()
        .ok_or_else(|| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_dir(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let canonical_config = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    if canonical_config != paths.config_dir {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }
    let snap =
        service_manager::inspect_service_artifacts(&home, &paths.config_dir, &paths.instance);
    if snap.plist_error.is_some() || snap.current_target_error.is_some() {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }
    if snap.service_layout != Some(ServiceLayout::SplitCandidateV1) {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    if snap.label != existing_journal.service_label {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let current_link = paths.config_dir.join("runtime/current");
    let current_meta = fs::symlink_metadata(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if !current_meta.file_type().is_symlink() {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }
    let actual_rel_current = fs::read_link(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if actual_rel_current != PathBuf::from("generations").join(&existing_journal.source_generation)
    {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }

    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }
    let plist_path = launch_agents.join(format!("{}.plist", snap.label));
    let observed_plist_bytes =
        read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist").map_err(|_| {
            "legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned()
        })?;
    if sha256_bytes(&observed_plist_bytes) != existing_journal.source_plist_sha256 {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned());
    }

    let store_path = paths.config_dir.join("state.db");
    ensure_real_regular_file(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let config_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let store_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let install_identity = file_object_identity(&config_file)?;
    let store_identity = file_object_identity(&store_file)?;
    if install_identity.dev != existing_journal.install_dev
        || install_identity.ino != existing_journal.install_ino
        || store_identity.dev != existing_journal.store_dev
        || store_identity.ino != existing_journal.store_ino
    {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    if existing_journal.claimed_worker_pid != std::process::id() {
        prove_previous_executor_gone(existing_journal.claimed_worker_pid)?;
    }
    if let Some(init_pid) = existing_journal.initial_worker_pid
        && init_pid != existing_journal.claimed_worker_pid
        && init_pid != std::process::id()
    {
        prove_previous_executor_gone(init_pid)?;
    }

    let j1_snapshot = UpdateStore::read_existing_job_snapshot(paths, &existing_journal.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    if let Some(j1) = j1_snapshot.as_ref()
        && matches!(j1.job.state.as_str(), "queued" | "installing")
    {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    // Durably archive J1's journal and optional backup plist before returning for J2's fresh run.
    archive_bridge_tx_files(&paths.config_dir, &existing_journal.job_id, None)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;

    if let Some(j1) = j1_snapshot.as_ref()
        && j1.job.state == "failed"
    {
        let store = UpdateStore::open(paths)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        let retired_detail = format!(
            "previous update worker exited before program switch; retired and superseded by {}",
            under_lease_j2.job.job_id
        );
        store
            .update_update_job(
                &existing_journal.job_id,
                "failed",
                Some(&retired_detail),
                None,
                super::now_ms_i64(),
            )
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    }
    let launchd_override = test_harness.and_then(|h| {
        #[cfg(test)]
        {
            h.launchd_override.as_deref()
        }
        #[cfg(not(test))]
        match *h {}
    });
    if let Err(cancel_err) = cancel_and_cleanup_handoff_recovery(
        &paths.config_dir,
        &existing_journal.job_id,
        launchd_override,
        false,
    ) {
        eprintln!(
            "[herdr-mcp update] pre-switch recovery cleanup deferred after cancel error for {}: {cancel_err}",
            existing_journal.job_id
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeClaimState {
    Committed { claimed_pid: u32 },
    Uncommitted { expected_dead_db_pid: Option<u32> },
}

fn current_points_to_target_in(config_dir: &Path, journal: &BridgeProgramTxJournal) -> bool {
    let current_link = config_dir.join("runtime/current");
    let Ok(meta) = fs::symlink_metadata(&current_link) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(link_target) = fs::read_link(&current_link) else {
        return false;
    };
    link_target == PathBuf::from("generations").join(&journal.target_generation)
}

fn current_points_to_target(paths: &RuntimePaths, journal: &BridgeProgramTxJournal) -> bool {
    current_points_to_target_in(&paths.config_dir, journal)
}

fn is_stock_v141_dead_worker_overwrite(
    job: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
    paths: &RuntimePaths,
) -> bool {
    journal.phase == BridgeTxPhase::Claimed
        && current_points_to_target(paths, journal)
        && job.state == "failed"
        && job.detail.as_deref() == Some(STOCK_DEAD_WORKER_RECOVERY_DETAIL)
        && job.worker_pid == Some(journal.claimed_worker_pid)
}

fn classify_resume_claim_state(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
) -> Result<ResumeClaimState, String> {
    let expected_marker =
        bridge_claim_detail_marker(journal.epoch, journal.edge_serial, &journal.pair_digest);
    let detail_str = job.detail.as_deref();
    if is_bridge_claim_detail(detail_str) && detail_str != Some(expected_marker.as_str()) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let self_pid = std::process::id();
    match journal.phase {
        BridgeTxPhase::Chosen => {
            Err("legacy_bridge_refused:uncertain_commit:program_already_chosen".to_owned())
        }
        BridgeTxPhase::OwnerConfirmed => {
            Err("legacy_bridge_refused:owner_already_confirmed".to_owned())
        }
        BridgeTxPhase::Claimed => {
            let valid_claim = (job.state == "queued"
                && detail_str == Some(expected_marker.as_str())
                && job.worker_pid == Some(journal.claimed_worker_pid))
                || is_stock_v141_dead_worker_overwrite(job, journal, paths);
            if !valid_claim {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
            if journal.claimed_worker_pid != self_pid {
                prove_previous_executor_gone(journal.claimed_worker_pid)?;
            }
            Ok(ResumeClaimState::Committed {
                claimed_pid: journal.claimed_worker_pid,
            })
        }
        BridgeTxPhase::Claiming => {
            if journal.claimed_worker_pid != self_pid {
                prove_previous_executor_gone(journal.claimed_worker_pid)?;
            }
            if detail_str == Some(expected_marker.as_str()) {
                if job.worker_pid != Some(journal.claimed_worker_pid) {
                    return Err("legacy_bridge_refused:conflicting_journal".to_owned());
                }
                return Ok(ResumeClaimState::Committed {
                    claimed_pid: journal.claimed_worker_pid,
                });
            }
            match job.worker_pid {
                None => Ok(ResumeClaimState::Uncommitted {
                    expected_dead_db_pid: None,
                }),
                Some(pid) if pid == self_pid => Ok(ResumeClaimState::Uncommitted {
                    expected_dead_db_pid: None,
                }),
                Some(pid)
                    if pid == journal.claimed_worker_pid
                        || journal.initial_worker_pid == Some(pid) =>
                {
                    prove_previous_executor_gone(pid)?;
                    Ok(ResumeClaimState::Uncommitted {
                        expected_dead_db_pid: Some(pid),
                    })
                }
                Some(_) => Err("legacy_bridge_refused:conflicting_journal".to_owned()),
            }
        }
    }
}

fn prove_previous_executor_gone(prev_pid: u32) -> Result<(), String> {
    if prev_pid == 0 {
        return Err("legacy_bridge_refused:attempt".to_owned());
    }
    let Ok(pid) = libc::pid_t::try_from(prev_pid) else {
        return Err("legacy_bridge_refused:attempt".to_owned());
    };
    match platform_observe_macos::observe_pid(pid) {
        Err(ObserveError::ProcessGone) => Ok(()),
        Ok(_) | Err(_) => Err("legacy_bridge_refused:previous_executor_alive".to_owned()),
    }
}

pub(super) fn read_existing_bridge_journal(
    config_dir: &Path,
) -> Result<Option<BridgeProgramTxJournal>, String> {
    let update_dir = config_dir.join("update");
    ensure_real_dir_if_present(&update_dir)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let tx_dir = update_dir.join("bridge-tx");
    match fs::symlink_metadata(&tx_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("legacy_bridge_refused:conflicting_journal".to_owned()),
    }
    let active_path = tx_dir.join("active.json");
    match fs::symlink_metadata(&active_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() > JOURNAL_MAX_BYTES as u64
            {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("legacy_bridge_refused:conflicting_journal".to_owned()),
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&active_path)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let mut raw = Vec::new();
    file.take(JOURNAL_MAX_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if raw.len() > JOURNAL_MAX_BYTES {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let journal: BridgeProgramTxJournal = serde_json::from_slice(&raw)
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    Ok(Some(journal))
}

pub(super) fn write_bridge_journal(
    path: &Path,
    journal: &BridgeProgramTxJournal,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|error| format!("cannot encode bridge transaction journal: {error}"))?;
    service_manager::atomic_write_fsynced_with_parent_sync(
        path,
        &bytes,
        0o600,
        || {},
        service_manager::sync_dir,
    )
}

fn immutable_job_fields_match(a: &UpdateJobRecord, b: &UpdateJobRecord) -> bool {
    a.job_id == b.job_id
        && a.version == b.version
        && a.target == b.target
        && a.asset_name == b.asset_name
        && a.sha256 == b.sha256
        && a.binary_path == b.binary_path
        && a.state_schema_source == b.state_schema_source
        && a.state_schema_target == b.state_schema_target
        && b.state == "queued"
        && a.detail == b.detail
        && a.created_at == b.created_at
}

fn resume_job_matches_under_lease(
    preflight: &UpdateJobRecord,
    under_lease: &UpdateJobRecord,
    allow_stock_failed: bool,
) -> bool {
    let base_match = preflight.job_id == under_lease.job_id
        && preflight.version == under_lease.version
        && preflight.target == under_lease.target
        && preflight.asset_name == under_lease.asset_name
        && preflight.sha256 == under_lease.sha256
        && preflight.binary_path == under_lease.binary_path
        && preflight.state_schema_source == under_lease.state_schema_source
        && preflight.state_schema_target == under_lease.state_schema_target
        && preflight.created_at == under_lease.created_at;
    if !base_match {
        return false;
    }
    if under_lease.state == "queued" {
        preflight.state == "queued" && preflight.detail == under_lease.detail
    } else if allow_stock_failed && under_lease.state == "failed" {
        (preflight.state == "failed" && preflight.detail == under_lease.detail)
            || (preflight.state == "queued" && preflight.worker_pid == under_lease.worker_pid)
    } else {
        false
    }
}

fn ensure_real_dir(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect directory {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} is not a real directory", path.display()));
    }
    Ok(())
}

fn ensure_real_dir_if_present(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("{} is not a real directory", path.display()));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect directory {}: {error}",
            path.display()
        )),
    }
}

fn ensure_real_regular_file(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect file {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(())
}

fn ensure_executable_regular_file(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect file {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if (meta.mode() & 0o100) == 0 {
        return Err(format!("{} is not executable", path.display()));
    }
    Ok(())
}

fn verify_open_file_sha256(file: &File, expected_sha256: &str) -> Result<Vec<u8>, String> {
    let stamp = |meta: &fs::Metadata| {
        (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.mtime_nsec(),
        )
    };
    let before = file
        .metadata()
        .map_err(|error| format!("cannot stat binary: {error}"))?;
    if !before.is_file() || before.len() == 0 || before.len() > BINARY_MAX_BYTES {
        return Err("binary size is invalid".to_owned());
    }
    let mut reader = file
        .try_clone()
        .map_err(|error| format!("cannot clone binary descriptor: {error}"))?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("cannot rewind binary descriptor: {error}"))?;
    let mut bytes = Vec::with_capacity(before.len() as usize);
    reader
        .take(BINARY_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read binary: {error}"))?;
    let after = file
        .metadata()
        .map_err(|error| format!("cannot re-stat binary: {error}"))?;
    if stamp(&before) != stamp(&after)
        || bytes.len() as u64 != before.len()
        || sha256_bytes(&bytes) != expected_sha256
    {
        return Err("binary digest or object changed".to_owned());
    }
    Ok(bytes)
}

fn build_target_split_plist(
    source_plist_bytes: &[u8],
    expected_source_generation: &str,
    target_generation: &str,
) -> Result<Vec<u8>, String> {
    let mut plist = PlistValue::from_reader(Cursor::new(source_plist_bytes))
        .map_err(|error| format!("cannot parse split plist: {error}"))?;
    let env = plist
        .as_dictionary_mut()
        .and_then(|root| root.get_mut("EnvironmentVariables"))
        .and_then(PlistValue::as_dictionary_mut)
        .ok_or_else(|| "split service EnvironmentVariables missing".to_owned())?;
    let current = env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .and_then(PlistValue::as_string);
    if current != Some(expected_source_generation) {
        return Err("split plist generation mismatch".to_owned());
    }
    env.insert(
        "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
        PlistValue::String(target_generation.to_owned()),
    );
    let mut updated = Vec::new();
    plist
        .to_writer_xml(&mut updated)
        .map_err(|error| format!("cannot encode target split plist: {error}"))?;
    Ok(updated)
}

fn open_and_read_bounded_regular_file(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<(File, Vec<u8>), String> {
    ensure_real_regular_file(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("cannot open {label} {}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot stat {label} {}: {error}", path.display()))?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return Err(format!(
            "{label} {} exceeded size limit or is not a file",
            path.display()
        ));
    }
    let reader = file
        .try_clone()
        .map_err(|error| format!("cannot clone {label} {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    reader
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label} {}: {error}", path.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!("{label} {} exceeded size limit", path.display()));
    }
    Ok((file, bytes))
}

fn read_bounded_regular_file(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    open_and_read_bounded_regular_file(path, max_bytes, label).map(|(_, bytes)| bytes)
}

fn file_object_identity(file: &File) -> Result<FileObjectIdentity, String> {
    let m = file
        .metadata()
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    Ok(FileObjectIdentity {
        dev: m.dev(),
        ino: m.ino(),
    })
}

fn pin_local_split_state(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    decl: &DeclaredBridgeSpec,
    source_generation: &str,
    target_generation: &str,
) -> Result<PinnedLocalSplitState, String> {
    let home = crate::paths::home_dir()
        .ok_or_else(|| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_dir(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let canonical_config = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    if canonical_config != paths.config_dir {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let snap =
        service_manager::inspect_service_artifacts(&home, &paths.config_dir, &paths.instance);
    if snap.plist_error.is_some() || snap.current_target_error.is_some() {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }
    if snap.service_layout != Some(ServiceLayout::SplitCandidateV1) {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    if snap.current_generation.as_deref() != Some(source_generation)
        || snap.plist_generation.as_deref() != Some(source_generation)
    {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }
    let plist_path = launch_agents.join(format!("{}.plist", snap.label));
    let source_plist_bytes = read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist")
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let target_plist_bytes =
        build_target_split_plist(&source_plist_bytes, source_generation, target_generation)
            .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let source_plist_sha256 = sha256_bytes(&source_plist_bytes);
    let target_plist_sha256 = sha256_bytes(&target_plist_bytes);

    let store_path = paths.config_dir.join("state.db");
    let runtime_dir = paths.config_dir.join("runtime");
    let generations_dir = runtime_dir.join("generations");
    let source_gen_dir = generations_dir.join(source_generation);
    let installed_path = source_gen_dir.join("herdr-mcp");
    let update_dir = paths.config_dir.join("update");
    let jobs_dir = update_dir.join("jobs");
    let job_dir = jobs_dir.join(&job.job_id);
    let expected_staged_path = job_dir.join("herdr-mcp-candidate");
    if Path::new(&job.binary_path) != expected_staged_path {
        return Err("legacy_bridge_refused:attempt".to_owned());
    }
    for dir in [
        runtime_dir.as_path(),
        generations_dir.as_path(),
        source_gen_dir.as_path(),
        update_dir.as_path(),
        jobs_dir.as_path(),
        job_dir.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }
    ensure_real_regular_file(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_regular_file(&installed_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_regular_file(&expected_staged_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;

    let current_link = runtime_dir.join("current");
    let expected_rel_current = PathBuf::from("generations").join(source_generation);
    let actual_rel_current = fs::read_link(&current_link)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    if actual_rel_current != expected_rel_current {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let config_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let business_store_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let installed_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&installed_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let staged_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&expected_staged_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;

    verify_open_file_sha256(&installed_file, &decl.source_sha256)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
    verify_open_file_sha256(&staged_file, &decl.target_sha256)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;

    Ok(PinnedLocalSplitState {
        instance_key: paths.instance.name().unwrap_or("default").to_owned(),
        config_path: paths.config_dir.clone(),
        install_identity: file_object_identity(&config_file)?,
        store_identity: file_object_identity(&business_store_file)?,
        installed_identity: file_object_identity(&installed_file)?,
        staged_identity: file_object_identity(&staged_file)?,
        config_file,
        business_store_file,
        installed_file,
        staged_file,
        service_label: snap.label,
        plist_path,
        source_plist_bytes,
        source_plist_sha256,
        target_plist_bytes,
        target_plist_sha256,
    })
}

fn pin_local_split_state_for_resume(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    journal: &BridgeProgramTxJournal,
    superseding_j2: Option<&UpdateJobRecord>,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<PinnedLocalSplitState, String> {
    let home = crate::paths::home_dir()
        .ok_or_else(|| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_dir(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let canonical_config = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    if canonical_config != paths.config_dir {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    let snap =
        service_manager::inspect_service_artifacts(&home, &paths.config_dir, &paths.instance);
    if snap.plist_error.is_some() || snap.current_target_error.is_some() {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }
    if snap.service_layout != Some(ServiceLayout::SplitCandidateV1) {
        return Err("legacy_bridge_refused:unknown_owner".to_owned());
    }
    if snap.label != journal.service_label {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }
    let plist_path = launch_agents.join(format!("{}.plist", snap.label));

    let store_path = paths.config_dir.join("state.db");
    let runtime_dir = paths.config_dir.join("runtime");
    let generations_dir = runtime_dir.join("generations");
    let source_gen_dir = generations_dir.join(&journal.source_generation);
    let installed_path = source_gen_dir.join("herdr-mcp");
    let update_dir = paths.config_dir.join("update");
    let jobs_dir = update_dir.join("jobs");
    let job_dir = jobs_dir.join(&job.job_id);
    let expected_staged_path = job_dir.join("herdr-mcp-candidate");
    if Path::new(&job.binary_path) != expected_staged_path {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let tx_dir = update_dir.join("bridge-tx");
    let backup_plist_path = tx_dir.join(format!("source-plist-{}.bak", job.job_id));
    for dir in [
        runtime_dir.as_path(),
        generations_dir.as_path(),
        source_gen_dir.as_path(),
        update_dir.as_path(),
        tx_dir.as_path(),
    ] {
        ensure_real_dir(dir).map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    }

    let source_plist_bytes =
        read_bounded_regular_file(&backup_plist_path, PLIST_MAX_BYTES, "backup split plist")
            .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if sha256_bytes(&source_plist_bytes) != journal.source_plist_sha256 {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let target_plist_bytes = build_target_split_plist(
        &source_plist_bytes,
        &journal.source_generation,
        &journal.target_generation,
    )
    .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if sha256_bytes(&target_plist_bytes) != journal.target_plist_sha256 {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    let current_link = runtime_dir.join("current");
    let current_meta = fs::symlink_metadata(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if !current_meta.file_type().is_symlink() {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }
    let actual_rel_current = fs::read_link(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    let source_rel = PathBuf::from("generations").join(&journal.source_generation);
    let target_rel = PathBuf::from("generations").join(&journal.target_generation);
    let current_is_target = match journal.phase {
        BridgeTxPhase::Claiming => {
            if actual_rel_current != source_rel {
                return Err(
                    "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned(),
                );
            }
            false
        }
        BridgeTxPhase::Claimed => {
            if actual_rel_current == source_rel {
                false
            } else if actual_rel_current == target_rel {
                true
            } else {
                return Err(
                    "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned(),
                );
            }
        }
        BridgeTxPhase::Chosen | BridgeTxPhase::OwnerConfirmed => {
            unreachable!("chosen/owner_confirmed phase handled before resume")
        }
    };

    let observed_plist_bytes =
        read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist").map_err(|_| {
            "legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned()
        })?;
    let observed_plist_sha = sha256_bytes(&observed_plist_bytes);
    let plist_allowed = if current_is_target {
        observed_plist_sha == journal.source_plist_sha256
            || observed_plist_sha == journal.target_plist_sha256
    } else {
        observed_plist_sha == journal.source_plist_sha256
    };
    if !plist_allowed {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned());
    }

    ensure_real_regular_file(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    ensure_real_regular_file(&installed_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;

    let config_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.config_dir)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let business_store_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&store_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
    let installed_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&installed_path)
        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;

    let install_identity = file_object_identity(&config_file)?;
    let store_identity = file_object_identity(&business_store_file)?;
    if install_identity.dev != journal.install_dev
        || install_identity.ino != journal.install_ino
        || store_identity.dev != journal.store_dev
        || store_identity.ino != journal.store_ino
    {
        return Err("legacy_bridge_refused:local_identity".to_owned());
    }

    verify_open_file_sha256(&installed_file, &journal.source_sha256)
        .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;

    let target_file = if current_is_target {
        let target_bin = generations_dir
            .join(&journal.target_generation)
            .join("herdr-mcp");
        ensure_real_regular_file(&target_bin)
            .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target_bin)
            .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
        verify_open_file_sha256(&file, &journal.target_sha256)
            .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
        Some(file)
    } else {
        None
    };

    let staged_file = {
        let j1_staged = match fs::symlink_metadata(&expected_staged_path) {
            Ok(_) => {
                for dir in [jobs_dir.as_path(), job_dir.as_path()] {
                    ensure_real_dir(dir)
                        .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
                }
                ensure_real_regular_file(&expected_staged_path)
                    .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&expected_staged_path)
                    .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
                verify_open_file_sha256(&file, &journal.target_sha256)
                    .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
                Some(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err("legacy_bridge_refused:local_identity".to_owned()),
        };

        let j2_staged = if let Some(j2) = superseding_j2 {
            let j2_path = Path::new(&j2.binary_path);
            if j2.sha256 != journal.target_sha256
                || !super::binary_is_confined(paths, j2_path, &j2.job_id)
            {
                return Err("legacy_bridge_refused:image_changed".to_owned());
            }
            ensure_real_dir(&jobs_dir)
                .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
            ensure_real_dir(&jobs_dir.join(&j2.job_id))
                .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
            ensure_real_regular_file(j2_path)
                .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(j2_path)
                .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
            verify_open_file_sha256(&file, &journal.target_sha256)
                .map_err(|_| "legacy_bridge_refused:image_changed".to_owned())?;
            Some(file)
        } else {
            None
        };

        let use_test_staged_vnode = test_harness.is_some_and(|h| {
            #[cfg(test)]
            {
                h.worker_vnode_from_staged
            }
            #[cfg(not(test))]
            match *h {}
        });
        if use_test_staged_vnode {
            j2_staged
                .or(j1_staged)
                .or(target_file)
                .ok_or_else(|| "legacy_bridge_refused:local_identity".to_owned())?
        } else {
            let self_vnode = platform_observe_macos::observe_self()
                .ok()
                .map(|obs| obs.text_vnode);
            let mut candidates = Vec::new();
            if let Some(f) = j2_staged {
                candidates.push(f);
            }
            if let Some(f) = j1_staged {
                candidates.push(f);
            }
            if let Some(f) = target_file {
                candidates.push(f);
            }
            if candidates.is_empty() {
                return Err("legacy_bridge_refused:local_identity".to_owned());
            }
            if let Some(expected_vnode) = self_vnode
                && let Some(idx) = candidates.iter().position(|f| {
                    platform_observe_macos::vnode_id_of_open_file(f)
                        .is_ok_and(|id| id.is_same_object(expected_vnode))
                })
            {
                candidates.swap_remove(idx)
            } else {
                candidates.into_iter().next().unwrap()
            }
        }
    };

    Ok(PinnedLocalSplitState {
        instance_key: paths.instance.name().unwrap_or("default").to_owned(),
        config_path: paths.config_dir.clone(),
        install_identity,
        store_identity,
        installed_identity: file_object_identity(&installed_file)?,
        staged_identity: file_object_identity(&staged_file)?,
        config_file,
        business_store_file,
        installed_file,
        staged_file,
        service_label: snap.label,
        plist_path,
        source_plist_bytes,
        source_plist_sha256: journal.source_plist_sha256.clone(),
        target_plist_bytes,
        target_plist_sha256: journal.target_plist_sha256.clone(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BridgeLaunchdJobState {
    pub(super) loaded: bool,
    pub(super) running: bool,
    pub(super) pid: Option<libc::pid_t>,
    pub(super) loaded_generation: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnerLiveness {
    Live,
    NotLive,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WaitOwnerLiveError {
    NotLive(String),
    Unknown(String),
}

impl WaitOwnerLiveError {
    pub(super) fn detail(&self) -> &str {
        match self {
            Self::NotLive(detail) | Self::Unknown(detail) => detail,
        }
    }
}

impl std::fmt::Display for WaitOwnerLiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LaunchdOpError {
    Failed(String),
    Unknown(String),
}

impl LaunchdOpError {
    pub(super) fn detail(&self) -> &str {
        match self {
            Self::Failed(detail) | Self::Unknown(detail) => detail,
        }
    }
}

impl std::fmt::Display for LaunchdOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetHandoffObservation {
    TargetLive,
    TargetNotLive,
    Unknown(String),
}

pub(super) trait BridgeLaunchdOps: Send + Sync {
    fn inspect_job(&self, label: &str) -> Result<BridgeLaunchdJobState, String>;
    fn bootout(
        &self,
        label: &str,
        on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
    ) -> Result<(), LaunchdOpError>;
    fn classify_owner_liveness(&self, state: &BridgeLaunchdJobState) -> OwnerLiveness {
        if state.loaded && state.running && state.pid.is_some_and(|pid| pid > 0) {
            OwnerLiveness::Live
        } else {
            OwnerLiveness::NotLive
        }
    }
    fn wait_owner_live(
        &self,
        label: &str,
        expected_generation: &str,
    ) -> Result<BridgeLaunchdJobState, WaitOwnerLiveError> {
        wait_owner_live_with_budget(
            self,
            label,
            expected_generation,
            Duration::ZERO,
            Duration::from_millis(1),
        )
    }
    fn wait_owner_exited(
        &self,
        pid: u32,
        start_sec: Option<u64>,
        start_usec: Option<u64>,
    ) -> Result<(), String>;
    fn bootstrap(&self, plist: &Path, label: &str) -> Result<(), LaunchdOpError>;
    fn schedule_recovery_worker(&self, _label: &str, _plist_path: &Path) -> Result<(), String> {
        Ok(())
    }
    fn is_recovery_worker_loaded(&self, _label: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn cancel_recovery_worker(&self, _label: &str) -> Result<(), String> {
        Ok(())
    }
}

pub(super) fn wait_owner_live_with_budget<T: BridgeLaunchdOps + ?Sized>(
    ops: &T,
    label: &str,
    expected_generation: &str,
    budget: Duration,
    poll_interval: Duration,
) -> Result<BridgeLaunchdJobState, WaitOwnerLiveError> {
    let deadline = Instant::now() + budget;
    loop {
        let outcome = match ops.inspect_job(label) {
            Ok(state) => {
                let liveness = ops.classify_owner_liveness(&state);
                if state.loaded
                    && state.loaded_generation.as_deref() == Some(expected_generation)
                    && liveness == OwnerLiveness::Live
                {
                    return Ok(state);
                }
                if liveness == OwnerLiveness::Unknown {
                    Err(WaitOwnerLiveError::Unknown(format!(
                        "cannot verify live owner process for {label} ({expected_generation}) pid={:?}",
                        state.pid
                    )))
                } else {
                    Err(WaitOwnerLiveError::NotLive(format!(
                        "launchd owner for {label} ({expected_generation}) did not become live (loaded={}, running={}, pid={:?}, gen={:?})",
                        state.loaded, state.running, state.pid, state.loaded_generation
                    )))
                }
            }
            Err(err) => Err(WaitOwnerLiveError::Unknown(err)),
        };
        if Instant::now() >= deadline {
            return outcome;
        }
        std::thread::sleep(poll_interval);
    }
}

pub(super) fn wait_job_unloaded_with_budget<T: BridgeLaunchdOps + ?Sized>(
    ops: &T,
    label: &str,
    budget: Duration,
    poll_interval: Duration,
    on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
) -> Result<(), LaunchdOpError> {
    let deadline = Instant::now() + budget;
    loop {
        let outcome = match ops.inspect_job(label) {
            Ok(state) => {
                if let Some(pid) = state.pid {
                    on_observed_pid(pid).map_err(LaunchdOpError::Unknown)?;
                }
                if !state.loaded {
                    return Ok(());
                }
                Err(LaunchdOpError::Failed(format!(
                    "launchd service {label} remained loaded"
                )))
            }
            Err(err) => Err(LaunchdOpError::Unknown(err)),
        };
        if Instant::now() >= deadline {
            return outcome;
        }
        std::thread::sleep(poll_interval);
    }
}

pub(super) fn parse_launchd_print_job_state(stdout: &str) -> BridgeLaunchdJobState {
    let running = stdout.lines().any(|line| line.trim() == "state = running");
    let pid = stdout.lines().find_map(|line| {
        let value = line.trim().strip_prefix("pid = ")?;
        value.parse::<libc::pid_t>().ok().filter(|pid| *pid > 0)
    });
    let loaded_generation = crate::link::ownership::parse_launchd_environment_value(
        stdout,
        "HERDR_MCP_RUNTIME_GENERATION",
    );
    BridgeLaunchdJobState {
        loaded: true,
        running,
        pid,
        loaded_generation,
    }
}

#[cfg(test)]
pub(super) use crate::service_lifecycle::{
    is_launchd_bootout_not_found_detail, is_launchd_print_not_found_detail,
};

#[cfg(not(test))]
const LAUNCHD_HANDOFF_BOOTOUT_BUDGET: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const LAUNCHD_HANDOFF_ABSENT_BUDGET: Duration = Duration::from_secs(2);
const LAUNCHD_HANDOFF_THROTTLE_SECONDS: u64 = 10;
// Match `service_manager/macos.rs::LAUNCHD_START_BUDGET` (`ThrottleInterval=10` + 2s slack)
// so a healthy target throttled by launchd is not prematurely treated as dead and restored.
pub(super) const LAUNCHD_HANDOFF_LIVE_BUDGET: Duration =
    Duration::from_secs(LAUNCHD_HANDOFF_THROTTLE_SECONDS + 2);
#[cfg(not(test))]
const LAUNCHD_HANDOFF_BOOTSTRAP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];

#[cfg(not(test))]
struct RealBridgeLaunchd;

#[cfg(not(test))]
impl BridgeLaunchdOps for RealBridgeLaunchd {
    fn inspect_job(&self, label: &str) -> Result<BridgeLaunchdJobState, String> {
        let uid = unsafe { libc::getuid() };
        let target = format!("gui/{uid}/{label}");
        let mut command = std::process::Command::new("/bin/launchctl");
        command.args(["print", &target]).env("LC_ALL", "C");
        let output = crate::child_process::run_bounded_output(
            &mut command,
            LAUNCHCTL_TIMEOUT,
            LAUNCHCTL_MAX_BYTES,
        )
        .map_err(|error| format!("cannot execute launchctl print {target}: {error}"))?
        .ok_or_else(|| format!("launchctl print {target} timed out"))?;
        if output.status.success() {
            return Ok(parse_launchd_print_job_state(&String::from_utf8_lossy(
                &output.stdout,
            )));
        }
        let detail = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim()
        );
        if crate::service_lifecycle::is_launchd_print_not_found_detail(&detail, label, uid) {
            return Ok(BridgeLaunchdJobState {
                loaded: false,
                running: false,
                pid: None,
                loaded_generation: None,
            });
        }
        Err(format!(
            "launchctl print {target} failed: {}",
            detail.trim()
        ))
    }

    fn classify_owner_liveness(&self, state: &BridgeLaunchdJobState) -> OwnerLiveness {
        if !state.loaded || !state.running {
            return OwnerLiveness::NotLive;
        }
        let Some(pid) = state.pid.filter(|pid| *pid > 0) else {
            return OwnerLiveness::NotLive;
        };
        match platform_observe_macos::observe_pid(pid) {
            Ok(_) => OwnerLiveness::Live,
            Err(ObserveError::ProcessGone) => OwnerLiveness::NotLive,
            Err(_) => OwnerLiveness::Unknown,
        }
    }

    fn wait_owner_live(
        &self,
        label: &str,
        expected_generation: &str,
    ) -> Result<BridgeLaunchdJobState, WaitOwnerLiveError> {
        wait_owner_live_with_budget(
            self,
            label,
            expected_generation,
            LAUNCHD_HANDOFF_LIVE_BUDGET,
            Duration::from_millis(50),
        )
    }

    fn bootout(
        &self,
        label: &str,
        on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
    ) -> Result<(), LaunchdOpError> {
        let initial = self.inspect_job(label).map_err(LaunchdOpError::Unknown)?;
        if let Some(pid) = initial.pid {
            on_observed_pid(pid).map_err(LaunchdOpError::Unknown)?;
        }
        if !initial.loaded {
            return Ok(());
        }
        let uid = unsafe { libc::getuid() };
        let target = format!("gui/{uid}/{label}");
        let mut command = std::process::Command::new("/bin/launchctl");
        command.args(["bootout", &target]).env("LC_ALL", "C");
        match crate::child_process::run_bounded_output(
            &mut command,
            LAUNCHCTL_TIMEOUT,
            LAUNCHCTL_MAX_BYTES,
        ) {
            Ok(Some(output)) if output.status.success() => {}
            Ok(Some(output)) => {
                let detail = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stderr).trim(),
                    String::from_utf8_lossy(&output.stdout).trim()
                );
                if !crate::service_lifecycle::is_launchd_bootout_not_found_detail(
                    &detail, label, uid,
                ) {
                    return Err(LaunchdOpError::Failed(format!(
                        "launchctl bootout failed for {label}: {}",
                        detail.trim()
                    )));
                }
            }
            Ok(None) => {
                return Err(LaunchdOpError::Unknown(format!(
                    "launchctl bootout timed out for {label}"
                )));
            }
            Err(error) => {
                return Err(LaunchdOpError::Unknown(format!(
                    "cannot execute launchctl bootout for {label}: {error}"
                )));
            }
        }
        wait_job_unloaded_with_budget(
            self,
            label,
            LAUNCHD_HANDOFF_BOOTOUT_BUDGET,
            Duration::from_millis(50),
            on_observed_pid,
        )
    }

    fn wait_owner_exited(
        &self,
        pid: u32,
        start_sec: Option<u64>,
        start_usec: Option<u64>,
    ) -> Result<(), String> {
        let pid_i32 =
            libc::pid_t::try_from(pid).map_err(|_| format!("invalid source owner pid {pid}"))?;
        let deadline = Instant::now() + LAUNCHD_HANDOFF_BOOTOUT_BUDGET;
        loop {
            match platform_observe_macos::observe_pid(pid_i32) {
                Err(ObserveError::ProcessGone) => return Ok(()),
                Ok(obs)
                    if start_sec.is_some_and(|s| obs.lifetime.started.seconds != s)
                        || start_usec.is_some_and(|u| obs.lifetime.started.micros != u) =>
                {
                    return Ok(());
                }
                Ok(_) | Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(_) => {
                    return Err(format!(
                        "previous managed owner pid {pid} still alive after bootout"
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "cannot confirm previous managed owner pid {pid} exited: {error}"
                    ));
                }
            }
        }
    }

    fn bootstrap(&self, plist: &Path, label: &str) -> Result<(), LaunchdOpError> {
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let mut last_error = "launchctl bootstrap did not run".to_owned();
        let mut last_was_unknown = false;
        for attempt in 0..=LAUNCHD_HANDOFF_BOOTSTRAP_RETRY_DELAYS.len() {
            wait_job_unloaded_with_budget(
                self,
                label,
                LAUNCHD_HANDOFF_ABSENT_BUDGET,
                Duration::from_millis(50),
                &mut |_| Ok(()),
            )?;
            let mut command = std::process::Command::new("/bin/launchctl");
            command.args([
                std::ffi::OsStr::new("bootstrap"),
                std::ffi::OsStr::new(&domain),
                plist.as_os_str(),
            ]);
            match crate::child_process::run_bounded_output(
                &mut command,
                LAUNCHCTL_TIMEOUT,
                LAUNCHCTL_MAX_BYTES,
            ) {
                Ok(Some(output)) if output.status.success() => return Ok(()),
                Ok(Some(output)) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    last_error = format!("{} {}", stderr.trim(), stdout.trim())
                        .trim()
                        .to_owned();
                    if last_error.is_empty() {
                        last_error = format!("launchctl bootstrap exited with {}", output.status);
                    }
                    last_was_unknown = false;
                }
                Ok(None) => {
                    last_error = "launchctl bootstrap timed out".to_owned();
                    last_was_unknown = true;
                }
                Err(error) => {
                    last_error = format!("cannot execute launchctl bootstrap: {error}");
                    last_was_unknown = true;
                }
            }
            if let Some(delay) = LAUNCHD_HANDOFF_BOOTSTRAP_RETRY_DELAYS.get(attempt).copied() {
                std::thread::sleep(delay);
            }
        }
        let message = format!(
            "launchctl bootstrap failed for {label} after {} attempts: {last_error}",
            LAUNCHD_HANDOFF_BOOTSTRAP_RETRY_DELAYS.len() + 1
        );
        if last_was_unknown {
            Err(LaunchdOpError::Unknown(message))
        } else {
            Err(LaunchdOpError::Failed(message))
        }
    }

    fn schedule_recovery_worker(&self, label: &str, plist_path: &Path) -> Result<(), String> {
        crate::service_lifecycle::bootstrap_gui_worker_plist(plist_path, label).map(|_| ())
    }

    fn is_recovery_worker_loaded(&self, label: &str) -> Result<bool, String> {
        self.inspect_job(label).map(|state| state.loaded)
    }

    fn cancel_recovery_worker(&self, label: &str) -> Result<(), String> {
        let uid = unsafe { libc::getuid() };
        match crate::service_lifecycle::bootout_gui_worker_label(label) {
            Ok(()) => Ok(()),
            Err(detail)
                if crate::service_lifecycle::is_launchd_bootout_not_found_detail(
                    &detail, label, uid,
                ) =>
            {
                Ok(())
            }
            Err(detail) => Err(detail),
        }
    }
}

fn resolve_bridge_launchd_ops(
    config_dir: &Path,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<Arc<dyn BridgeLaunchdOps>, String> {
    #[cfg(test)]
    {
        if let Some(harness) = test_harness
            && let Some(override_ops) = &harness.launchd_override
        {
            return Ok(Arc::clone(override_ops));
        }
        if let Some(hook) = active_bridge_launchd_test_hook(config_dir) {
            return Ok(hook);
        }
        Err("legacy_bridge_refused:test_launchd_hook_missing".to_owned())
    }
    #[cfg(not(test))]
    {
        let _ = (config_dir, test_harness);
        Ok(Arc::new(RealBridgeLaunchd))
    }
}

fn pid_matches_owner_identity(
    state_pid: Option<libc::pid_t>,
    expected_pid: Option<u32>,
    expected_start_sec: Option<u64>,
    expected_start_usec: Option<u64>,
) -> bool {
    let Some(old_pid) = expected_pid else {
        return false;
    };
    if state_pid != libc::pid_t::try_from(old_pid).ok() {
        return false;
    }
    let Ok(pid) = libc::pid_t::try_from(old_pid) else {
        return false;
    };
    match platform_observe_macos::observe_pid(pid) {
        Ok(obs) => {
            expected_start_sec.is_none_or(|s| obs.lifetime.started.seconds == s)
                && expected_start_usec.is_none_or(|u| obs.lifetime.started.micros == u)
        }
        Err(ObserveError::ProcessGone) => false,
        Err(_) => true,
    }
}

fn owner_identity_matches_state(
    state_pid: Option<libc::pid_t>,
    ident: &ObservedOwnerIdentity,
) -> bool {
    pid_matches_owner_identity(
        state_pid,
        Some(ident.pid),
        ident.start_sec,
        ident.start_usec,
    )
}

fn source_owner_still_holds_job(
    journal: &BridgeProgramTxJournal,
    state: &BridgeLaunchdJobState,
) -> bool {
    if !state.loaded {
        return false;
    }
    pid_matches_owner_identity(
        state.pid,
        journal.source_owner_pid,
        journal.source_owner_start_sec,
        journal.source_owner_start_usec,
    ) || pid_matches_owner_identity(
        state.pid,
        journal.handoff_observed_owner_pid,
        journal.handoff_observed_owner_start_sec,
        journal.handoff_observed_owner_start_usec,
    ) || journal
        .handoff_observed_owner_pids
        .iter()
        .any(|ident| owner_identity_matches_state(state.pid, ident))
}

fn inspect_target_handoff_state(
    launchd: &dyn BridgeLaunchdOps,
    journal: &BridgeProgramTxJournal,
) -> TargetHandoffObservation {
    let state = match launchd.inspect_job(&journal.service_label) {
        Ok(state) => state,
        Err(err) => return TargetHandoffObservation::Unknown(err),
    };
    if state.loaded
        && state.loaded_generation.as_deref() == Some(journal.target_generation.as_str())
        && !source_owner_still_holds_job(journal, &state)
    {
        match launchd.classify_owner_liveness(&state) {
            OwnerLiveness::Live => TargetHandoffObservation::TargetLive,
            OwnerLiveness::NotLive => TargetHandoffObservation::TargetNotLive,
            OwnerLiveness::Unknown => TargetHandoffObservation::Unknown(format!(
                "cannot verify live target process for {} ({}) pid={:?}",
                journal.service_label, journal.target_generation, state.pid
            )),
        }
    } else {
        TargetHandoffObservation::TargetNotLive
    }
}

fn resolve_split_plist_path(journal: &BridgeProgramTxJournal) -> Result<PathBuf, String> {
    let home = crate::paths::home_dir()
        .ok_or_else(|| "cannot resolve HOME for split LaunchAgent plist".to_owned())?;
    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir)?;
    }
    Ok(launch_agents.join(format!("{}.plist", journal.service_label)))
}

fn observe_pid_start_time_for_journal(
    pid: u32,
    journal: &BridgeProgramTxJournal,
) -> (Option<u64>, Option<u64>) {
    if let Ok(pid_i32) = libc::pid_t::try_from(pid)
        && let Ok(obs) = platform_observe_macos::observe_pid(pid_i32)
    {
        return (
            Some(obs.lifetime.started.seconds),
            Some(obs.lifetime.started.micros),
        );
    }
    if journal.source_owner_pid == Some(pid) {
        return (
            journal.source_owner_start_sec,
            journal.source_owner_start_usec,
        );
    }
    if journal.handoff_observed_owner_pid == Some(pid) {
        return (
            journal.handoff_observed_owner_start_sec,
            journal.handoff_observed_owner_start_usec,
        );
    }
    if let Some(found) = journal
        .handoff_observed_owner_pids
        .iter()
        .find(|ident| ident.pid == pid && ident.start_sec.is_some() && ident.start_usec.is_some())
    {
        return (found.start_sec, found.start_usec);
    }
    (None, None)
}

fn sync_legacy_observed_owner_slot(working_journal: &mut BridgeProgramTxJournal) {
    if let Some(first) = working_journal.handoff_observed_owner_pids.first() {
        working_journal.handoff_observed_owner_pid = Some(first.pid);
        working_journal.handoff_observed_owner_start_sec = first.start_sec;
        working_journal.handoff_observed_owner_start_usec = first.start_usec;
    } else {
        working_journal.handoff_observed_owner_pid = None;
        working_journal.handoff_observed_owner_start_sec = None;
        working_journal.handoff_observed_owner_start_usec = None;
    }
}

fn same_owner_identity(a: &ObservedOwnerIdentity, b: &ObservedOwnerIdentity) -> bool {
    if a.pid != b.pid {
        return false;
    }
    match (a.start_sec, a.start_usec, b.start_sec, b.start_usec) {
        (Some(sa), Some(ua), Some(sb), Some(ub)) => sa == sb && ua == ub,
        _ => true,
    }
}

fn record_observed_owner_pid(
    journal_path: &Path,
    working_journal: &mut BridgeProgramTxJournal,
    pid: u32,
) -> Result<(), String> {
    if pid == 0 {
        return Ok(());
    }
    let (sec, usec) = observe_pid_start_time_for_journal(pid, working_journal);
    let candidate = ObservedOwnerIdentity {
        pid,
        start_sec: sec,
        start_usec: usec,
    };
    let mut changed = false;
    if let Some(existing) = working_journal
        .handoff_observed_owner_pids
        .iter_mut()
        .find(|existing| same_owner_identity(existing, &candidate))
    {
        if existing.start_sec.is_none() && sec.is_some() && usec.is_some() {
            existing.start_sec = sec;
            existing.start_usec = usec;
            changed = true;
        }
    } else {
        working_journal.handoff_observed_owner_pids.push(candidate);
        changed = true;
    }
    if working_journal.handoff_observed_owner_pid != Some(pid)
        || (working_journal.handoff_observed_owner_start_sec.is_none()
            && sec.is_some()
            && usec.is_some())
    {
        working_journal.handoff_observed_owner_pid = Some(pid);
        working_journal.handoff_observed_owner_start_sec = sec;
        working_journal.handoff_observed_owner_start_usec = usec;
        changed = true;
    }
    if changed {
        write_bridge_journal(journal_path, working_journal)?;
    }
    Ok(())
}

fn pending_old_owner_identities(journal: &BridgeProgramTxJournal) -> Vec<ObservedOwnerIdentity> {
    let mut targets: Vec<ObservedOwnerIdentity> = Vec::new();
    let mut push_identity = |candidate: ObservedOwnerIdentity| {
        if candidate.pid == 0 {
            return;
        }
        if let Some(existing) = targets
            .iter_mut()
            .find(|existing| same_owner_identity(existing, &candidate))
        {
            if existing.start_sec.is_none()
                && candidate.start_sec.is_some()
                && candidate.start_usec.is_some()
            {
                existing.start_sec = candidate.start_sec;
                existing.start_usec = candidate.start_usec;
            }
            return;
        }
        targets.push(candidate);
    };

    if !journal.handoff_source_owner_exit_proven
        && let Some(pid) = journal.source_owner_pid
    {
        push_identity(ObservedOwnerIdentity {
            pid,
            start_sec: journal.source_owner_start_sec,
            start_usec: journal.source_owner_start_usec,
        });
    }
    for ident in &journal.handoff_observed_owner_pids {
        push_identity(ident.clone());
    }
    if let Some(pid) = journal.handoff_observed_owner_pid {
        push_identity(ObservedOwnerIdentity {
            pid,
            start_sec: journal.handoff_observed_owner_start_sec,
            start_usec: journal.handoff_observed_owner_start_usec,
        });
    }
    targets
}

fn remove_proven_owner_identity(
    working_journal: &mut BridgeProgramTxJournal,
    proven: &ObservedOwnerIdentity,
) {
    working_journal
        .handoff_observed_owner_pids
        .retain(|existing| !same_owner_identity(existing, proven));
    if let Some(source_pid) = working_journal.source_owner_pid {
        let source_ident = ObservedOwnerIdentity {
            pid: source_pid,
            start_sec: working_journal.source_owner_start_sec,
            start_usec: working_journal.source_owner_start_usec,
        };
        if same_owner_identity(&source_ident, proven) {
            working_journal.handoff_source_owner_exit_proven = true;
        }
    }
    sync_legacy_observed_owner_slot(working_journal);
}

fn wait_and_prune_observed_owners_inner(
    journal_path: &Path,
    working_journal: &mut BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
) -> Result<(), String> {
    let targets = pending_old_owner_identities(working_journal);
    for ident in targets {
        launchd.wait_owner_exited(ident.pid, ident.start_sec, ident.start_usec)?;
        remove_proven_owner_identity(working_journal, &ident);
        write_bridge_journal(journal_path, working_journal)
            .map_err(|error| format!("cannot persist pruned observed owner pid: {error}"))?;
    }
    if !pending_old_owner_identities(working_journal).is_empty() {
        return Err("unproven old owner pids remain after wait".to_owned());
    }
    Ok(())
}

fn verify_target_program_on_disk(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    plist_path: &Path,
) -> Result<(), String> {
    let runtime_dir = paths.config_dir.join("runtime");
    let current_link = runtime_dir.join("current");
    let actual_rel = fs::read_link(&current_link)
        .map_err(|error| format!("cannot verify runtime/current before bootstrap: {error}"))?;
    if actual_rel != PathBuf::from("generations").join(&journal.target_generation) {
        return Err("runtime/current drifted before launchd bootstrap".to_owned());
    }
    let target_bin = runtime_dir
        .join("generations")
        .join(&journal.target_generation)
        .join("herdr-mcp");
    ensure_executable_regular_file(&target_bin)
        .map_err(|error| format!("target binary invalid before launchd bootstrap: {error}"))?;
    let target_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target_bin)
        .map_err(|error| format!("cannot open target binary before bootstrap: {error}"))?;
    verify_open_file_sha256(&target_file, &journal.target_sha256)
        .map_err(|error| format!("target binary digest mismatch before bootstrap: {error}"))?;
    let plist_bytes =
        read_bounded_regular_file(plist_path, PLIST_MAX_BYTES, "split plist before bootstrap")?;
    if sha256_bytes(&plist_bytes) != journal.target_plist_sha256 {
        return Err("split plist digest drifted before launchd bootstrap".to_owned());
    }
    Ok(())
}

fn record_handoff_wait_retry_state(
    paths: &RuntimePaths,
    journal_path: &Path,
    working_journal: &mut BridgeProgramTxJournal,
    grant_completion: &str,
    reason: String,
) -> String {
    working_journal.handoff_retry_reason = Some(format!("wait_owner_exited_unproven:{reason}"));
    if let Err(write_err) = write_bridge_journal(journal_path, working_journal) {
        return format!(
            "legacy_bridge_refused:handoff_wait_owner_exited_retryable:{reason}; journal_write_failed={write_err}"
        );
    }
    let retry_detail = bridge_chosen_wait_retry_detail_marker(working_journal, grant_completion);
    if let Ok(store) = UpdateStore::open(paths)
        && !store
            .active_update_job()
            .ok()
            .flatten()
            .is_some_and(|active| active.job_id != working_journal.job_id)
    {
        let _ = store.update_update_job(
            &working_journal.job_id,
            "installing",
            Some(&retry_detail),
            None,
            super::now_ms_i64(),
        );
    }
    format!("legacy_bridge_refused:handoff_wait_owner_exited_retryable:{reason}")
}

fn handoff_recovery_label(job_id: &str) -> String {
    format!("dev.herdr-mcp.update-worker.bridge-recovery.{job_id}")
}

thread_local! {
    static ACTIVE_RECOVERY_SELF_JOB_ID: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

struct ActiveRecoverySelfGuard {
    previous: Option<String>,
}

impl ActiveRecoverySelfGuard {
    fn enter(job_id: &str) -> Self {
        let previous =
            ACTIVE_RECOVERY_SELF_JOB_ID.with(|slot| slot.borrow_mut().replace(job_id.to_owned()));
        Self { previous }
    }
}

impl Drop for ActiveRecoverySelfGuard {
    fn drop(&mut self) {
        ACTIVE_RECOVERY_SELF_JOB_ID.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

fn is_current_recovery_self_for_job(job_id: &str) -> bool {
    ACTIVE_RECOVERY_SELF_JOB_ID.with(|slot| slot.borrow().as_deref() == Some(job_id))
}

#[cfg(test)]
pub(super) fn is_current_recovery_self_label(label: &str) -> bool {
    ACTIVE_RECOVERY_SELF_JOB_ID.with(|slot| {
        slot.borrow()
            .as_deref()
            .is_some_and(|job_id| handoff_recovery_label(job_id) == label)
    })
}

fn handoff_recovery_paths(config_dir: &Path, job_id: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let tx_dir = config_dir.join("update/bridge-tx");
    (
        tx_dir.join(format!("handoff-recovery-{job_id}.json")),
        tx_dir.join(format!("handoff-recovery-{job_id}.plist")),
        tx_dir.join(format!("handoff-recovery-{job_id}.out.log")),
        tx_dir.join(format!("handoff-recovery-{job_id}.err.log")),
    )
}

fn read_handoff_recovery_state(path: &Path) -> Result<Option<BridgeHandoffRecoveryState>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!("{} is not a regular file", path.display()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", path.display()));
        }
    }
    let bytes = read_bounded_regular_file(path, JOURNAL_MAX_BYTES, "handoff recovery state")?;
    let state = serde_json::from_slice::<BridgeHandoffRecoveryState>(&bytes)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    Ok(Some(state))
}

fn write_handoff_recovery_state(
    path: &Path,
    state: &BridgeHandoffRecoveryState,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| format!("cannot encode handoff recovery state: {error}"))?;
    crate::service_lifecycle::write_private_file(path, &bytes, 0o600)
}

fn ensure_handoff_recovery_scheduled(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
) -> Result<(), String> {
    let tx_dir = paths.config_dir.join("update/bridge-tx");
    service_manager::ensure_secure_dir(&tx_dir)?;
    let (state_path, plist_path, stdout_path, stderr_path) =
        handoff_recovery_paths(&paths.config_dir, &journal.job_id);
    let label = handoff_recovery_label(&journal.job_id);

    let worker_bin = paths
        .config_dir
        .join("runtime/generations")
        .join(&journal.target_generation)
        .join("herdr-mcp");
    ensure_executable_regular_file(&worker_bin)
        .map_err(|error| format!("recovery worker binary invalid: {error}"))?;
    let worker_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&worker_bin)
        .map_err(|error| format!("cannot open recovery worker binary: {error}"))?;
    verify_open_file_sha256(&worker_file, &journal.target_sha256)
        .map_err(|error| format!("recovery worker binary digest mismatch: {error}"))?;

    let args = vec![
        worker_bin.to_string_lossy().into_owned(),
        "update".to_owned(),
        "worker".to_owned(),
        "--job".to_owned(),
        journal.job_id.clone(),
        "--bridge-handoff-recovery".to_owned(),
    ];
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "HERDR_MCP_CONFIG_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    if let Some(name) = paths.instance.name() {
        env.insert("HERDR_MCP_INSTANCE".to_owned(), name.to_owned());
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        env.insert("HOME".to_owned(), home);
    }
    let plist_bytes = crate::service_lifecycle::encode_bounded_recovery_gui_worker_plist(
        &label,
        &args,
        &env,
        &stdout_path,
        &stderr_path,
        HANDOFF_RECOVERY_START_INTERVAL_SECS,
    )?;
    crate::service_lifecycle::write_private_file(&plist_path, &plist_bytes, 0o600)?;

    let existing_state = read_handoff_recovery_state(&state_path).ok().flatten();
    let recovery_state = BridgeHandoffRecoveryState {
        schema_version: HANDOFF_RECOVERY_STATE_SCHEMA_VERSION,
        job_id: journal.job_id.clone(),
        label: label.clone(),
        plist_path: plist_path.to_string_lossy().into_owned(),
        worker_binary: worker_bin.to_string_lossy().into_owned(),
        target_sha256: journal.target_sha256.clone(),
        max_attempts: HANDOFF_RECOVERY_MAX_ATTEMPTS,
        attempts: existing_state.as_ref().map_or(0, |s| s.attempts),
        created_at_ms: existing_state
            .as_ref()
            .map_or_else(super::now_ms_i64, |s| s.created_at_ms),
        last_attempt_at_ms: existing_state.as_ref().and_then(|s| s.last_attempt_at_ms),
        last_target_owner_pid: existing_state
            .as_ref()
            .and_then(|s| s.last_target_owner_pid),
        last_target_owner_start_sec: existing_state
            .as_ref()
            .and_then(|s| s.last_target_owner_start_sec),
        last_target_owner_start_usec: existing_state
            .as_ref()
            .and_then(|s| s.last_target_owner_start_usec),
        target_pid_changes: existing_state.as_ref().map_or(0, |s| s.target_pid_changes),
    };
    write_handoff_recovery_state(&state_path, &recovery_state)?;
    launchd.schedule_recovery_worker(&label, &plist_path)?;
    Ok(())
}

fn schedule_bridge_recovery_before_switch(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
) -> Result<(), String> {
    if is_current_recovery_self_for_job(&journal.job_id) {
        ensure_handoff_recovery_scheduled_if_missing(paths, journal, launchd)
    } else {
        ensure_handoff_recovery_scheduled(paths, journal, launchd)
    }
    .map_err(|err| format!("legacy_bridge_refused:handoff_launchd_state_unknown:{err}"))
}

fn cleanup_pre_switch_recovery_on_choice_abort(
    config_dir: &Path,
    journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
) {
    if !current_points_to_target_in(config_dir, journal)
        && let Err(cancel_err) =
            cancel_and_cleanup_handoff_recovery(config_dir, &journal.job_id, Some(launchd), false)
    {
        eprintln!(
            "[herdr-mcp update] pre-switch recovery cleanup deferred after cancel error for {}: {cancel_err}",
            journal.job_id
        );
    }
}

fn verify_pre_switch_source_on_disk(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
) -> Result<(), String> {
    let current_link = paths.config_dir.join("runtime/current");
    let current_meta = fs::symlink_metadata(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if !current_meta.file_type().is_symlink() {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }
    let actual_rel_current = fs::read_link(&current_link).map_err(|_| {
        "legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned()
    })?;
    if actual_rel_current != PathBuf::from("generations").join(&journal.source_generation) {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_current_target".to_owned());
    }
    let plist_path = resolve_split_plist_path(journal)
        .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
    let observed_plist_bytes =
        read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist").map_err(|_| {
            "legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned()
        })?;
    if sha256_bytes(&observed_plist_bytes) != journal.source_plist_sha256 {
        return Err("legacy_bridge_refused:uncertain_commit:unexpected_plist_digest".to_owned());
    }
    Ok(())
}

fn ensure_handoff_recovery_scheduled_if_missing(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
) -> Result<(), String> {
    let (state_path, plist_path, _, _) = handoff_recovery_paths(&paths.config_dir, &journal.job_id);
    let label = handoff_recovery_label(&journal.job_id);
    if is_current_recovery_self_for_job(&journal.job_id) {
        if launchd.is_recovery_worker_loaded(&label)? {
            return Ok(());
        }
        return ensure_handoff_recovery_scheduled(paths, journal, launchd);
    }
    if state_path.exists() && plist_path.exists() && launchd.is_recovery_worker_loaded(&label)? {
        return Ok(());
    }
    ensure_handoff_recovery_scheduled(paths, journal, launchd)
}

fn remove_handoff_recovery_files(paths: &[&Path]) -> Result<(), String> {
    for path in paths {
        if let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("cannot remove {}: {error}", path.display()));
        }
    }
    Ok(())
}

fn read_optional_regular_bytes(path: &Path, max_bytes: usize, label: &str) -> Option<Vec<u8>> {
    read_bounded_regular_file(path, max_bytes, label).ok()
}

fn cancel_and_cleanup_handoff_recovery(
    config_dir: &Path,
    job_id: &str,
    launchd_opt: Option<&dyn BridgeLaunchdOps>,
    cancel_even_if_files_missing: bool,
) -> Result<(), String> {
    let (state_path, plist_path, stdout_path, stderr_path) =
        handoff_recovery_paths(config_dir, job_id);
    let label = read_handoff_recovery_state(&state_path)
        .ok()
        .flatten()
        .map(|s| s.label)
        .unwrap_or_else(|| handoff_recovery_label(job_id));
    let self_recovery = is_current_recovery_self_for_job(job_id);
    let any_file_exists =
        state_path.exists() || plist_path.exists() || stdout_path.exists() || stderr_path.exists();

    let owned_launchd;
    let launchd: &dyn BridgeLaunchdOps = match launchd_opt {
        Some(launchd) => launchd,
        None => match resolve_bridge_launchd_ops(config_dir, None) {
            Ok(resolved) => {
                owned_launchd = resolved;
                owned_launchd.as_ref()
            }
            Err(err) => {
                #[cfg(test)]
                if !self_recovery
                    && !cancel_even_if_files_missing
                    && !any_file_exists
                    && err == "legacy_bridge_refused:test_launchd_hook_missing"
                {
                    return Ok(());
                }
                return Err(err);
            }
        },
    };

    if !self_recovery
        && !cancel_even_if_files_missing
        && !any_file_exists
        && !launchd.is_recovery_worker_loaded(&label)?
    {
        return Ok(());
    }

    if self_recovery {
        let saved_plist =
            read_optional_regular_bytes(&plist_path, PLIST_MAX_BYTES, "handoff recovery plist");
        let saved_state =
            read_optional_regular_bytes(&state_path, JOURNAL_MAX_BYTES, "handoff recovery state");
        if let Err(err) =
            remove_handoff_recovery_files(&[&plist_path, &state_path, &stdout_path, &stderr_path])
        {
            if let Some(bytes) = saved_plist.as_deref() {
                let _ = crate::service_lifecycle::write_private_file(&plist_path, bytes, 0o600);
            }
            if let Some(bytes) = saved_state.as_deref() {
                let _ = crate::service_lifecycle::write_private_file(&state_path, bytes, 0o600);
            }
            return Err(err);
        }
        if let Err(cancel_err) = launchd.cancel_recovery_worker(&label) {
            if let Some(bytes) = saved_plist.as_deref() {
                let _ = crate::service_lifecycle::write_private_file(&plist_path, bytes, 0o600);
            }
            if let Some(bytes) = saved_state.as_deref() {
                let _ = crate::service_lifecycle::write_private_file(&state_path, bytes, 0o600);
            }
            return Err(cancel_err);
        }
        return Ok(());
    }

    launchd.cancel_recovery_worker(&label)?;
    remove_handoff_recovery_files(&[&plist_path, &state_path, &stdout_path, &stderr_path])
}

fn observe_target_owner_lifetime_identity(
    state: &BridgeLaunchdJobState,
) -> Option<(u32, Option<u64>, Option<u64>)> {
    let pid = state
        .pid
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p > 0)?;
    if let Some(pid_i32) = state.pid
        && let Ok(obs) = platform_observe_macos::observe_pid(pid_i32)
    {
        return Some((
            pid,
            Some(obs.lifetime.started.seconds),
            Some(obs.lifetime.started.micros),
        ));
    }
    Some((pid, None, None))
}

fn target_owner_identity_changed(
    recovery_state: &BridgeHandoffRecoveryState,
    pid: u32,
    start_sec: Option<u64>,
    start_usec: Option<u64>,
) -> bool {
    let Some(prev_pid) = recovery_state.last_target_owner_pid else {
        return false;
    };
    if prev_pid != pid {
        return true;
    }
    match (
        recovery_state.last_target_owner_start_sec,
        recovery_state.last_target_owner_start_usec,
        start_sec,
        start_usec,
    ) {
        (Some(ps), Some(pu), Some(ns), Some(nu)) => ps != ns || pu != nu,
        _ => false,
    }
}

fn begin_and_complete_post_handoff_source_restore_under_lease(
    paths: &RuntimePaths,
    expected_journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
    reason: &str,
    allow_live_fenced: bool,
    #[cfg_attr(not(test), allow(unused_variables))] test_harness: Option<
        &DeclaredBridgeTestContext,
    >,
) -> Result<ExitCode, String> {
    match read_existing_bridge_journal(&paths.config_dir)? {
        None => Ok(ExitCode::SUCCESS),
        Some(fresh) if fresh.phase == BridgeTxPhase::OwnerConfirmed => Ok(ExitCode::SUCCESS),
        Some(fresh) => {
            if fresh != *expected_journal
                || fresh.phase != BridgeTxPhase::Chosen
                || fresh.business_admitted
                || fresh.confirmed_owner_pid.is_some()
            {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
            if fresh.handoff_restore_reason.is_some() {
                let plist_path = resolve_split_plist_path(&fresh)
                    .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
                return Err(complete_handoff_restore_under_lease(
                    paths,
                    &fresh,
                    &plist_path,
                    launchd,
                    false,
                    test_harness,
                ));
            }
            match inspect_target_handoff_state(launchd, &fresh) {
                TargetHandoffObservation::Unknown(err) => Err(format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:{err}"
                )),
                TargetHandoffObservation::TargetLive if !allow_live_fenced => {
                    Ok(ExitCode::from(75))
                }
                TargetHandoffObservation::TargetNotLive | TargetHandoffObservation::TargetLive => {
                    let plist_path = resolve_split_plist_path(&fresh)
                        .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
                    let restoring_journal = BridgeProgramTxJournal {
                        handoff_completed: false,
                        handoff_retry_reason: None,
                        handoff_restore_reason: Some(reason.to_owned()),
                        ..fresh
                    };
                    let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
                    write_bridge_journal(&journal_path, &restoring_journal).map_err(|error| {
                        format!(
                            "legacy_bridge_refused:uncertain_commit:restore_journal_write_failed:{reason}; journal={error}"
                        )
                    })?;
                    Err(complete_handoff_restore_under_lease(
                        paths,
                        &restoring_journal,
                        &plist_path,
                        launchd,
                        false,
                        test_harness,
                    ))
                }
            }
        }
    }
}

fn restore_source_after_unconfirmed_handoff_with_lease(
    paths: &RuntimePaths,
    expected_journal: &BridgeProgramTxJournal,
    launchd: &dyn BridgeLaunchdOps,
    reason: &str,
    allow_live_fenced: bool,
) -> Result<ExitCode, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)?;
    let res = begin_and_complete_post_handoff_source_restore_under_lease(
        paths,
        expected_journal,
        launchd,
        reason,
        allow_live_fenced,
        None,
    );
    drop(lease);
    res
}

pub(super) fn run_bridge_handoff_recovery(job_id: &str) -> Result<ExitCode, String> {
    if !super::valid_job_id(job_id) {
        return Err("invalid update job id".to_owned());
    }
    let _self_recovery_guard = ActiveRecoverySelfGuard::enter(job_id);
    let paths = RuntimePaths::discover()?;
    if let Err(error) = crate::update_scheduler::ensure_updates_allowed() {
        let cancel_suffix =
            match cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true) {
                Ok(()) => String::new(),
                Err(cancel_err) => format!("; recovery_cancel_failed={cancel_err}"),
            };
        return Err(format!(
            "legacy_bridge_refused:updates_disabled:{error}{cancel_suffix}"
        ));
    }
    let (state_path, _, _, _) = handoff_recovery_paths(&paths.config_dir, job_id);
    let journal = match read_existing_bridge_journal(&paths.config_dir)? {
        None => {
            cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true).map_err(
                |err| format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}"),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(journal) if journal.job_id != job_id => {
            cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true).map_err(
                |err| format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}"),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(journal) if journal.phase == BridgeTxPhase::OwnerConfirmed => {
            cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true).map_err(
                |err| format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}"),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(journal) => journal,
    };

    let mut recovery_state = read_handoff_recovery_state(&state_path)?.unwrap_or_else(|| {
        let (_, plist_path, _, _) = handoff_recovery_paths(&paths.config_dir, job_id);
        let worker_bin = paths
            .config_dir
            .join("runtime/generations")
            .join(&journal.target_generation)
            .join("herdr-mcp");
        BridgeHandoffRecoveryState {
            schema_version: HANDOFF_RECOVERY_STATE_SCHEMA_VERSION,
            job_id: job_id.to_owned(),
            label: handoff_recovery_label(job_id),
            plist_path: plist_path.to_string_lossy().into_owned(),
            worker_binary: worker_bin.to_string_lossy().into_owned(),
            target_sha256: journal.target_sha256.clone(),
            max_attempts: HANDOFF_RECOVERY_MAX_ATTEMPTS,
            attempts: 0,
            created_at_ms: super::now_ms_i64(),
            last_attempt_at_ms: None,
            last_target_owner_pid: None,
            last_target_owner_start_sec: None,
            last_target_owner_start_usec: None,
            target_pid_changes: 0,
        }
    });

    if journal.phase == BridgeTxPhase::Claiming && current_points_to_target(&paths, &journal) {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }

    if recovery_state.attempts >= recovery_state.max_attempts {
        if journal.phase == BridgeTxPhase::Chosen
            && journal.handoff_completed
            && journal.handoff_restore_reason.is_none()
        {
            let launchd = resolve_bridge_launchd_ops(&paths.config_dir, None)?;
            let converge_res = restore_source_after_unconfirmed_handoff_with_lease(
                &paths,
                &journal,
                launchd.as_ref(),
                "post_handoff_owner_confirmation_exhausted",
                true,
            );
            match converge_res {
                Ok(ExitCode::SUCCESS) => {
                    cancel_and_cleanup_handoff_recovery(
                        &paths.config_dir,
                        job_id,
                        Some(launchd.as_ref()),
                        true,
                    )
                    .map_err(|err| {
                        format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}")
                    })?;
                    return Ok(ExitCode::SUCCESS);
                }
                Ok(_) => {}
                Err(restore_err) => {
                    if matches!(read_existing_bridge_journal(&paths.config_dir), Ok(None)) {
                        return Err(restore_err);
                    }
                    let cancel_suffix = match cancel_and_cleanup_handoff_recovery(
                        &paths.config_dir,
                        job_id,
                        Some(launchd.as_ref()),
                        true,
                    ) {
                        Ok(()) => String::new(),
                        Err(cancel_err) => format!("; recovery_cancel_failed={cancel_err}"),
                    };
                    return Err(format!(
                        "legacy_bridge_refused:handoff_recovery_attempts_exhausted:{restore_err}{cancel_suffix}"
                    ));
                }
            }
        }
        let cancel_suffix =
            match cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true) {
                Ok(()) => String::new(),
                Err(cancel_err) => format!("; recovery_cancel_failed={cancel_err}"),
            };
        return Err(format!(
            "legacy_bridge_refused:handoff_recovery_attempts_exhausted{cancel_suffix}"
        ));
    }
    recovery_state.attempts = recovery_state.attempts.saturating_add(1);
    recovery_state.last_attempt_at_ms = Some(super::now_ms_i64());
    write_handoff_recovery_state(&state_path, &recovery_state)?;

    let mut journal = journal;
    if matches!(
        journal.phase,
        BridgeTxPhase::Claiming | BridgeTxPhase::Claimed
    ) && !current_points_to_target(&paths, &journal)
    {
        let lease = ServiceMutationLease::acquire(&paths.config_dir)
            .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
        let under_lease_journal = match read_existing_bridge_journal(&paths.config_dir)? {
            None => {
                drop(lease);
                cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true)
                    .map_err(|err| {
                        format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}")
                    })?;
                return Ok(ExitCode::SUCCESS);
            }
            Some(fresh)
                if fresh.job_id != job_id || fresh.phase == BridgeTxPhase::OwnerConfirmed =>
            {
                drop(lease);
                cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true)
                    .map_err(|err| {
                        format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}")
                    })?;
                return Ok(ExitCode::SUCCESS);
            }
            Some(fresh) => fresh,
        };
        if under_lease_journal.phase == BridgeTxPhase::Claiming
            && current_points_to_target(&paths, &under_lease_journal)
        {
            return Err("legacy_bridge_refused:conflicting_journal".to_owned());
        }
        if under_lease_journal.phase == BridgeTxPhase::Chosen
            || (under_lease_journal.phase == BridgeTxPhase::Claimed
                && current_points_to_target(&paths, &under_lease_journal))
        {
            journal = under_lease_journal;
        } else {
            if under_lease_journal.claimed_worker_pid == 0 {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
            if under_lease_journal.claimed_worker_pid != std::process::id() {
                prove_previous_executor_gone(under_lease_journal.claimed_worker_pid)?;
            }
            if let Some(init_pid) = under_lease_journal.initial_worker_pid
                && init_pid != under_lease_journal.claimed_worker_pid
                && init_pid != std::process::id()
            {
                prove_previous_executor_gone(init_pid)?;
            }
            verify_pre_switch_source_on_disk(&paths, &under_lease_journal)?;
            drop(lease);
            cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true).map_err(
                |err| format!("legacy_bridge_refused:handoff_recovery_cancel_failed:{err}"),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
    }

    if journal.phase == BridgeTxPhase::Chosen
        && journal.handoff_completed
        && journal.handoff_restore_reason.is_none()
    {
        let launchd = resolve_bridge_launchd_ops(&paths.config_dir, None)?;
        let state = launchd
            .inspect_job(&journal.service_label)
            .map_err(|err| format!("legacy_bridge_refused:handoff_launchd_state_unknown:{err}"))?;
        if state.loaded
            && state.loaded_generation.as_deref() == Some(journal.target_generation.as_str())
            && !source_owner_still_holds_job(&journal, &state)
        {
            match launchd.classify_owner_liveness(&state) {
                OwnerLiveness::Unknown => {
                    return Err(format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:cannot verify live target process for {} ({}) pid={:?}",
                        journal.service_label, journal.target_generation, state.pid
                    ));
                }
                OwnerLiveness::Live => {
                    if let Some((pid, start_sec, start_usec)) =
                        observe_target_owner_lifetime_identity(&state)
                    {
                        if target_owner_identity_changed(
                            &recovery_state,
                            pid,
                            start_sec,
                            start_usec,
                        ) {
                            recovery_state.target_pid_changes =
                                recovery_state.target_pid_changes.saturating_add(1);
                        }
                        recovery_state.last_target_owner_pid = Some(pid);
                        recovery_state.last_target_owner_start_sec = start_sec;
                        recovery_state.last_target_owner_start_usec = start_usec;
                    }
                    write_handoff_recovery_state(&state_path, &recovery_state)?;
                    if recovery_state.target_pid_changes >= HANDOFF_TARGET_CRASHLOOP_PID_CHANGES {
                        return restore_source_after_unconfirmed_handoff_with_lease(
                            &paths,
                            &journal,
                            launchd.as_ref(),
                            "post_handoff_target_crashloop",
                            true,
                        );
                    }
                    return Ok(ExitCode::from(75));
                }
                OwnerLiveness::NotLive => {
                    return restore_source_after_unconfirmed_handoff_with_lease(
                        &paths,
                        &journal,
                        launchd.as_ref(),
                        "post_handoff_target_not_live",
                        false,
                    );
                }
            }
        }
        return restore_source_after_unconfirmed_handoff_with_lease(
            &paths,
            &journal,
            launchd.as_ref(),
            "post_handoff_target_unloaded",
            false,
        );
    }

    let snapshot = UpdateStore::read_existing_job_snapshot(&paths, job_id)?;
    let expected_target_version = active_target_version_for_runtime();
    let result = handoff_existing_bridge_journal_for_version(
        &paths,
        job_id,
        snapshot.as_ref(),
        &expected_target_version,
    );
    match read_existing_bridge_journal(&paths.config_dir) {
        Ok(None) => {
            if let Err(cancel_err) =
                cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true)
            {
                if result.is_ok() {
                    return Err(format!(
                        "legacy_bridge_refused:handoff_recovery_cancel_failed:{cancel_err}"
                    ));
                }
                eprintln!(
                    "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {job_id}: {cancel_err}"
                );
            }
        }
        Ok(Some(refreshed)) if refreshed.phase == BridgeTxPhase::OwnerConfirmed => {
            if let Err(cancel_err) =
                cancel_and_cleanup_handoff_recovery(&paths.config_dir, job_id, None, true)
            {
                if result.is_ok() {
                    return Err(format!(
                        "legacy_bridge_refused:handoff_recovery_cancel_failed:{cancel_err}"
                    ));
                }
                eprintln!(
                    "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {job_id}: {cancel_err}"
                );
            }
        }
        _ => {}
    }
    result
}

// Decision: `bootout` + wait old owner exited + `bootstrap` (not `kickstart -k`) is
// required because `commit_program_choice` mutates `EnvironmentVariables.HERDR_MCP_RUNTIME_GENERATION`
// in the split server plist, and `kickstart -k` keeps launchd's cached job environment.
// Only `journal.service_label` (`dev.herdr-mcp.server`) is handed off here: `link-prod`
// stays running so a single Link connection persists (and `link/run.rs` refuses `Chosen`
// until `OwnerConfirmed`), `herdr-supervisor` and `auto-update` have unchanged plists,
// and `health-watchdog` yields via `lsof -t service-mutation.lock` while the lease is held.
fn handoff_launchd_owner(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
    launchd: &dyn BridgeLaunchdOps,
    #[cfg_attr(not(test), allow(unused_variables))] test_harness: Option<
        &DeclaredBridgeTestContext,
    >,
) -> Result<BridgeProgramTxJournal, String> {
    let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
    let mut working_journal = match read_existing_bridge_journal(&paths.config_dir)? {
        None => return Ok(journal.clone()),
        Some(fresh) => {
            if fresh.phase == BridgeTxPhase::OwnerConfirmed {
                return Ok(fresh);
            }
            if fresh != *journal
                || fresh.phase != BridgeTxPhase::Chosen
                || fresh.business_admitted
                || fresh.service_label != paths.instance.service_label()
            {
                return Err("legacy_bridge_refused:conflicting_journal".to_owned());
            }
            if fresh.handoff_restore_reason.is_some() {
                let plist_path = resolve_split_plist_path(&fresh)
                    .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
                return Err(complete_handoff_restore_under_lease(
                    paths,
                    &fresh,
                    &plist_path,
                    launchd,
                    false,
                    test_harness,
                ));
            }
            if fresh.handoff_completed {
                match inspect_target_handoff_state(launchd, &fresh) {
                    TargetHandoffObservation::TargetLive => return Ok(fresh),
                    TargetHandoffObservation::Unknown(err) => {
                        return Err(format!(
                            "legacy_bridge_refused:handoff_launchd_state_unknown:{err}"
                        ));
                    }
                    TargetHandoffObservation::TargetNotLive => {
                        let res = begin_and_complete_post_handoff_source_restore_under_lease(
                            paths,
                            &fresh,
                            launchd,
                            "post_handoff_target_not_live",
                            false,
                            test_harness,
                        );
                        return match res {
                            Ok(ExitCode::SUCCESS) => {
                                read_existing_bridge_journal(&paths.config_dir)?.ok_or_else(|| {
                                    "legacy_bridge_refused:conflicting_journal".to_owned()
                                })
                            }
                            Ok(_) => Ok(fresh),
                            Err(err) => Err(err),
                        };
                    }
                }
            }
            fresh
        }
    };

    enum HandoffStepError {
        RetryableWaitOwnerExited(String),
        RetryableUnknown(String),
        DefiniteFailure(String),
    }

    let plist_path = resolve_split_plist_path(&working_journal)
        .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
    let mut old_owner_exited_proven = false;

    let handoff_result = (|| -> Result<(), HandoffStepError> {
        let initial_state = launchd
            .inspect_job(&working_journal.service_label)
            .map_err(HandoffStepError::RetryableUnknown)?;
        if initial_state.loaded {
            if initial_state.loaded_generation.as_deref()
                == Some(working_journal.target_generation.as_str())
                && !source_owner_still_holds_job(&working_journal, &initial_state)
            {
                match launchd.classify_owner_liveness(&initial_state) {
                    OwnerLiveness::Live => {
                        if let Err(wait_err) = wait_and_prune_observed_owners_inner(
                            &journal_path,
                            &mut working_journal,
                            launchd,
                        ) {
                            return Err(HandoffStepError::RetryableWaitOwnerExited(
                                record_handoff_wait_retry_state(
                                    paths,
                                    &journal_path,
                                    &mut working_journal,
                                    grant_completion,
                                    wait_err,
                                ),
                            ));
                        }
                        working_journal.handoff_completed = true;
                        working_journal.handoff_retry_reason = None;
                        write_bridge_journal(&journal_path, &working_journal).map_err(|error| {
                            HandoffStepError::RetryableUnknown(format!(
                                "cannot persist handoff_completed journal: {error}"
                            ))
                        })?;
                        return Ok(());
                    }
                    OwnerLiveness::Unknown => {
                        return Err(HandoffStepError::RetryableUnknown(format!(
                            "cannot verify live target process for {} ({}) pid={:?}",
                            working_journal.service_label,
                            working_journal.target_generation,
                            initial_state.pid
                        )));
                    }
                    OwnerLiveness::NotLive => {}
                }
            }
            if initial_state.loaded_generation.as_deref()
                != Some(working_journal.source_generation.as_str())
                && !source_owner_still_holds_job(&working_journal, &initial_state)
            {
                return Err(HandoffStepError::DefiniteFailure(format!(
                    "unexpected loaded launchd generation {} for {}",
                    initial_state
                        .loaded_generation
                        .as_deref()
                        .unwrap_or("missing"),
                    working_journal.service_label
                )));
            }

            verify_target_program_on_disk(paths, &working_journal, &plist_path)
                .map_err(HandoffStepError::DefiniteFailure)?;
            if is_current_recovery_self_for_job(&working_journal.job_id) {
                ensure_handoff_recovery_scheduled_if_missing(paths, &working_journal, launchd)
            } else {
                ensure_handoff_recovery_scheduled(paths, &working_journal, launchd)
            }
            .map_err(HandoffStepError::RetryableUnknown)?;

            if let Some(live_pid) = initial_state.pid.and_then(|p| u32::try_from(p).ok())
                && live_pid > 0
            {
                record_observed_owner_pid(&journal_path, &mut working_journal, live_pid).map_err(
                    |error| {
                        HandoffStepError::RetryableUnknown(format!(
                            "cannot persist observed owner pid: {error}"
                        ))
                    },
                )?;
            }

            let service_label = working_journal.service_label.clone();
            launchd
                .bootout(&service_label, &mut |pid| {
                    if let Ok(pid_u32) = u32::try_from(pid)
                        && pid_u32 > 0
                    {
                        record_observed_owner_pid(&journal_path, &mut working_journal, pid_u32)
                            .map_err(|error| {
                                format!("cannot persist observed owner pid: {error}")
                            })?;
                    }
                    Ok(())
                })
                .map_err(|err| match err {
                    LaunchdOpError::Unknown(msg) => HandoffStepError::RetryableUnknown(msg),
                    LaunchdOpError::Failed(msg) => HandoffStepError::DefiniteFailure(msg),
                })?;

            let post_bootout = launchd
                .inspect_job(&working_journal.service_label)
                .map_err(HandoffStepError::RetryableUnknown)?;
            if let Some(post_pid) = post_bootout.pid.and_then(|p| u32::try_from(p).ok())
                && post_pid > 0
            {
                record_observed_owner_pid(&journal_path, &mut working_journal, post_pid).map_err(
                    |error| {
                        HandoffStepError::RetryableUnknown(format!(
                            "cannot persist post-bootout owner pid: {error}"
                        ))
                    },
                )?;
            }
            if post_bootout.loaded {
                return Err(HandoffStepError::DefiniteFailure(format!(
                    "launchd service {} remained loaded after bootout",
                    working_journal.service_label
                )));
            }

            if let Err(wait_err) =
                wait_and_prune_observed_owners_inner(&journal_path, &mut working_journal, launchd)
            {
                return Err(HandoffStepError::RetryableWaitOwnerExited(
                    record_handoff_wait_retry_state(
                        paths,
                        &journal_path,
                        &mut working_journal,
                        grant_completion,
                        wait_err,
                    ),
                ));
            }
            old_owner_exited_proven = true;
            #[cfg(test)]
            if let Some(harness) = test_harness
                && harness.exit_after_bootout_before_bootstrap()
            {
                std::process::exit(81);
            }
        } else {
            ensure_handoff_recovery_scheduled_if_missing(paths, &working_journal, launchd)
                .map_err(HandoffStepError::RetryableUnknown)?;
            if let Err(wait_err) =
                wait_and_prune_observed_owners_inner(&journal_path, &mut working_journal, launchd)
            {
                return Err(HandoffStepError::RetryableWaitOwnerExited(
                    record_handoff_wait_retry_state(
                        paths,
                        &journal_path,
                        &mut working_journal,
                        grant_completion,
                        wait_err,
                    ),
                ));
            }
            old_owner_exited_proven = true;
        }

        verify_target_program_on_disk(paths, &working_journal, &plist_path)
            .map_err(HandoffStepError::DefiniteFailure)?;
        if !pending_old_owner_identities(&working_journal).is_empty() {
            return Err(HandoffStepError::DefiniteFailure(
                "unproven old owner pids remain before target bootstrap".to_owned(),
            ));
        }

        launchd
            .bootstrap(&plist_path, &working_journal.service_label)
            .map_err(|err| match err {
                LaunchdOpError::Unknown(msg) => HandoffStepError::RetryableUnknown(msg),
                LaunchdOpError::Failed(msg) => HandoffStepError::DefiniteFailure(msg),
            })?;
        let reloaded = launchd
            .wait_owner_live(
                &working_journal.service_label,
                &working_journal.target_generation,
            )
            .map_err(|err| match err {
                WaitOwnerLiveError::Unknown(msg) => HandoffStepError::RetryableUnknown(msg),
                WaitOwnerLiveError::NotLive(msg) => HandoffStepError::DefiniteFailure(msg),
            })?;
        if source_owner_still_holds_job(&working_journal, &reloaded) {
            return Err(HandoffStepError::DefiniteFailure(format!(
                "source owner still holds {} after bootstrap",
                working_journal.service_label
            )));
        }
        working_journal.handoff_completed = true;
        working_journal.handoff_retry_reason = None;
        write_bridge_journal(&journal_path, &working_journal).map_err(|error| {
            HandoffStepError::RetryableUnknown(format!(
                "cannot persist handoff_completed journal: {error}"
            ))
        })?;
        Ok(())
    })();

    match handoff_result {
        Ok(()) => Ok(working_journal),
        Err(HandoffStepError::RetryableWaitOwnerExited(retry_err)) => Err(retry_err),
        Err(HandoffStepError::RetryableUnknown(unknown_err)) => Err(format!(
            "legacy_bridge_refused:handoff_launchd_state_unknown:{unknown_err}"
        )),
        Err(HandoffStepError::DefiniteFailure(handoff_err)) => {
            Err(restore_program_config_after_handoff_failure(
                paths,
                &working_journal,
                &plist_path,
                launchd,
                old_owner_exited_proven,
                &handoff_err,
                test_harness,
            ))
        }
    }
}

fn restore_program_config_after_handoff_failure(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    plist_path: &Path,
    launchd: &dyn BridgeLaunchdOps,
    old_owner_exited_proven: bool,
    handoff_err: &str,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> String {
    // Safety gates: never rewind program config if the new owner already took over,
    // if handoff already completed, or if launchd already reports a live or unknown target owner.
    let fresh = match read_existing_bridge_journal(&paths.config_dir) {
        Ok(Some(fresh))
            if fresh == *journal
                && fresh.phase == BridgeTxPhase::Chosen
                && !fresh.business_admitted
                && !fresh.handoff_completed =>
        {
            fresh
        }
        _ => {
            return format!(
                "legacy_bridge_refused:uncertain_commit:owner_took_over_during_handoff:{handoff_err}"
            );
        }
    };
    match launchd.inspect_job(&fresh.service_label) {
        Err(inspect_err) => {
            return format!(
                "legacy_bridge_refused:handoff_launchd_state_unknown:{inspect_err}; handoff={handoff_err}"
            );
        }
        Ok(state)
            if state.loaded
                && state.loaded_generation.as_deref() == Some(fresh.target_generation.as_str()) =>
        {
            match launchd.classify_owner_liveness(&state) {
                OwnerLiveness::Live => {
                    return format!(
                        "legacy_bridge_refused:uncertain_commit:target_already_loaded:{handoff_err}"
                    );
                }
                OwnerLiveness::Unknown => {
                    return format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:cannot confirm target liveness for {}; handoff={handoff_err}",
                        fresh.service_label
                    );
                }
                OwnerLiveness::NotLive => {}
            }
        }
        Ok(_) => {}
    }

    let restoring_journal = BridgeProgramTxJournal {
        handoff_retry_reason: None,
        handoff_restore_reason: Some(handoff_err.to_owned()),
        ..fresh
    };
    let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
    if let Err(write_err) = write_bridge_journal(&journal_path, &restoring_journal) {
        return format!(
            "legacy_bridge_refused:uncertain_commit:restore_journal_write_failed:{handoff_err}; journal={write_err}"
        );
    }

    complete_handoff_restore_under_lease(
        paths,
        &restoring_journal,
        plist_path,
        launchd,
        old_owner_exited_proven,
        test_harness,
    )
}

fn complete_handoff_restore_under_lease(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    plist_path: &Path,
    launchd: &dyn BridgeLaunchdOps,
    old_owner_exited_proven: bool,
    #[cfg_attr(not(test), allow(unused_variables))] test_harness: Option<
        &DeclaredBridgeTestContext,
    >,
) -> String {
    let handoff_err = journal
        .handoff_restore_reason
        .as_deref()
        .unwrap_or("handoff_failed");

    let fresh_journal = match read_existing_bridge_journal(&paths.config_dir) {
        Ok(Some(fresh))
            if fresh == *journal
                && fresh.phase == BridgeTxPhase::Chosen
                && !fresh.business_admitted
                && !fresh.handoff_completed
                && fresh.confirmed_owner_pid.is_none()
                && fresh.handoff_restore_reason.is_some() =>
        {
            fresh
        }
        Ok(Some(_)) | Ok(None) => {
            return format!(
                "legacy_bridge_refused:uncertain_commit:owner_took_over_during_handoff:{handoff_err}"
            );
        }
        Err(read_err) => {
            return format!(
                "legacy_bridge_refused:uncertain_commit:restore_journal_read_failed:{handoff_err}; journal={read_err}"
            );
        }
    };

    let tx_dir = paths.config_dir.join("update/bridge-tx");
    let backup_path = tx_dir.join(format!("source-plist-{}.bak", fresh_journal.job_id));
    let backup_bytes = match open_and_read_bounded_regular_file(
        &backup_path,
        PLIST_MAX_BYTES,
        "source plist backup",
    ) {
        Ok((_, bytes)) if sha256_bytes(&bytes) == fresh_journal.source_plist_sha256 => bytes,
        Ok(_) => {
            return format!(
                "legacy_bridge_refused:uncertain_commit:program_restore_failed:{handoff_err}; restore=source plist backup digest mismatch"
            );
        }
        Err(err) => {
            return format!(
                "legacy_bridge_refused:uncertain_commit:program_restore_failed:{handoff_err}; restore={err}"
            );
        }
    };
    let runtime_dir = paths.config_dir.join("runtime");
    let source_bin = runtime_dir
        .join("generations")
        .join(&fresh_journal.source_generation)
        .join("herdr-mcp");
    let source_verify = (|| -> Result<(), String> {
        ensure_executable_regular_file(&source_bin)?;
        let source_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&source_bin)
            .map_err(|error| {
                format!(
                    "cannot open source binary {}: {error}",
                    source_bin.display()
                )
            })?;
        verify_open_file_sha256(&source_file, &fresh_journal.source_sha256)?;
        Ok(())
    })();
    if let Err(err) = source_verify {
        return format!(
            "legacy_bridge_refused:uncertain_commit:program_restore_failed:{handoff_err}; restore={err}"
        );
    }

    let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
    let mut working_journal = fresh_journal.clone();
    let mut source_reloaded = false;
    let mut needs_source_bootstrap = false;

    match launchd.inspect_job(&fresh_journal.service_label) {
        Err(inspect_err) => {
            return format!(
                "legacy_bridge_refused:handoff_launchd_state_unknown:{inspect_err}; handoff={handoff_err}"
            );
        }
        Ok(state)
            if state.loaded
                && state.loaded_generation.as_deref()
                    == Some(fresh_journal.target_generation.as_str()) =>
        {
            if launchd.classify_owner_liveness(&state) == OwnerLiveness::Unknown {
                return format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:cannot confirm target liveness for {}; handoff={handoff_err}",
                    fresh_journal.service_label
                );
            }
            if let Some(pid) = state.pid.and_then(|p| u32::try_from(p).ok())
                && pid > 0
                && let Err(err) =
                    record_observed_owner_pid(&journal_path, &mut working_journal, pid)
            {
                return format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:cannot persist observed owner pid: {err}; handoff={handoff_err}"
                );
            }
            match launchd.bootout(&fresh_journal.service_label, &mut |pid| {
                if let Ok(pid_u32) = u32::try_from(pid)
                    && pid_u32 > 0
                {
                    record_observed_owner_pid(&journal_path, &mut working_journal, pid_u32)
                        .map_err(|error| format!("cannot persist observed owner pid: {error}"))?;
                }
                Ok(())
            }) {
                Err(LaunchdOpError::Unknown(err)) => {
                    return format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:{err}; handoff={handoff_err}"
                    );
                }
                Err(LaunchdOpError::Failed(err)) => {
                    return format!(
                        "legacy_bridge_refused:source_reload_failed:{err}; handoff={handoff_err}"
                    );
                }
                Ok(()) => {}
            }
            let post_bootout = match launchd.inspect_job(&fresh_journal.service_label) {
                Ok(post) => post,
                Err(inspect_err) => {
                    return format!(
                        "legacy_bridge_refused:handoff_launchd_state_unknown:{inspect_err}; handoff={handoff_err}"
                    );
                }
            };
            if let Some(post_pid) = post_bootout.pid.and_then(|p| u32::try_from(p).ok())
                && post_pid > 0
                && let Err(err) =
                    record_observed_owner_pid(&journal_path, &mut working_journal, post_pid)
            {
                return format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:cannot persist post-bootout owner pid: {err}; handoff={handoff_err}"
                );
            }
            if post_bootout.loaded {
                return format!(
                    "legacy_bridge_refused:source_reload_failed:launchd service {} remained loaded after bootout; handoff={handoff_err}",
                    fresh_journal.service_label
                );
            }
            if let Err(wait_err) =
                wait_and_prune_observed_owners_inner(&journal_path, &mut working_journal, launchd)
            {
                return format!(
                    "legacy_bridge_refused:handoff_wait_owner_exited_retryable:{wait_err}"
                );
            }
            needs_source_bootstrap = true;
        }
        Ok(state) if !state.loaded => {
            if (!old_owner_exited_proven
                || !pending_old_owner_identities(&working_journal).is_empty())
                && let Err(wait_err) = wait_and_prune_observed_owners_inner(
                    &journal_path,
                    &mut working_journal,
                    launchd,
                )
            {
                return format!(
                    "legacy_bridge_refused:handoff_wait_owner_exited_retryable:{wait_err}"
                );
            }
            needs_source_bootstrap = true;
        }
        Ok(state) => {
            if state.loaded_generation.as_deref() == Some(fresh_journal.source_generation.as_str())
                && !source_owner_still_holds_job(&fresh_journal, &state)
            {
                source_reloaded = true;
            }
        }
    }

    let restore_program = (|| -> Result<(), String> {
        let current_link = runtime_dir.join("current");
        let source_rel = PathBuf::from("generations").join(&fresh_journal.source_generation);
        let temp_link = runtime_dir.join(format!(
            ".current-bridge-restore-{}-{}",
            std::process::id(),
            super::now_ms_i64()
        ));
        symlink(&source_rel, &temp_link)
            .map_err(|error| format!("cannot create source runtime/current symlink: {error}"))?;
        if let Err(error) = fs::rename(&temp_link, &current_link) {
            let _ = fs::remove_file(&temp_link);
            return Err(format!("cannot restore runtime/current symlink: {error}"));
        }
        service_manager::sync_dir(&runtime_dir)?;

        service_manager::atomic_write_fsynced_with_parent_sync(
            plist_path,
            &backup_bytes,
            0o600,
            || {},
            service_manager::sync_dir,
        )?;

        if fs::read_link(&current_link)
            .map_err(|error| format!("cannot verify restored runtime/current: {error}"))?
            != source_rel
        {
            return Err("restored runtime/current verification failed".to_owned());
        }
        let restored_plist =
            read_bounded_regular_file(plist_path, PLIST_MAX_BYTES, "restored split plist")?;
        if sha256_bytes(&restored_plist) != fresh_journal.source_plist_sha256 {
            return Err("restored split plist digest mismatch".to_owned());
        }
        Ok(())
    })();

    if let Err(restore_err) = restore_program {
        return format!(
            "legacy_bridge_refused:uncertain_commit:program_restore_failed:{handoff_err}; restore={restore_err}"
        );
    }

    if needs_source_bootstrap {
        if !pending_old_owner_identities(&working_journal).is_empty()
            && let Err(wait_err) =
                wait_and_prune_observed_owners_inner(&journal_path, &mut working_journal, launchd)
        {
            return format!("legacy_bridge_refused:handoff_wait_owner_exited_retryable:{wait_err}");
        }
        match launchd.bootstrap(plist_path, &fresh_journal.service_label) {
            Ok(()) => {
                source_reloaded = true;
            }
            Err(LaunchdOpError::Unknown(err)) => {
                return format!(
                    "legacy_bridge_refused:handoff_launchd_state_unknown:{err}; handoff={handoff_err}"
                );
            }
            Err(LaunchdOpError::Failed(err)) => {
                return format!(
                    "legacy_bridge_refused:source_reload_failed:{err}; handoff={handoff_err}"
                );
            }
        }
    }

    match launchd.wait_owner_live(
        &fresh_journal.service_label,
        &fresh_journal.source_generation,
    ) {
        Ok(_) => {}
        Err(WaitOwnerLiveError::Unknown(err)) => {
            return format!(
                "legacy_bridge_refused:handoff_launchd_state_unknown:{err}; handoff={handoff_err}"
            );
        }
        Err(WaitOwnerLiveError::NotLive(err)) => {
            return format!(
                "legacy_bridge_refused:source_reload_failed:{err}; handoff={handoff_err}"
            );
        }
    }

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.fail_restore_job_row_update()
    {
        return format!(
            "legacy_bridge_refused:uncertain_commit:job_row_update_failed:{handoff_err}; job_store=simulated_restore_job_row_failure"
        );
    }

    let detail = format!(
        "legacy bridge launchd handoff failed ({handoff_err}); program config restored to {} (source_reloaded={source_reloaded})",
        fresh_journal.source_generation
    );
    let job_row_result = (|| -> Result<(), String> {
        let store = UpdateStore::open(paths)?;
        let existing = store.update_job(&fresh_journal.job_id)?;
        if existing.as_ref().is_some_and(|row| row.state == "failed") {
            return Ok(());
        }
        store.update_update_job(
            &fresh_journal.job_id,
            "failed",
            Some(&detail),
            None,
            super::now_ms_i64(),
        )
    })();
    if let Err(job_err) = job_row_result {
        return format!(
            "legacy_bridge_refused:uncertain_commit:job_row_update_failed:{handoff_err}; job_store={job_err}"
        );
    }

    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.fail_after_restore_job_row_before_archive()
    {
        return format!(
            "legacy_bridge_refused:uncertain_commit:simulated_crash_after_restore_row_before_archive:{handoff_err}"
        );
    }

    if let Err(archive_err) = archive_bridge_tx_files(
        &paths.config_dir,
        &fresh_journal.job_id,
        Some("handoff-restored"),
    ) {
        return format!(
            "legacy_bridge_refused:uncertain_commit:journal_archive_failed:{handoff_err}; archive={archive_err}"
        );
    }
    if let Err(cancel_err) = cancel_and_cleanup_handoff_recovery(
        &paths.config_dir,
        &fresh_journal.job_id,
        Some(launchd),
        false,
    ) {
        eprintln!(
            "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {}: {cancel_err}",
            fresh_journal.job_id
        );
    }

    format!("legacy_bridge_refused:handoff_failed_program_restored:{handoff_err}")
}

fn resolve_running_owner_pid(
    config_dir: &Path,
    service_label: &str,
    test_harness: Option<&DeclaredBridgeTestContext>,
    under_lease: bool,
) -> Result<libc::pid_t, String> {
    let pid = match test_harness {
        Some(harness) => {
            #[cfg(test)]
            {
                if under_lease {
                    harness.owner_pid_under_lease.unwrap_or(harness.owner_pid)
                } else {
                    harness.owner_pid
                }
            }
            #[cfg(not(test))]
            match *harness {}
        }
        None => {
            let _ = under_lease;
            #[cfg(test)]
            {
                let launchd = resolve_bridge_launchd_ops(config_dir, None)?;
                launchd
                    .inspect_job(service_label)
                    .ok()
                    .and_then(|state| state.pid)
            }
            #[cfg(not(test))]
            {
                let _ = config_dir;
                RealBridgeLaunchd
                    .inspect_job(service_label)
                    .ok()
                    .and_then(|state| state.pid)
            }
        }
    };
    pid.filter(|pid| *pid > 0)
        .ok_or_else(|| "legacy_bridge_refused:unknown_owner".to_owned())
}

fn observe_owner_pid(pid: libc::pid_t) -> Result<ProcessObservation, String> {
    platform_observe_macos::observe_pid(pid)
        .map_err(|_| "legacy_bridge_refused:unknown_owner".to_owned())
}

fn observe_worker_self(
    staged_file: &File,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<ProcessObservation, String> {
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut obs = platform_observe_macos::observe_self()
        .map_err(|_| "legacy_bridge_refused:unknown_owner".to_owned())?;
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness.worker_vnode_from_staged
    {
        let staged_vnode = platform_observe_macos::vnode_id_of_open_file(staged_file)
            .map_err(|_| "legacy_bridge_refused:local_identity".to_owned())?;
        obs.text_vnode = staged_vnode;
    }
    #[cfg(not(test))]
    let _ = (staged_file, test_harness);
    Ok(obs)
}

struct DualReleaseProofMaterial {
    source_manifest_bytes: Vec<u8>,
    source_manifest_attestation: Vec<u8>,
    source_binary_attestation: Vec<u8>,
    target_manifest_bytes: Vec<u8>,
    target_manifest_attestation: Vec<u8>,
    target_binary_attestation: Vec<u8>,
    qualification_bytes: Vec<u8>,
}

fn acquire_dual_release_material(
    decl: &DeclaredBridgeSpec,
    job: &UpdateJobRecord,
    target_manifest: &VerifiedTargetManifest,
    fetched_target_manifest: Option<(Vec<u8>, Vec<u8>)>,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<DualReleaseProofMaterial, String> {
    #[cfg(test)]
    if let Some(harness) = test_harness
        && let Some(material) = &harness.release_material
    {
        return Ok(DualReleaseProofMaterial {
            source_manifest_bytes: material.source_manifest_bytes.clone(),
            source_manifest_attestation: material.source_manifest_attestation.clone(),
            source_binary_attestation: material.source_binary_attestation.clone(),
            target_manifest_bytes: material.target_manifest_bytes.clone(),
            target_manifest_attestation: material.target_manifest_attestation.clone(),
            target_binary_attestation: material.target_binary_attestation.clone(),
            qualification_bytes: material.qualification_bytes.clone(),
        });
    }
    let _ = test_harness;

    let client = bridge_http_client()?;
    let source_manifest_url = Url::parse(&format!(
        "https://github.com/{}/releases/download/v1.4.1/{RUNTIME_MANIFEST_NAME}",
        release_trust::RELEASE_REPOSITORY
    ))
    .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
    let source_manifest_bytes = fetch_bounded_once(
        &client,
        &source_manifest_url,
        MANIFEST_MAX_BYTES,
        "source manifest",
    )
    .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
    let source_value: serde_json::Value = serde_json::from_slice(&source_manifest_bytes)
        .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
    let source_plan = parse_release_plan(&source_value, &decl.target)
        .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
    if source_plan.tag != "v1.4.1" || source_plan.asset.sha256 != decl.source_sha256 {
        return Err("legacy_bridge_refused:release_trust".to_owned());
    }
    let source_manifest_sha256 = sha256_bytes(&source_manifest_bytes);
    let source_manifest_attestation = fetch_github_attestation(
        &client,
        &source_manifest_sha256,
        RUNTIME_MANIFEST_NAME,
        &source_plan.identity,
    )
    .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
    let source_binary_attestation = fetch_github_attestation(
        &client,
        &source_plan.asset.sha256,
        &source_plan.asset.name,
        &source_plan.identity,
    )
    .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;

    let (target_manifest_bytes, target_manifest_attestation) = match fetched_target_manifest {
        Some(pair) => pair,
        None => {
            let target_manifest_url = Url::parse(&format!(
                "https://github.com/{}/releases/download/{}/{RUNTIME_MANIFEST_NAME}",
                target_manifest.plan.identity.repository, target_manifest.plan.identity.tag
            ))
            .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
            let bytes = fetch_bounded_once(
                &client,
                &target_manifest_url,
                MANIFEST_MAX_BYTES,
                "target manifest",
            )
            .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
            let manifest_sha = sha256_bytes(&bytes);
            if manifest_sha != target_manifest.manifest_digest {
                return Err("legacy_bridge_refused:release_trust".to_owned());
            }
            let att = fetch_github_attestation(
                &client,
                &manifest_sha,
                RUNTIME_MANIFEST_NAME,
                &target_manifest.plan.identity,
            )
            .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;
            (bytes, att)
        }
    };
    let target_binary_attestation = fetch_github_attestation(
        &client,
        &job.sha256,
        &job.asset_name,
        &target_manifest.plan.identity,
    )
    .map_err(|_| "legacy_bridge_refused:release_trust".to_owned())?;

    let qual_url = legacy_pair::qualification_asset_url(
        &target_manifest.plan.identity,
        &decl.qualification_asset,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    let qualification_bytes = fetch_bounded_once(
        &client,
        &qual_url,
        legacy_pair::QUALIFICATION_MAX_BYTES,
        "qualification",
    )
    .map_err(|_| "legacy_bridge_refused:qualification".to_owned())?;
    legacy_pair::verify_qualification_bytes(&qualification_bytes, &decl.qualification_sha256)
        .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;

    Ok(DualReleaseProofMaterial {
        source_manifest_bytes,
        source_manifest_attestation,
        source_binary_attestation,
        target_manifest_bytes,
        target_manifest_attestation,
        target_binary_attestation,
        qualification_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_dual_release_material(
    platform: &str,
    expected_target_version: &str,
    material: &DualReleaseProofMaterial,
    live: &LiveAttempt,
    active: &ActiveAttempt,
    disk: &OnDisk<'_>,
    job: &UpdateJobRecord,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<legacy_pair::VerifiedProofSummary, String> {
    #[cfg(test)]
    if let Some(harness) = test_harness
        && harness
            .release_material
            .as_ref()
            .is_some_and(|m| m.skip_sigstore)
    {
        let verified = legacy_pair::verify_after_sigstore_for_platform_for_test(
            platform,
            expected_target_version,
            &material.source_manifest_bytes,
            &material.target_manifest_bytes,
            &material.qualification_bytes,
            Some(live),
            Some(active),
            disk,
            job,
        )
        .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
        return Ok(verified.summary());
    }
    let _ = test_harness;

    let verified = legacy_pair::verify_claimed_for_platform(
        platform,
        expected_target_version,
        Envelope {
            bytes: &material.source_manifest_bytes,
            manifest_attestation: &material.source_manifest_attestation,
            binary_attestation: &material.source_binary_attestation,
        },
        Envelope {
            bytes: &material.target_manifest_bytes,
            manifest_attestation: &material.target_manifest_attestation,
            binary_attestation: &material.target_binary_attestation,
        },
        &material.qualification_bytes,
        Some(live),
        Some(active),
        disk,
        job,
    )
    .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
    Ok(verified.summary())
}

fn install_immutable_target_generation(
    config_path: &Path,
    target_generation: &str,
    staged_file: &File,
    expected_target_sha256: &str,
) -> Result<(), String> {
    let generations_dir = config_path.join("runtime/generations");
    ensure_real_dir(&generations_dir)?;
    let target_gen_dir = generations_dir.join(target_generation);
    service_manager::ensure_secure_dir(&target_gen_dir)?;
    service_manager::sync_dir(&generations_dir)?;
    let target_bin = target_gen_dir.join("herdr-mcp");
    match fs::symlink_metadata(&target_bin) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("target generation binary is not a regular file".to_owned());
            }
            if (meta.mode() & 0o100) == 0 {
                return Err("target generation binary is not executable".to_owned());
            }
            let existing = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&target_bin)
                .map_err(|error| {
                    format!("cannot open existing target generation binary: {error}")
                })?;
            verify_open_file_sha256(&existing, expected_target_sha256)?;
            existing
                .sync_all()
                .map_err(|error| format!("cannot sync target generation binary: {error}"))?;
            service_manager::sync_dir(&target_gen_dir)?;
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect target generation binary {}: {error}",
                target_bin.display()
            ));
        }
    }
    let staged_bytes = verify_open_file_sha256(staged_file, expected_target_sha256)?;
    service_manager::atomic_write_fsynced_with_parent_sync(
        &target_bin,
        &staged_bytes,
        0o700,
        || {},
        service_manager::sync_dir,
    )?;
    let written = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target_bin)
        .map_err(|error| format!("cannot re-open target generation binary: {error}"))?;
    verify_open_file_sha256(&written, expected_target_sha256)?;
    Ok(())
}

fn record_sync(
    _test_harness: Option<&DeclaredBridgeTestContext>,
    _event: &'static str,
    _path: &Path,
) {
    #[cfg(test)]
    if let Some(harness) = _test_harness {
        harness.record_sync(_event, _path);
    }
}

fn commit_program_choice(
    pinned: &PinnedLocalSplitState,
    target_generation: &str,
    journal_path: &Path,
    claimed_journal: &BridgeProgramTxJournal,
    allow_already_applied: bool,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<BridgeProgramTxJournal, String> {
    let runtime_dir = pinned.config_path.join("runtime");
    let current_link = runtime_dir.join("current");
    let source_rel = PathBuf::from("generations").join(&claimed_journal.source_generation);
    let target_rel = PathBuf::from("generations").join(target_generation);
    let existing_meta = fs::symlink_metadata(&current_link)
        .map_err(|error| format!("cannot inspect runtime/current: {error}"))?;
    if !existing_meta.file_type().is_symlink() {
        return Err("runtime/current is not a symlink".to_owned());
    }
    let observed_current = fs::read_link(&current_link)
        .map_err(|error| format!("cannot read runtime/current: {error}"))?;
    if observed_current == source_rel {
        let temp_link = runtime_dir.join(format!(
            ".current-bridge-{}-{}",
            std::process::id(),
            super::now_ms_i64()
        ));
        if temp_link.exists() {
            return Err("temporary runtime/current link already exists".to_owned());
        }
        symlink(&target_rel, &temp_link)
            .map_err(|error| format!("cannot create target runtime/current symlink: {error}"))?;
        if let Err(error) = fs::rename(&temp_link, &current_link) {
            let _ = fs::remove_file(&temp_link);
            return Err(format!("cannot switch runtime/current symlink: {error}"));
        }
        #[cfg(test)]
        if let Some(harness) = test_harness
            && harness.exit_after_current_rename_before_dir_sync()
        {
            std::process::exit(78);
        }
        service_manager::sync_dir(&runtime_dir)?;
        record_sync(test_harness, "sync_runtime_dir", &runtime_dir);
    } else if allow_already_applied && observed_current == target_rel {
        service_manager::sync_dir(&runtime_dir)?;
        record_sync(test_harness, "sync_runtime_dir", &runtime_dir);
    } else {
        return Err("runtime/current target does not match journal expected source".to_owned());
    }

    #[cfg(test)]
    if let Some(harness) = test_harness {
        if harness.exit_after_current_before_plist() {
            std::process::exit(77);
        }
        if harness.tamper_plist_before_replace() {
            let _ = fs::write(&pinned.plist_path, b"tampered-unexpected-plist");
        }
    }

    let (observed_plist_file, observed_plist_bytes) =
        open_and_read_bounded_regular_file(&pinned.plist_path, PLIST_MAX_BYTES, "split plist")?;
    let observed_plist_sha256 = sha256_bytes(&observed_plist_bytes);
    if observed_plist_sha256 == claimed_journal.source_plist_sha256 {
        if sha256_bytes(&pinned.target_plist_bytes) != claimed_journal.target_plist_sha256 {
            return Err("target split plist digest mismatch".to_owned());
        }
        service_manager::atomic_write_fsynced_with_parent_sync(
            &pinned.plist_path,
            &pinned.target_plist_bytes,
            0o600,
            || {
                #[cfg(test)]
                if let Some(harness) = test_harness
                    && harness.exit_after_plist_rename_before_dir_sync()
                {
                    std::process::exit(79);
                }
            },
            |parent| {
                service_manager::sync_dir(parent)?;
                record_sync(test_harness, "sync_plist_dir", parent);
                Ok(())
            },
        )?;
    } else if allow_already_applied && observed_plist_sha256 == claimed_journal.target_plist_sha256
    {
        observed_plist_file.sync_all().map_err(|error| {
            format!(
                "cannot sync split plist {}: {error}",
                pinned.plist_path.display()
            )
        })?;
        record_sync(test_harness, "sync_plist_file", &pinned.plist_path);
        let plist_parent = pinned
            .plist_path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", pinned.plist_path.display()))?;
        service_manager::sync_dir(plist_parent)?;
        record_sync(test_harness, "sync_plist_dir", plist_parent);
    } else {
        return Err("split plist digest does not match journal expected source".to_owned());
    }

    if fs::read_link(&current_link)
        .map_err(|error| format!("cannot re-read runtime/current: {error}"))?
        != target_rel
    {
        return Err("runtime/current verification failed after switch".to_owned());
    }
    let final_plist_bytes = read_bounded_regular_file(
        &pinned.plist_path,
        PLIST_MAX_BYTES,
        "split plist after switch",
    )?;
    if sha256_bytes(&final_plist_bytes) != claimed_journal.target_plist_sha256 {
        return Err("split plist verification failed after switch".to_owned());
    }

    let chosen_journal = BridgeProgramTxJournal {
        phase: BridgeTxPhase::Chosen,
        edge_complete_confirmed: false,
        business_admitted: false,
        ..claimed_journal.clone()
    };
    write_bridge_journal(journal_path, &chosen_journal)?;
    Ok(chosen_journal)
}

fn read_local_current_binary_sha256(paths: &RuntimePaths) -> Result<Option<String>, String> {
    let current = paths.config_dir.join("runtime/current");
    match fs::symlink_metadata(&current) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect runtime/current: {error}")),
    }
    let binary_path = current.join("herdr-mcp");
    let meta = match fs::symlink_metadata(&binary_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect installed binary: {error}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("installed binary is not a real file".to_owned());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&binary_path)
        .map_err(|error| format!("cannot open installed binary: {error}"))?;
    let fd_meta = file
        .metadata()
        .map_err(|error| format!("cannot stat installed binary: {error}"))?;
    if !fd_meta.is_file() || fd_meta.len() == 0 || fd_meta.len() > BINARY_MAX_BYTES {
        return Err("installed binary size is invalid".to_owned());
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|error| format!("cannot read installed binary: {error}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > BINARY_MAX_BYTES {
            return Err("installed binary exceeded size limit".to_owned());
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(format!("{:x}", hasher.finalize())))
}

type ClassificationManifestResult = (VerifiedTargetManifest, Option<(Vec<u8>, Vec<u8>)>);

fn load_classification_target_manifest(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
    target_platform: &str,
) -> Result<ClassificationManifestResult, String> {
    let expected_tag = format!("v{}", job.version);
    if let Ok(verified) = legacy_pair::load_cached_target_manifest_for_classification(
        &paths.config_dir,
        target_platform,
        &expected_tag,
        &job.asset_name,
        &job.sha256,
        None,
        super::now_unix_seconds(),
    ) {
        return Ok((verified, None));
    }

    let client = bridge_http_client()?;
    let manifest_url = Url::parse(&format!(
        "https://github.com/{}/releases/download/{expected_tag}/{RUNTIME_MANIFEST_NAME}",
        release_trust::RELEASE_REPOSITORY
    ))
    .map_err(|_| "invalid target manifest URL".to_owned())?;
    let manifest_bytes =
        fetch_bounded_once(&client, &manifest_url, MANIFEST_MAX_BYTES, "manifest")?;
    let value: serde_json::Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("target manifest invalid JSON: {error}"))?;
    let identity = release_trust::parse_manifest_identity(&value, &expected_tag)?;
    let manifest_sha256 = sha256_bytes(&manifest_bytes);
    let manifest_attestation =
        fetch_github_attestation(&client, &manifest_sha256, RUNTIME_MANIFEST_NAME, &identity)?;
    let verified = legacy_pair::authenticate_manifest_for_classification(
        &legacy_pair::ManifestEnvelope {
            manifest_name: RUNTIME_MANIFEST_NAME,
            bytes: &manifest_bytes,
            manifest_attestation: &manifest_attestation,
        },
        target_platform,
        &expected_tag,
        &job.asset_name,
        &job.sha256,
        None,
    )
    .map_err(|refusal| format!("target manifest attestation failed: {}", refusal.code()))?;
    Ok((verified, Some((manifest_bytes, manifest_attestation))))
}

fn bridge_http_client() -> Result<Client, String> {
    let github_auth = super::github_api_token().is_some();
    crate::link::proxy::apply_blocking_outbound_proxy(
        Client::builder()
            .connect_timeout(BRIDGE_FETCH_CONNECT_TIMEOUT)
            .timeout(BRIDGE_FETCH_TIMEOUT)
            .user_agent(format!("herdr-mcp-updater/{}", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= super::MAX_REDIRECTS {
                    return attempt.error("too many update redirects");
                }
                let previous = attempt.previous().last();
                if update_redirect_allowed(previous, attempt.url(), github_auth) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            })),
    )
    .build()
    .map_err(|error| format!("cannot create bridge HTTP client: {error}"))
}

fn fetch_bounded_once(
    client: &Client,
    url: &Url,
    max: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let token = super::github_api_token();
    let mut response = super::authorized_get(client, url, token.as_deref())
        .send()
        .map_err(|error| format!("{label} fetch failed: {}", super::error_kind(&error)))?;
    super::validate_response(&response)?;
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err(format!("{label} is too large"));
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() > max {
        return Err(format!("{label} is too large"));
    }
    Ok(bytes)
}

fn fetch_github_attestation(
    client: &Client,
    sha256: &str,
    artifact_name: &str,
    identity: &ReleaseIdentity,
) -> Result<Vec<u8>, String> {
    let url = release_trust::attestation_api_url(sha256)?;
    let token = super::github_api_token();
    let mut response = super::authorized_get(client, &url, token.as_deref())
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|error| {
            format!(
                "GitHub attestation lookup failed: {}",
                super::error_kind(&error)
            )
        })?;
    super::validate_response(&response)?;
    if response
        .content_length()
        .is_some_and(|length| length > ATTESTATION_MAX_BYTES as u64)
    {
        return Err("GitHub attestation response is too large".to_owned());
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(ATTESTATION_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read GitHub attestation response: {error}"))?;
    if bytes.len() > ATTESTATION_MAX_BYTES {
        return Err("GitHub attestation response is too large".to_owned());
    }
    release_trust::verify_github_attestations(&bytes, artifact_name, sha256, identity)?;
    Ok(bytes)
}

fn archive_bridge_tx_files(
    config_dir: &Path,
    job_id: &str,
    tag: Option<&str>,
) -> Result<(), String> {
    let tx_dir = config_dir.join("update/bridge-tx");
    let retired_root = tx_dir.join("retired");
    service_manager::ensure_secure_dir(&retired_root)?;
    service_manager::sync_dir(&tx_dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir_name = match tag {
        Some(tag) => format!("{job_id}-{tag}-{stamp}-{}", std::process::id()),
        None => format!("{job_id}-{stamp}-{}", std::process::id()),
    };
    let archive_dir = retired_root.join(dir_name);
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&archive_dir)
            .map_err(|error| format!("cannot create retired bridge-tx archive dir: {error}"))?;
    }
    let active_src = tx_dir.join("active.json");
    let active_dst = archive_dir.join("active.json");
    fs::rename(&active_src, &active_dst)
        .map_err(|error| format!("cannot move active bridge journal to retired: {error}"))?;
    let archived_active = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&active_dst)
        .map_err(|error| format!("cannot open retired bridge journal: {error}"))?;
    archived_active
        .sync_all()
        .map_err(|error| format!("cannot sync retired bridge journal: {error}"))?;

    let backup_name = format!("source-plist-{job_id}.bak");
    let backup_src = tx_dir.join(&backup_name);
    if let Ok(meta) = fs::symlink_metadata(&backup_src)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let backup_dst = archive_dir.join(&backup_name);
        fs::rename(&backup_src, &backup_dst)
            .map_err(|error| format!("cannot move bridge backup plist to retired: {error}"))?;
        let archived_backup = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&backup_dst)
            .map_err(|error| format!("cannot open retired bridge backup plist: {error}"))?;
        archived_backup
            .sync_all()
            .map_err(|error| format!("cannot sync retired bridge backup plist: {error}"))?;
    }

    let finalize_status_src = tx_dir.join(BRIDGE_FINALIZE_STATUS_FILE);
    if let Ok(meta) = fs::symlink_metadata(&finalize_status_src)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let finalize_status_dst = archive_dir.join(BRIDGE_FINALIZE_STATUS_FILE);
        fs::rename(&finalize_status_src, &finalize_status_dst)
            .map_err(|error| format!("cannot move bridge finalize status to retired: {error}"))?;
        let archived_status = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&finalize_status_dst)
            .map_err(|error| format!("cannot open retired bridge finalize status: {error}"))?;
        archived_status
            .sync_all()
            .map_err(|error| format!("cannot sync retired bridge finalize status: {error}"))?;
    }

    service_manager::sync_dir(&archive_dir)?;
    service_manager::sync_dir(&retired_root)?;
    service_manager::sync_dir(&tx_dir)?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct AdmittedBridgeOwnerTakeover {
    paths: RuntimePaths,
    confirmed_journal: BridgeProgramTxJournal,
    owner_lifetime: LifetimeId,
    owner_vnode: VnodeId,
}

impl AdmittedBridgeOwnerTakeover {
    pub(crate) fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub(crate) fn expected_install_identity(&self) -> (u64, u64) {
        (
            self.confirmed_journal.install_dev,
            self.confirmed_journal.install_ino,
        )
    }

    pub(crate) fn expected_store_identity(&self) -> (u64, u64) {
        (
            self.confirmed_journal.store_dev,
            self.confirmed_journal.store_ino,
        )
    }
}

fn validate_journal_invariants_for_takeover(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    expected_target_version: &str,
) -> Result<(), String> {
    validate_journal_base_invariants(paths, journal, expected_target_version)
        .map_err(|_| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    match journal.phase {
        BridgeTxPhase::Claiming | BridgeTxPhase::Claimed | BridgeTxPhase::Chosen => {
            if journal.business_admitted
                || journal.confirmed_owner_pid.is_some()
                || journal.confirmed_owner_start_sec.is_some()
                || journal.confirmed_owner_start_usec.is_some()
                || journal.confirmed_owner_vnode_dev.is_some()
                || journal.confirmed_owner_vnode_ino.is_some()
            {
                return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
            }
        }
        BridgeTxPhase::OwnerConfirmed => {
            if !journal.business_admitted
                || journal.confirmed_owner_pid.is_none_or(|pid| pid == 0)
                || journal.confirmed_owner_start_sec.is_none()
                || journal.confirmed_owner_start_usec.is_none()
                || journal.confirmed_owner_vnode_dev.is_none()
                || journal.confirmed_owner_vnode_ino.is_none()
            {
                return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
            }
        }
    }
    Ok(())
}

fn observe_owner_self(
    target_file: &File,
    hook: Option<&BridgeOwnerTestHook>,
) -> Result<ProcessObservation, String> {
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut obs = platform_observe_macos::observe_self()
        .map_err(|_| "bridge_owner_takeover_refused:self_observation_failed".to_owned())?;
    #[cfg(test)]
    if let Some(hook) = hook
        && hook.match_self_vnode_to_target
    {
        obs.text_vnode =
            platform_observe_macos::vnode_id_of_open_file(target_file).map_err(|_| {
                "bridge_owner_takeover_refused:target_binary_digest_mismatch".to_owned()
            })?;
    }
    #[cfg(not(test))]
    let _ = (target_file, hook);
    Ok(obs)
}

fn resolve_owner_takeover_label_pid(
    config_dir: &Path,
    service_label: &str,
    hook: Option<&BridgeOwnerTestHook>,
) -> Option<libc::pid_t> {
    match hook {
        Some(hook) => {
            #[cfg(test)]
            {
                *hook.launchd_pid.lock().unwrap()
            }
            #[cfg(not(test))]
            match *hook {}
        }
        None => {
            #[cfg(test)]
            {
                active_bridge_launchd_test_hook(config_dir)?
                    .inspect_job(service_label)
                    .ok()
                    .and_then(|state| state.pid)
            }
            #[cfg(not(test))]
            {
                let _ = config_dir;
                RealBridgeLaunchd
                    .inspect_job(service_label)
                    .ok()
                    .and_then(|state| state.pid)
            }
        }
    }
}

fn verify_previous_confirmed_owner_absent(
    journal: &BridgeProgramTxJournal,
    self_lifetime: LifetimeId,
) -> Result<(), String> {
    let Some(prev_pid) = journal.confirmed_owner_pid else {
        return Ok(());
    };
    let prev_sec = journal
        .confirmed_owner_start_sec
        .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    let prev_usec = journal
        .confirmed_owner_start_usec
        .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    let self_pid = std::process::id();
    if prev_pid == self_pid
        && prev_sec == self_lifetime.started.seconds
        && prev_usec == self_lifetime.started.micros
    {
        return Ok(());
    }
    let Ok(pid) = libc::pid_t::try_from(prev_pid) else {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    };
    if prev_pid == self_pid {
        // Same PID with a different start time means this process is a fresh exec after PID reuse.
        return Ok(());
    }
    match platform_observe_macos::observe_pid(pid) {
        Err(ObserveError::ProcessGone) => Ok(()),
        Ok(obs)
            if obs.lifetime.started.seconds != prev_sec
                || obs.lifetime.started.micros != prev_usec =>
        {
            Ok(())
        }
        Ok(_) | Err(_) => {
            Err("bridge_owner_takeover_refused:previous_confirmed_owner_alive".to_owned())
        }
    }
}

#[cfg(test)]
pub(super) fn prove_new_owner_live_facts_for_test(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    hook: Option<&BridgeOwnerTestHook>,
) -> Result<(LifetimeId, VnodeId), String> {
    prove_new_owner_live_facts(paths, journal, hook)
}

fn prove_new_owner_live_facts(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    hook: Option<&BridgeOwnerTestHook>,
) -> Result<(LifetimeId, VnodeId), String> {
    let home = crate::paths::home_dir()
        .ok_or_else(|| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    ensure_real_dir(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    let canonical_config = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    if canonical_config != paths.config_dir {
        return Err("bridge_owner_takeover_refused:config_identity_mismatch".to_owned());
    }
    let config_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    let install_identity = file_object_identity(&config_file)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    if install_identity.dev != journal.install_dev || install_identity.ino != journal.install_ino {
        return Err("bridge_owner_takeover_refused:config_identity_mismatch".to_owned());
    }

    // Inspect state.db via statat on the pinned config directory fd rather than
    // opening/closing a second File descriptor on state.db, which on macOS drops
    // the process's POSIX locks held by an already-open SQLite connection.
    let store_stat = rustix::fs::statat(
        &config_file,
        "state.db",
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|_| "bridge_owner_takeover_refused:store_identity_mismatch".to_owned())?;
    if rustix::fs::FileType::from_raw_mode(store_stat.st_mode) != rustix::fs::FileType::RegularFile
    {
        return Err("bridge_owner_takeover_refused:store_identity_mismatch".to_owned());
    }
    if store_stat.st_dev as u64 != journal.store_dev || store_stat.st_ino != journal.store_ino {
        return Err("bridge_owner_takeover_refused:store_identity_mismatch".to_owned());
    }

    let snap =
        service_manager::inspect_service_artifacts(&home, &paths.config_dir, &paths.instance);
    if snap.plist_error.is_some()
        || snap.current_target_error.is_some()
        || snap.service_layout != Some(ServiceLayout::SplitCandidateV1)
        || snap.label != journal.service_label
        || snap.plist_generation.as_deref() != Some(journal.target_generation.as_str())
    {
        return Err("bridge_owner_takeover_refused:service_layout_or_label_mismatch".to_owned());
    }

    let runtime_dir = paths.config_dir.join("runtime");
    let generations_dir = runtime_dir.join("generations");
    let target_gen_dir = generations_dir.join(&journal.target_generation);
    for dir in [
        runtime_dir.as_path(),
        generations_dir.as_path(),
        target_gen_dir.as_path(),
    ] {
        ensure_real_dir(dir)
            .map_err(|_| "bridge_owner_takeover_refused:current_target_mismatch".to_owned())?;
    }
    let current_link = runtime_dir.join("current");
    let current_meta = fs::symlink_metadata(&current_link)
        .map_err(|_| "bridge_owner_takeover_refused:current_target_mismatch".to_owned())?;
    if !current_meta.file_type().is_symlink() {
        return Err("bridge_owner_takeover_refused:current_target_mismatch".to_owned());
    }
    let actual_rel = fs::read_link(&current_link)
        .map_err(|_| "bridge_owner_takeover_refused:current_target_mismatch".to_owned())?;
    if actual_rel != PathBuf::from("generations").join(&journal.target_generation) {
        return Err("bridge_owner_takeover_refused:current_target_mismatch".to_owned());
    }

    let launch_agents = home.join("Library/LaunchAgents");
    for dir in [
        home.as_path(),
        &home.join("Library"),
        launch_agents.as_path(),
    ] {
        ensure_real_dir(dir)
            .map_err(|_| "bridge_owner_takeover_refused:plist_digest_mismatch".to_owned())?;
    }
    let plist_path = launch_agents.join(format!("{}.plist", snap.label));
    let plist_bytes = read_bounded_regular_file(&plist_path, PLIST_MAX_BYTES, "split plist")
        .map_err(|_| "bridge_owner_takeover_refused:plist_digest_mismatch".to_owned())?;
    if sha256_bytes(&plist_bytes) != journal.target_plist_sha256 {
        return Err("bridge_owner_takeover_refused:plist_digest_mismatch".to_owned());
    }

    let target_bin = target_gen_dir.join("herdr-mcp");
    ensure_real_regular_file(&target_bin)
        .map_err(|_| "bridge_owner_takeover_refused:target_binary_digest_mismatch".to_owned())?;
    let target_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target_bin)
        .map_err(|_| "bridge_owner_takeover_refused:target_binary_digest_mismatch".to_owned())?;
    verify_open_file_sha256(&target_file, &journal.target_sha256)
        .map_err(|_| "bridge_owner_takeover_refused:target_binary_digest_mismatch".to_owned())?;
    let target_vnode = platform_observe_macos::vnode_id_of_open_file(&target_file)
        .map_err(|_| "bridge_owner_takeover_refused:target_binary_digest_mismatch".to_owned())?;

    let self_s1 = observe_owner_self(&target_file, hook)?;
    let self_pid = std::process::id();
    if self_s1.lifetime.pid != self_pid as libc::pid_t {
        return Err("bridge_owner_takeover_refused:self_observation_failed".to_owned());
    }
    if !self_s1.text_vnode.is_same_object(target_vnode) {
        return Err("bridge_owner_takeover_refused:text_vnode_mismatch".to_owned());
    }

    let label_pid =
        resolve_owner_takeover_label_pid(&paths.config_dir, &journal.service_label, hook);
    for (old_pid_opt, old_sec_opt, old_usec_opt) in [
        (
            journal.source_owner_pid,
            journal.source_owner_start_sec,
            journal.source_owner_start_usec,
        ),
        (
            journal.handoff_observed_owner_pid,
            journal.handoff_observed_owner_start_sec,
            journal.handoff_observed_owner_start_usec,
        ),
    ]
    .into_iter()
    .chain(
        journal
            .handoff_observed_owner_pids
            .iter()
            .map(|ident| (Some(ident.pid), ident.start_sec, ident.start_usec)),
    ) {
        if let Some(old_pid) = old_pid_opt {
            if label_pid == Some(old_pid as libc::pid_t) && old_pid != self_pid {
                return Err("bridge_owner_takeover_refused:old_owner_still_holds_label".to_owned());
            }
            if old_pid == self_pid {
                let same_exec = old_sec_opt.is_none()
                    || (old_sec_opt == Some(self_s1.lifetime.started.seconds)
                        && old_usec_opt == Some(self_s1.lifetime.started.micros));
                if same_exec {
                    return Err(
                        "bridge_owner_takeover_refused:old_owner_still_holds_label".to_owned()
                    );
                }
            }
        }
    }
    if label_pid != Some(self_s1.lifetime.pid) {
        return Err("bridge_owner_takeover_refused:launchd_label_pid_mismatch".to_owned());
    }

    if journal.phase == BridgeTxPhase::OwnerConfirmed {
        verify_previous_confirmed_owner_absent(journal, self_s1.lifetime)?;
    }

    let self_s2 = observe_owner_self(&target_file, hook)?;
    if self_s2.lifetime != self_s1.lifetime || self_s2.text_vnode != self_s1.text_vnode {
        return Err("bridge_owner_takeover_refused:owner_identity_unstable".to_owned());
    }

    Ok((self_s1.lifetime, self_s1.text_vnode))
}

pub(crate) fn precheck_bridge_admission_for_link_start(dirs: &[&Path]) -> Result<(), String> {
    let mut checked = Vec::<PathBuf>::new();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let key = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if checked.iter().any(|seen| seen == &key) {
            continue;
        }
        checked.push(key);
        let journal = read_existing_bridge_journal(dir)
            .map_err(|error| format!("bridge_link_start_refused:corrupt_journal:{error}"))?;
        let Some(journal) = journal else {
            continue;
        };
        match journal.phase {
            BridgeTxPhase::Claiming => {
                if journal.business_admitted {
                    return Err("bridge_link_start_refused:conflicting_journal".to_owned());
                }
            }
            BridgeTxPhase::Claimed => {
                if journal.business_admitted {
                    return Err("bridge_link_start_refused:conflicting_journal".to_owned());
                }
                if dirs
                    .iter()
                    .any(|candidate| current_points_to_target_in(candidate, &journal))
                {
                    return Err(
                        "bridge_link_start_refused:pending_new_owner: bridge journal is switched-claimed (business_admitted=false); waiting for managed owner takeover"
                            .to_owned(),
                    );
                }
            }
            BridgeTxPhase::Chosen => {
                if journal.business_admitted {
                    return Err("bridge_link_start_refused:conflicting_journal".to_owned());
                }
                return Err(
                    "bridge_link_start_refused:pending_new_owner: bridge journal is chosen (business_admitted=false); waiting for managed owner takeover"
                        .to_owned(),
                );
            }
            BridgeTxPhase::OwnerConfirmed => {
                if !journal.business_admitted
                    || journal.confirmed_owner_pid.is_none_or(|pid| pid == 0)
                    || journal.confirmed_owner_start_sec.is_none()
                    || journal.confirmed_owner_start_usec.is_none()
                    || journal.confirmed_owner_vnode_dev.is_none()
                    || journal.confirmed_owner_vnode_ino.is_none()
                {
                    return Err("bridge_link_start_refused:conflicting_journal".to_owned());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn precheck_bridge_owner_takeover_paths(
    config_dir: &Path,
    state_dir: &Path,
) -> Result<(), String> {
    let config_journal = read_existing_bridge_journal(config_dir)
        .map_err(|error| format!("bridge_owner_takeover_refused:corrupt_journal:{error}"))?;
    let state_journal = if state_dir != config_dir {
        read_existing_bridge_journal(state_dir)
            .map_err(|error| format!("bridge_owner_takeover_refused:corrupt_journal:{error}"))?
    } else {
        None
    };
    if config_journal.is_none() && state_journal.is_none() {
        return Ok(());
    }
    if state_dir != config_dir {
        return Err("bridge_owner_takeover_refused:store_identity_mismatch".to_owned());
    }
    let paths = RuntimePaths::discover()?;
    let canonical_discovered = fs::canonicalize(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    let canonical_arg = fs::canonicalize(config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:config_identity_mismatch".to_owned())?;
    if canonical_discovered != canonical_arg {
        return Err("bridge_owner_takeover_refused:config_identity_mismatch".to_owned());
    }
    takeover_bridge_owner_before_business(&paths, state_dir).map(|_| ())
}

pub(crate) fn takeover_bridge_owner_before_business(
    paths: &RuntimePaths,
    state_dir: &Path,
) -> Result<Option<AdmittedBridgeOwnerTakeover>, String> {
    let journal = match read_existing_bridge_journal(&paths.config_dir) {
        Ok(Some(journal)) => journal,
        Ok(None) => {
            if state_dir != paths.config_dir {
                match read_existing_bridge_journal(state_dir) {
                    Ok(None) => return Ok(None),
                    Ok(Some(_)) => {
                        return Err(
                            "bridge_owner_takeover_refused:store_identity_mismatch".to_owned()
                        );
                    }
                    Err(error) => {
                        return Err(format!(
                            "bridge_owner_takeover_refused:corrupt_journal:{error}"
                        ));
                    }
                }
            }
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "bridge_owner_takeover_refused:corrupt_journal:{error}"
            ));
        }
    };

    if state_dir != paths.config_dir {
        return Err("bridge_owner_takeover_refused:store_identity_mismatch".to_owned());
    }

    #[cfg(test)]
    let hook = active_bridge_owner_test_hook(&paths.config_dir);
    #[cfg(not(test))]
    let hook: Option<Arc<BridgeOwnerTestHook>> = None;

    #[cfg(test)]
    let expected_target_version = owner_expected_target_version(hook.as_deref());
    #[cfg(not(test))]
    let expected_target_version = legacy_pair::compiled_bridge_target_version();

    let allow_named = hook.as_deref().is_some_and(|h| {
        #[cfg(test)]
        {
            h.allow_named_instance
        }
        #[cfg(not(test))]
        match *h {}
    });
    if !paths.instance.is_default() && !allow_named {
        return Err("bridge_owner_takeover_refused:unknown_instance".to_owned());
    }

    validate_journal_invariants_for_takeover(paths, &journal, expected_target_version)?;
    ensure_no_conflicting_app_tx(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:conflicting_transaction".to_owned())?;

    match journal.phase {
        BridgeTxPhase::Claiming => {
            return Err("bridge_owner_takeover_refused:program_not_chosen".to_owned());
        }
        BridgeTxPhase::Claimed => {
            if !current_points_to_target(paths, &journal) {
                return Err("bridge_owner_takeover_refused:program_not_chosen".to_owned());
            }
            if journal.claimed_worker_pid != std::process::id() {
                prove_previous_executor_gone(journal.claimed_worker_pid).map_err(|_| {
                    "bridge_owner_takeover_refused:bridge_worker_still_alive".to_owned()
                })?;
            }
        }
        BridgeTxPhase::Chosen | BridgeTxPhase::OwnerConfirmed => {
            if journal.handoff_restore_reason.is_some() {
                return Err("bridge_owner_takeover_refused:handoff_restoring".to_owned());
            }
        }
    }

    let (owner_lifetime, owner_vnode) =
        prove_new_owner_live_facts(paths, &journal, hook.as_deref())?;
    let self_pid = std::process::id();
    if journal.phase == BridgeTxPhase::OwnerConfirmed
        && journal.confirmed_owner_pid == Some(self_pid)
        && journal.confirmed_owner_start_sec == Some(owner_lifetime.started.seconds)
        && journal.confirmed_owner_start_usec == Some(owner_lifetime.started.micros)
        && journal.confirmed_owner_vnode_dev == Some(owner_vnode.device)
        && journal.confirmed_owner_vnode_ino == Some(owner_vnode.inode)
    {
        let takeover =
            admit_and_bind_bridge_owner(paths, state_dir, journal, owner_lifetime, owner_vnode)?;
        if let Err(cancel_err) = cancel_and_cleanup_handoff_recovery(
            &paths.config_dir,
            &takeover.confirmed_journal.job_id,
            None,
            false,
        ) {
            eprintln!(
                "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {}: {cancel_err}",
                takeover.confirmed_journal.job_id
            );
        }
        return Ok(Some(takeover));
    }

    let _lease = acquire_takeover_mutation_lease(&paths.config_dir)
        .map_err(|error| format!("bridge_owner_takeover_refused:lease:{error}"))?;
    ensure_no_conflicting_app_tx(&paths.config_dir)
        .map_err(|_| "bridge_owner_takeover_refused:conflicting_transaction".to_owned())?;
    let fresh_journal = read_existing_bridge_journal(&paths.config_dir)
        .map_err(|error| format!("bridge_owner_takeover_refused:corrupt_journal:{error}"))?
        .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    if fresh_journal != journal {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    }
    let (recheck_lifetime, recheck_vnode) =
        prove_new_owner_live_facts(paths, &fresh_journal, hook.as_deref())?;
    if recheck_lifetime != owner_lifetime || recheck_vnode != owner_vnode {
        return Err("bridge_owner_takeover_refused:owner_identity_unstable".to_owned());
    }

    #[cfg(test)]
    if hook
        .as_deref()
        .is_some_and(|h| h.take_crash_point(BridgeOwnerCrashPoint::BeforePersistOwnerConfirmed))
    {
        return Err("bridge_owner_takeover_refused:simulated_crash_before_persist".to_owned());
    }

    let confirmed_journal = BridgeProgramTxJournal {
        phase: BridgeTxPhase::OwnerConfirmed,
        business_admitted: true,
        confirmed_owner_pid: Some(self_pid),
        confirmed_owner_start_sec: Some(recheck_lifetime.started.seconds),
        confirmed_owner_start_usec: Some(recheck_lifetime.started.micros),
        confirmed_owner_vnode_dev: Some(recheck_vnode.device),
        confirmed_owner_vnode_ino: Some(recheck_vnode.inode),
        ..fresh_journal
    };
    let journal_path = paths.config_dir.join("update/bridge-tx/active.json");
    write_bridge_journal(&journal_path, &confirmed_journal)
        .map_err(|error| format!("bridge_owner_takeover_refused:journal_write:{error}"))?;
    let reread = read_existing_bridge_journal(&paths.config_dir).map_err(|error| {
        format!("bridge_owner_takeover_refused:journal_reread_mismatch:{error}")
    })?;
    if reread.as_ref() != Some(&confirmed_journal) {
        return Err("bridge_owner_takeover_refused:journal_reread_mismatch".to_owned());
    }

    #[cfg(test)]
    record_bridge_owner_test_step(&paths.config_dir, "owner_confirmed_persisted");

    #[cfg(test)]
    if hook
        .as_deref()
        .is_some_and(|h| h.take_crash_point(BridgeOwnerCrashPoint::AfterPersistBeforeBusinessOpen))
    {
        return Err(
            "bridge_owner_takeover_refused:simulated_crash_after_persist_before_business"
                .to_owned(),
        );
    }

    let takeover = admit_and_bind_bridge_owner(
        paths,
        state_dir,
        confirmed_journal,
        recheck_lifetime,
        recheck_vnode,
    )?;
    if let Err(cancel_err) = cancel_and_cleanup_handoff_recovery(
        &paths.config_dir,
        &takeover.confirmed_journal.job_id,
        None,
        false,
    ) {
        eprintln!(
            "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {}: {cancel_err}",
            takeover.confirmed_journal.job_id
        );
    }
    Ok(Some(takeover))
}

/// Acquire `ServiceMutationLease` for the newly started owner process, waiting
/// briefly if the exiting bridge worker is still dropping its lease right after
/// `launchctl bootstrap`.
fn acquire_takeover_mutation_lease(config_dir: &Path) -> Result<ServiceMutationLease, String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match ServiceMutationLease::acquire(config_dir) {
            Ok(lease) => return Ok(lease),
            Err(error)
                if error.contains("another service mutation is in progress")
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Every admitted takeover registers its proven business store before any
/// writer can start, whichever branch admitted it.
fn admit_and_bind_bridge_owner(
    paths: &RuntimePaths,
    state_dir: &Path,
    confirmed_journal: BridgeProgramTxJournal,
    owner_lifetime: LifetimeId,
    owner_vnode: VnodeId,
) -> Result<AdmittedBridgeOwnerTakeover, String> {
    let takeover = AdmittedBridgeOwnerTakeover {
        paths: paths.clone(),
        confirmed_journal,
        owner_lifetime,
        owner_vnode,
    };
    crate::state_store::bind_bridge_business_store(
        state_dir,
        takeover.expected_install_identity(),
        takeover.expected_store_identity(),
    )
    .map_err(|error| format!("bridge_owner_takeover_refused:store_identity_mismatch:{error}"))?;
    Ok(takeover)
}

fn verify_loopback_health_once(bound_port: u16) -> Result<(), String> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bound_port);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stream = loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() < deadline => {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                ) {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                return Err(format!(
                    "cannot connect to local /health on {addr}: {error}"
                ));
            }
            Err(error) => {
                return Err(format!(
                    "cannot connect to local /health on {addr}: {error}"
                ));
            }
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .map_err(|error| format!("cannot write /health probe: {error}"))?;
    let mut raw = Vec::new();
    stream
        .take(32 * 1024)
        .read_to_end(&mut raw)
        .map_err(|error| format!("cannot read /health probe response: {error}"))?;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from local /health".to_owned())?;
    let headers = String::from_utf8_lossy(&raw[..split]);
    let status_line = headers.lines().next().unwrap_or("");
    if !status_line.starts_with("HTTP/1.1 200") && !status_line.starts_with("HTTP/1.0 200") {
        return Err(format!("local /health returned {status_line}"));
    }
    let body: serde_json::Value = serde_json::from_slice(&raw[split + 4..])
        .map_err(|error| format!("invalid /health JSON payload: {error}"))?;
    if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err("local /health payload did not report ok=true".to_owned());
    }
    Ok(())
}

fn verify_business_store_rw(
    state_store: &Arc<Mutex<StateStore>>,
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
) -> Result<(), String> {
    let mut store = state_store
        .lock()
        .map_err(|_| "business state store mutex poisoned".to_owned())?;
    let schema = store.schema_version()?;
    if schema != crate::state_store::SCHEMA_VERSION {
        return Err(format!(
            "business state schema {schema} does not match expected {}",
            crate::state_store::SCHEMA_VERSION
        ));
    }
    let target_runtime_path = paths
        .config_dir
        .join("runtime")
        .join("generations")
        .join(&journal.target_generation)
        .join("herdr-mcp");
    let transition = GenerationTransitionRecord {
        timestamp_ms: super::now_ms_i64(),
        previous_generation: Some(journal.source_generation.clone()),
        new_generation: Some(journal.target_generation.clone()),
        previous_source_commit: None,
        new_source_commit: crate::runtime_meta::compiled_source_commit().map(str::to_owned),
        trigger: format!("legacy_bridge_owner_takeover:{}", journal.job_id),
    };
    store.verify_and_record_bridge_generation_transition_once(
        &transition,
        &target_runtime_path.to_string_lossy(),
        &journal.target_sha256,
    )
}

const BRIDGE_FINALIZE_STATUS_FILE: &str = "finalize-status.json";
const BRIDGE_FINALIZE_RETRY_BASE: Duration = Duration::from_secs(2);
const BRIDGE_FINALIZE_RETRY_MAX: Duration = Duration::from_secs(60);
const BRIDGE_SPLIT_LINK_ONLINE_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeFinalizeStatus {
    job_id: String,
    owner_pid: u32,
    attempts: u32,
    last_error: String,
    last_attempt_at_ms: i64,
}

fn truncate_utf8_bound(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

fn record_bridge_finalize_error(config_dir: &Path, job_id: &str, error: &str) -> u32 {
    let status_path = config_dir
        .join("update/bridge-tx")
        .join(BRIDGE_FINALIZE_STATUS_FILE);
    let attempts = read_bridge_finalize_status(config_dir, job_id)
        .map_or(0, |s| s.attempts)
        .saturating_add(1);
    let record = BridgeFinalizeStatus {
        job_id: job_id.to_owned(),
        owner_pid: std::process::id(),
        attempts,
        last_error: truncate_utf8_bound(error, 512),
        last_attempt_at_ms: super::now_ms_i64(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&record) {
        let _ = service_manager::atomic_write_fsynced_with_parent_sync(
            &status_path,
            &bytes,
            0o600,
            || {},
            service_manager::sync_dir,
        );
    }
    attempts
}

fn read_bridge_finalize_status(config_dir: &Path, job_id: &str) -> Option<BridgeFinalizeStatus> {
    let status_path = config_dir
        .join("update/bridge-tx")
        .join(BRIDGE_FINALIZE_STATUS_FILE);
    let bytes =
        read_bounded_regular_file(&status_path, 16 * 1024, "bridge finalize status").ok()?;
    let record: BridgeFinalizeStatus = serde_json::from_slice(&bytes).ok()?;
    (record.job_id == job_id).then_some(record)
}

pub(crate) fn finalize_bridge_owner_takeover_for_split_candidate(
    takeover: &AdmittedBridgeOwnerTakeover,
    state_store: &Arc<Mutex<StateStore>>,
    paths: &RuntimePaths,
    config: &crate::config::Config,
    bound_port: u16,
    shutdown: &tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    finalize_bridge_owner_takeover(takeover, state_store, bound_port, shutdown, || {
        if config.link_upstream_origin().is_some() && config.edge_device_id.is_some() {
            #[cfg(test)]
            let hook = active_bridge_owner_test_hook(&paths.config_dir);
            #[cfg(test)]
            let skip_reconcile = hook.as_deref().is_some_and(|h| h.skip_split_link_reconcile);
            #[cfg(not(test))]
            let skip_reconcile = false;

            if !skip_reconcile {
                crate::link::reconcile_after_service_generation_change(paths)?;
            }

            #[cfg(test)]
            let wait_budget = hook
                .as_deref()
                .and_then(|h| h.split_link_wait_override)
                .unwrap_or(BRIDGE_SPLIT_LINK_ONLINE_WAIT);
            #[cfg(not(test))]
            let wait_budget = BRIDGE_SPLIT_LINK_ONLINE_WAIT;

            let deadline = Instant::now() + wait_budget;
            loop {
                match crate::link::telemetry::verify_link_telemetry_online(
                    &paths.config_dir,
                    super::now_ms_i64(),
                    crate::link::telemetry::LINK_ONLINE_FRESHNESS_WINDOW_MS,
                ) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        stop_if_shutdown(shutdown)?;
                        if Instant::now() >= deadline {
                            return Err(format!("split link health check failed: {error}"));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        Ok(())
    })
}

pub(crate) async fn run_bridge_owner_finalization_with_retry<F, Fut>(
    takeover: &AdmittedBridgeOwnerTakeover,
    log_prefix: &str,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    mut run_once: F,
) where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    #[cfg(test)]
    let (base_backoff, max_backoff) = active_bridge_owner_test_hook(&takeover.paths.config_dir)
        .as_deref()
        .and_then(|h| h.retry_backoff_override)
        .map_or(
            (BRIDGE_FINALIZE_RETRY_BASE, BRIDGE_FINALIZE_RETRY_MAX),
            |base| (base, base.saturating_mul(4).max(base)),
        );
    #[cfg(not(test))]
    let (base_backoff, max_backoff) = (BRIDGE_FINALIZE_RETRY_BASE, BRIDGE_FINALIZE_RETRY_MAX);

    let mut backoff = base_backoff;
    let mut attempts: u32 = 0;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        attempts = attempts.saturating_add(1);
        let prev_recorded_attempts = read_bridge_finalize_status(
            &takeover.paths.config_dir,
            &takeover.confirmed_journal.job_id,
        )
        .map_or(0, |s| s.attempts);
        match run_once(attempts).await {
            Ok(()) => break,
            Err(error) => {
                if *shutdown_rx.borrow() {
                    break;
                }
                let recorded_attempts = read_bridge_finalize_status(
                    &takeover.paths.config_dir,
                    &takeover.confirmed_journal.job_id,
                )
                .map_or(0, |s| s.attempts);
                let display_attempt = if recorded_attempts > prev_recorded_attempts {
                    recorded_attempts
                } else {
                    record_bridge_finalize_error(
                        &takeover.paths.config_dir,
                        &takeover.confirmed_journal.job_id,
                        &error,
                    )
                };
                eprintln!(
                    "[{log_prefix}] bridge owner takeover finalization incomplete (attempt {display_attempt}, retrying in {}ms): {error}",
                    backoff.as_millis()
                );
                #[cfg(test)]
                if error.contains("simulated_crash_") {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
        }
    }
}

/// Shutdown checkpoint for finalize running on a blocking thread, where task
/// abort cannot reach. Stopping here is equivalent to a crash at the same
/// point: every step before it is durable and idempotent, and the next owner
/// process resumes from the journal.
fn stop_if_shutdown(shutdown: &tokio::sync::watch::Receiver<bool>) -> Result<(), String> {
    if *shutdown.borrow() {
        return Err("bridge_owner_takeover_stopped:shutdown".to_owned());
    }
    Ok(())
}

pub(crate) fn finalize_bridge_owner_takeover(
    takeover: &AdmittedBridgeOwnerTakeover,
    state_store: &Arc<Mutex<StateStore>>,
    bound_port: u16,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    verify_link_health: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    #[cfg(test)]
    let hook = active_bridge_owner_test_hook(&takeover.paths.config_dir);
    #[cfg(test)]
    let expected_target_version = owner_expected_target_version(hook.as_deref());
    #[cfg(not(test))]
    let expected_target_version = legacy_pair::compiled_bridge_target_version();

    let result = finalize_bridge_owner_takeover_inner(
        takeover,
        state_store,
        bound_port,
        shutdown,
        verify_link_health,
        expected_target_version,
    );
    // A shutdown stop is not a finalize failure; it must not surface as last_error.
    if let Err(ref error) = result
        && !error.starts_with("bridge_owner_takeover_stopped:")
    {
        record_bridge_finalize_error(
            &takeover.paths.config_dir,
            &takeover.confirmed_journal.job_id,
            error,
        );
    }
    #[cfg(test)]
    notify_bridge_owner_finalization_done(&takeover.paths.config_dir, &result);
    result
}

fn finalize_bridge_owner_takeover_inner(
    takeover: &AdmittedBridgeOwnerTakeover,
    state_store: &Arc<Mutex<StateStore>>,
    bound_port: u16,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    verify_link_health: impl FnOnce() -> Result<(), String>,
    expected_target_version: &str,
) -> Result<(), String> {
    #[cfg(test)]
    let hook = active_bridge_owner_test_hook(&takeover.paths.config_dir);
    #[cfg(not(test))]
    let hook: Option<Arc<BridgeOwnerTestHook>> = None;

    stop_if_shutdown(shutdown)?;
    verify_business_store_rw(state_store, &takeover.paths, &takeover.confirmed_journal)?;
    verify_loopback_health_once(bound_port)?;
    #[cfg(test)]
    record_bridge_owner_test_step(&takeover.paths.config_dir, "business_rw_verified");

    #[cfg(test)]
    let link_result = match hook
        .as_deref()
        .and_then(|h| h.link_health_override.as_ref())
    {
        Some(result) => result.clone(),
        None => verify_link_health(),
    };
    #[cfg(not(test))]
    let link_result = verify_link_health();
    link_result?;
    #[cfg(test)]
    record_bridge_owner_test_step(&takeover.paths.config_dir, "link_health_verified");

    let mut working_journal = read_existing_bridge_journal(&takeover.paths.config_dir)?
        .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    if working_journal.job_id != takeover.confirmed_journal.job_id
        || working_journal.epoch != takeover.confirmed_journal.epoch
        || working_journal.edge_serial != takeover.confirmed_journal.edge_serial
        || working_journal.pair_digest != takeover.confirmed_journal.pair_digest
        || working_journal.phase != BridgeTxPhase::OwnerConfirmed
        || working_journal.confirmed_owner_pid != Some(std::process::id())
    {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    }

    if !working_journal.edge_complete_confirmed {
        stop_if_shutdown(shutdown)?;
        let cas_override = hook.as_deref().and_then(|h| {
            #[cfg(test)]
            {
                h.cas_client_override.clone()
            }
            #[cfg(not(test))]
            match *h {}
        });
        let cas_client = match cas_override {
            Some(client) => client,
            None => EdgeCasClient::from_paths(&takeover.paths)
                .map_err(|error| format!("bridge_owner_takeover_refused:{}", error.code()))?,
        };
        let cas_req = EdgeCasRequest {
            attempt_id: working_journal.job_id.clone(),
            instance: working_journal.instance.clone(),
            epoch: working_journal.epoch,
            pair_digest: working_journal.pair_digest.clone(),
        };
        cas_client
            .complete(&cas_req, working_journal.edge_serial)
            .map_err(|error| {
                format!("bridge_owner_takeover_refused:edge_complete_unconfirmed:{error}")
            })?;
        stop_if_shutdown(shutdown)?;

        let _lease = ServiceMutationLease::acquire(&takeover.paths.config_dir)
            .map_err(|error| format!("bridge_owner_takeover_refused:lease:{error}"))?;
        let current = read_existing_bridge_journal(&takeover.paths.config_dir)?
            .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
        if current != working_journal {
            return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
        }
        let updated = BridgeProgramTxJournal {
            edge_complete_confirmed: true,
            ..current
        };
        let journal_path = takeover
            .paths
            .config_dir
            .join("update/bridge-tx/active.json");
        write_bridge_journal(&journal_path, &updated)
            .map_err(|error| format!("bridge_owner_takeover_refused:journal_write:{error}"))?;
        let reread = read_existing_bridge_journal(&takeover.paths.config_dir)?;
        if reread.as_ref() != Some(&updated) {
            return Err("bridge_owner_takeover_refused:journal_reread_mismatch".to_owned());
        }
        working_journal = updated;
    }
    #[cfg(test)]
    record_bridge_owner_test_step(&takeover.paths.config_dir, "edge_complete_confirmed");

    let _lease = ServiceMutationLease::acquire(&takeover.paths.config_dir)
        .map_err(|error| format!("bridge_owner_takeover_refused:lease:{error}"))?;
    let current = read_existing_bridge_journal(&takeover.paths.config_dir)?
        .ok_or_else(|| "bridge_owner_takeover_refused:conflicting_journal".to_owned())?;
    if current != working_journal
        || current.phase != BridgeTxPhase::OwnerConfirmed
        || !current.edge_complete_confirmed
    {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    }
    let (live_lifetime, live_vnode) =
        prove_new_owner_live_facts(&takeover.paths, &current, hook.as_deref())?;
    if live_lifetime != takeover.owner_lifetime || live_vnode != takeover.owner_vnode {
        return Err("bridge_owner_takeover_refused:owner_identity_unstable".to_owned());
    }

    #[cfg(test)]
    if hook.as_deref().is_some_and(|h| {
        h.take_crash_point(BridgeOwnerCrashPoint::AfterBusinessOpenBeforeFinishInstall)
    }) {
        return Err("bridge_owner_takeover_refused:simulated_crash_before_finish".to_owned());
    }

    let Some(bridge_version) = legacy_pair::admitted_bridge_target_version(expected_target_version)
    else {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    };
    let target_platform = super::current_target()
        .map_err(|_| "bridge_owner_takeover_refused:incompatible".to_owned())?;
    let mut store = UpdateStore::open(&takeover.paths)
        .map_err(|error| format!("bridge_owner_takeover_refused:job_store:{error}"))?;
    let job = store
        .update_job(&current.job_id)
        .map_err(|error| format!("bridge_owner_takeover_refused:job_store:{error}"))?
        .ok_or_else(|| "bridge_owner_takeover_refused:claimed_job_missing".to_owned())?;
    if job.job_id != current.job_id
        || job.version != bridge_version
        || journal_effective_target_version(&current) != bridge_version
        || job.target != target_platform
        || job.sha256 != current.target_sha256
        || current
            .target_asset_name
            .as_deref()
            .is_some_and(|asset| job.asset_name != asset)
        || u64::try_from(job.created_at).ok() != Some(current.epoch)
        || job.state_schema_source != crate::state_store::SCHEMA_VERSION
        || job.state_schema_target != crate::state_store::SCHEMA_VERSION
    {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    }
    let expected_claim =
        bridge_claim_detail_marker(current.epoch, current.edge_serial, &current.pair_digest);
    let expected_chosen_confirmed = bridge_chosen_detail_marker(&current, "confirmed");
    let expected_chosen_unconfirmed = bridge_chosen_detail_marker(&current, "unconfirmed");
    let expected_wait_retry_confirmed =
        bridge_chosen_wait_retry_detail_marker(&current, "confirmed");
    let expected_wait_retry_unconfirmed =
        bridge_chosen_wait_retry_detail_marker(&current, "unconfirmed");
    let job_eligible = job.state == "succeeded"
        || (matches!(
            job.state.as_str(),
            "program_chosen_pending_new_owner" | "installing"
        ) && (job.detail.as_deref() == Some(expected_chosen_confirmed.as_str())
            || job.detail.as_deref() == Some(expected_chosen_unconfirmed.as_str())
            || job.detail.as_deref() == Some(expected_wait_retry_confirmed.as_str())
            || job.detail.as_deref() == Some(expected_wait_retry_unconfirmed.as_str())))
        || (job.state == "queued"
            && job.detail.as_deref() == Some(expected_claim.as_str())
            && job.worker_pid == Some(current.claimed_worker_pid))
        || (job.state == "failed"
            && job.detail.as_deref() == Some(STOCK_DEAD_WORKER_RECOVERY_DETAIL)
            && job.worker_pid == Some(current.claimed_worker_pid));
    if !job_eligible {
        return Err("bridge_owner_takeover_refused:conflicting_journal".to_owned());
    }

    let detail = format!(
        "legacy bridge owner confirmed (pid={}); business store rw, listener /health, Link health, and Edge CAS completion verified",
        std::process::id()
    );
    stop_if_shutdown(shutdown)?;
    let outcome = store
        .finish_bridge_install_if_unchanged(&job, &detail, super::now_ms_i64(), || {
            Ok(
                read_existing_bridge_journal(&takeover.paths.config_dir)?.as_ref()
                    == Some(&current),
            )
        })
        .map_err(|error| format!("bridge_owner_takeover_refused:job_store:{error}"))?;
    if outcome == FinishBridgeInstallOutcome::Conflict {
        return Err("bridge_owner_takeover_refused:job_changed_under_lock".to_owned());
    }
    drop(store);
    super::cleanup_staging(&takeover.paths, Path::new(&job.binary_path), &job.job_id);

    #[cfg(test)]
    record_bridge_owner_test_step(&takeover.paths.config_dir, "finish_install_succeeded");

    #[cfg(test)]
    if hook
        .as_deref()
        .is_some_and(|h| h.take_crash_point(BridgeOwnerCrashPoint::AfterFinishBeforeRetire))
    {
        return Err(
            "bridge_owner_takeover_refused:simulated_crash_after_finish_before_retire".to_owned(),
        );
    }

    stop_if_shutdown(shutdown)?;
    archive_bridge_tx_files(
        &takeover.paths.config_dir,
        &current.job_id,
        Some("owner-confirmed"),
    )
    .map_err(|error| format!("bridge_owner_takeover_refused:journal_retire:{error}"))?;
    if let Err(cancel_err) = cancel_and_cleanup_handoff_recovery(
        &takeover.paths.config_dir,
        &current.job_id,
        None,
        false,
    ) {
        eprintln!(
            "[herdr-mcp update] handoff recovery cleanup deferred after cancel error for {}: {cancel_err}",
            current.job_id
        );
    }

    #[cfg(test)]
    record_bridge_owner_test_step(&takeover.paths.config_dir, "journal_retired");

    Ok(())
}

pub(crate) fn bridge_takeover_status_view(paths: &RuntimePaths) -> Option<serde_json::Value> {
    match read_existing_bridge_journal(&paths.config_dir) {
        Ok(None) => None,
        Ok(Some(journal)) => {
            let finalize_status = read_bridge_finalize_status(&paths.config_dir, &journal.job_id);
            Some(json!({
                "active": true,
                "job_id": journal.job_id,
                "phase": journal.phase,
                "business_admitted": journal.business_admitted,
                "edge_complete_confirmed": journal.edge_complete_confirmed,
                "target_generation": journal.target_generation,
                "service_label": journal.service_label,
                "source_owner_pid": journal.source_owner_pid,
                "confirmed_owner_pid": journal.confirmed_owner_pid,
                "finish_pending": true,
                "last_error": finalize_status.as_ref().map(|s| s.last_error.as_str()),
                "finalize_attempts": finalize_status.as_ref().map(|s| s.attempts),
                "last_attempt_at_ms": finalize_status.as_ref().map(|s| s.last_attempt_at_ms),
            }))
        }
        Err(error) => Some(json!({
            "active": true,
            "corrupt": true,
            "error": error,
        })),
    }
}

fn write_bridge_pending_json(id: &str, grant_completion: &str) -> Result<(), String> {
    let payload = json!({
        "job": id,
        "state": "program_chosen_pending_new_owner",
        "business_admitted": false,
        "edge_cas_completion": grant_completion
    });
    #[cfg(test)]
    if let Some(result) = super::try_capture_json_output_for_test(&payload) {
        return result;
    }
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &payload)
        .map_err(|error| format!("cannot encode bridge worker result: {error}"))?;
    stdout
        .write_all(b"\n")
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("cannot write bridge worker result: {error}"))
}

#[cfg(not(test))]
enum DeclaredBridgeTestContext {}

#[cfg(not(test))]
enum BridgeOwnerTestHook {}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeOwnerCrashPoint {
    BeforePersistOwnerConfirmed,
    AfterPersistBeforeBusinessOpen,
    AfterBusinessOpenBeforeFinishInstall,
    AfterFinishBeforeRetire,
}

/// Test builds may pin the owner's target version through the hook; without a
/// hook or without a pinned version they use the same compiled version as
/// production.
#[cfg(test)]
pub(crate) fn owner_expected_target_version(hook: Option<&BridgeOwnerTestHook>) -> &str {
    hook.and_then(|h| h.target_version.as_deref())
        .unwrap_or(legacy_pair::compiled_bridge_target_version())
}

#[cfg(test)]
pub(crate) struct BridgeOwnerTestHook {
    pub(crate) allow_named_instance: bool,
    pub(crate) target_version: Option<String>,
    pub(crate) launchd_pid: Arc<Mutex<Option<libc::pid_t>>>,
    pub(crate) match_self_vnode_to_target: bool,
    pub(crate) cas_client_override: Option<EdgeCasClient>,
    pub(crate) link_health_override: Option<Result<(), String>>,
    pub(crate) skip_split_link_reconcile: bool,
    pub(crate) split_link_wait_override: Option<Duration>,
    pub(crate) retry_backoff_override: Option<Duration>,
    pub(crate) before_state_store_open_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(crate) before_exec_store_open_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(crate) crash_point: Mutex<Option<BridgeOwnerCrashPoint>>,
    pub(crate) steps: Arc<Mutex<Vec<String>>>,
    pub(crate) finalization_done_tx: Mutex<Option<std::sync::mpsc::Sender<Result<(), String>>>>,
}

#[cfg(test)]
impl BridgeOwnerTestHook {
    fn take_crash_point(&self, expected: BridgeOwnerCrashPoint) -> bool {
        let mut guard = self.crash_point.lock().unwrap();
        if *guard == Some(expected) {
            *guard = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
fn bridge_owner_test_hooks()
-> &'static Mutex<std::collections::HashMap<PathBuf, Arc<BridgeOwnerTestHook>>> {
    static HOOKS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, Arc<BridgeOwnerTestHook>>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn active_bridge_owner_test_hook(config_dir: &Path) -> Option<Arc<BridgeOwnerTestHook>> {
    let key = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    bridge_owner_test_hooks().lock().unwrap().get(&key).cloned()
}

#[cfg(test)]
pub(crate) fn record_bridge_owner_test_step(config_dir: &Path, step: &str) {
    if let Some(hook) = active_bridge_owner_test_hook(config_dir) {
        hook.steps.lock().unwrap().push(step.to_owned());
        let pending = match step {
            "before_state_store_open" => hook.before_state_store_open_hook.lock().unwrap().take(),
            "before_exec_store_open" => hook.before_exec_store_open_hook.lock().unwrap().take(),
            _ => None,
        };
        if let Some(cb) = pending {
            cb();
        }
    }
}

#[cfg(test)]
pub(crate) fn has_bridge_owner_link_health_override(config_dir: &Path) -> bool {
    active_bridge_owner_test_hook(config_dir)
        .is_some_and(|hook| hook.link_health_override.is_some())
}

#[cfg(test)]
fn notify_bridge_owner_finalization_done(config_dir: &Path, result: &Result<(), String>) {
    if let Some(hook) = active_bridge_owner_test_hook(config_dir)
        && let Some(tx) = hook.finalization_done_tx.lock().unwrap().as_ref().cloned()
    {
        let _ = tx.send(result.clone());
    }
}

#[cfg(test)]
pub(crate) struct BridgeOwnerTestHookGuard {
    key: PathBuf,
}

#[cfg(test)]
impl Drop for BridgeOwnerTestHookGuard {
    fn drop(&mut self) {
        bridge_owner_test_hooks().lock().unwrap().remove(&self.key);
    }
}

#[cfg(test)]
pub(crate) fn install_bridge_owner_test_hook(
    config_dir: &Path,
    hook: Arc<BridgeOwnerTestHook>,
) -> BridgeOwnerTestHookGuard {
    let key = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    bridge_owner_test_hooks()
        .lock()
        .unwrap()
        .insert(key.clone(), hook);
    BridgeOwnerTestHookGuard { key }
}

#[cfg(test)]
fn bridge_launchd_test_hooks()
-> &'static Mutex<std::collections::HashMap<PathBuf, Arc<dyn BridgeLaunchdOps>>> {
    static HOOKS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, Arc<dyn BridgeLaunchdOps>>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn active_bridge_launchd_test_hook(config_dir: &Path) -> Option<Arc<dyn BridgeLaunchdOps>> {
    let key = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    bridge_launchd_test_hooks()
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
}

#[cfg(test)]
pub(super) struct BridgeLaunchdTestHookGuard {
    key: PathBuf,
}

#[cfg(test)]
impl Drop for BridgeLaunchdTestHookGuard {
    fn drop(&mut self) {
        bridge_launchd_test_hooks()
            .lock()
            .unwrap()
            .remove(&self.key);
    }
}

#[cfg(test)]
pub(super) fn install_bridge_launchd_test_hook(
    config_dir: &Path,
    ops: Arc<dyn BridgeLaunchdOps>,
) -> BridgeLaunchdTestHookGuard {
    let key = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    bridge_launchd_test_hooks()
        .lock()
        .unwrap()
        .insert(key.clone(), ops);
    BridgeLaunchdTestHookGuard { key }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BridgeCrashPoint {
    AfterConsumeBeforeLease,
    ExitAfterClaimBeforeClaimedJournal,
    AfterJournalBeforeChoose,
    ExitAfterRecoveryScheduledBeforeChoose,
    ExitAfterCurrentRenameBeforeDirSync,
    ExitAfterCurrentBeforePlist,
    ExitAfterPlistRenameBeforeDirSync,
    ExitAfterChosenBeforeEdgeComplete,
    ExitAfterChosenConfirmedBeforeRowReconcile,
    ExitAfterRowReconcileBeforeHandoff,
    ExitAfterBootoutBeforeBootstrap,
    TamperPlistBeforeReplace,
    FailRestoreJobRowUpdate,
    FailAfterRestoreJobRowBeforeArchive,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestReleaseMaterial {
    pub(super) source_manifest_bytes: Vec<u8>,
    pub(super) source_manifest_attestation: Vec<u8>,
    pub(super) source_binary_attestation: Vec<u8>,
    pub(super) target_manifest_bytes: Vec<u8>,
    pub(super) target_manifest_attestation: Vec<u8>,
    pub(super) target_binary_attestation: Vec<u8>,
    pub(super) qualification_bytes: Vec<u8>,
    pub(super) skip_sigstore: bool,
}

#[cfg(test)]
pub(super) type AfterNoJournalHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
pub(super) type SyncEventLog = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, PathBuf)>>>;

#[cfg(test)]
#[derive(Clone)]
pub(super) struct DeclaredBridgeTestContext {
    pub(super) target_version: String,
    pub(super) target_manifest: VerifiedTargetManifest,
    pub(super) owner_pid: Option<libc::pid_t>,
    pub(super) owner_pid_under_lease: Option<Option<libc::pid_t>>,
    pub(super) allow_named_instance: bool,
    pub(super) worker_vnode_from_staged: bool,
    pub(super) release_material: Option<TestReleaseMaterial>,
    pub(super) cas_client_override: Option<EdgeCasClient>,
    pub(super) crash_point: Option<BridgeCrashPoint>,
    pub(super) step_trace: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    pub(super) after_no_journal_hook: Option<AfterNoJournalHook>,
    pub(super) sync_events: Option<SyncEventLog>,
    pub(super) launchd_override: Option<Arc<dyn BridgeLaunchdOps>>,
}

#[cfg(test)]
impl DeclaredBridgeTestContext {
    fn record_step(&self, step: &'static str) {
        self.step_trace.lock().unwrap().push(step);
    }

    fn record_sync(&self, event: &'static str, path: &Path) {
        if let Some(sync_events) = &self.sync_events {
            sync_events
                .lock()
                .unwrap()
                .push((event, path.to_path_buf()));
        }
    }

    fn crash_after_consume_before_lease(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::AfterConsumeBeforeLease)
    }

    fn exit_after_claim_before_claimed_journal(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterClaimBeforeClaimedJournal)
    }

    fn crash_after_journal_before_choose(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::AfterJournalBeforeChoose)
    }

    fn exit_after_recovery_scheduled_before_choose(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterRecoveryScheduledBeforeChoose)
    }

    fn exit_after_current_rename_before_dir_sync(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterCurrentRenameBeforeDirSync)
    }

    fn exit_after_current_before_plist(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterCurrentBeforePlist)
    }

    fn exit_after_plist_rename_before_dir_sync(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterPlistRenameBeforeDirSync)
    }

    fn exit_after_chosen_before_edge_complete(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterChosenBeforeEdgeComplete)
    }

    fn exit_after_chosen_confirmed_before_row_reconcile(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterChosenConfirmedBeforeRowReconcile)
    }

    fn exit_after_row_reconcile_before_handoff(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterRowReconcileBeforeHandoff)
    }

    fn exit_after_bootout_before_bootstrap(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterBootoutBeforeBootstrap)
    }

    fn tamper_plist_before_replace(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::TamperPlistBeforeReplace)
    }

    fn fail_restore_job_row_update(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::FailRestoreJobRowUpdate)
    }

    fn fail_after_restore_job_row_before_archive(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::FailAfterRestoreJobRowBeforeArchive)
    }
}

#[cfg(test)]
pub(super) fn route(
    paths: &RuntimePaths,
    id: &str,
    source: Option<&dyn ProofSource>,
) -> Option<Result<ExitCode, String>> {
    let source = source?;
    if source.claimed_job() != id {
        return None;
    }
    Some((|| {
        let job = UpdateStore::read_existing_job(paths, id)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
            .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
        let verified = source
            .verify(paths, &job)
            .map_err(|refusal| format!("legacy_bridge_refused:{}", refusal.code()))?;
        let transaction = source
            .consume(&verified)
            .map_err(|error| format!("legacy_bridge_refused:consume:{error}"))?;
        match transaction.choose() {
            Ok(Choice::DurablePendingOwner) => {
                // Report the real state: an unconfirmed completion does not close the Edge grant.
                let grant_completion = match transaction.complete() {
                    Ok(()) => "confirmed",
                    Err(error) => {
                        eprintln!(
                            "[herdr-mcp update] bridge program selection persisted, but Edge CAS completion was not confirmed: {error}"
                        );
                        "unconfirmed"
                    }
                };
                write_bridge_pending_json(id, grant_completion)?;
                // Distinct non-zero exit: program selection persisted, business remains unadmitted
                // until the new owner takes over and passes live health.
                Ok(ExitCode::from(75))
            }
            Ok(Choice::ProvenNotChosen) => {
                transaction.restore_program_selection()?;
                Err("legacy_bridge_refused:not_chosen_program_restored".to_owned())
            }
            Err(error) => {
                // Unknown commit/owner state must never rewind program selection or business data.
                Err(format!("legacy_bridge_refused:uncertain_commit:{error}"))
            }
        }
    })())
}

#[cfg(test)]
enum LabHook {
    ProofSource(std::rc::Rc<dyn ProofSource>),
    VerifiedTargetManifest {
        manifest: Box<VerifiedTargetManifest>,
        target_version: String,
    },
    DeclaredBridge(Box<DeclaredBridgeTestContext>),
    TargetVersion(String),
}

#[cfg(test)]
thread_local! {
    static LAB: std::cell::RefCell<Option<LabHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn active_lab_target_version() -> Option<String> {
    LAB.with(|slot| match &*slot.borrow() {
        Some(LabHook::VerifiedTargetManifest { target_version, .. }) => {
            Some(target_version.clone())
        }
        Some(LabHook::DeclaredBridge(ctx)) => Some(ctx.target_version.clone()),
        Some(LabHook::TargetVersion(version)) => Some(version.clone()),
        Some(LabHook::ProofSource(_)) | None => None,
    })
}

#[cfg(test)]
fn with_lab_hook<T>(hook: LabHook, run: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            LAB.with(|slot| {
                slot.take();
            });
        }
    }
    LAB.with(|slot| {
        assert!(slot.replace(Some(hook)).is_none());
    });
    let _clear = Clear;
    run()
}

#[cfg(test)]
pub(super) fn with_lab<T>(p: std::rc::Rc<dyn ProofSource>, run: impl FnOnce() -> T) -> T {
    with_lab_hook(LabHook::ProofSource(p), run)
}

#[cfg(test)]
pub(super) fn with_verified_target_manifest<T>(
    manifest: VerifiedTargetManifest,
    target_version: &str,
    run: impl FnOnce() -> T,
) -> T {
    with_lab_hook(
        LabHook::VerifiedTargetManifest {
            manifest: Box::new(manifest),
            target_version: target_version.to_owned(),
        },
        run,
    )
}

#[cfg(test)]
pub(super) fn with_bridge_target_version<T>(target_version: &str, run: impl FnOnce() -> T) -> T {
    with_lab_hook(LabHook::TargetVersion(target_version.to_owned()), run)
}

#[cfg(test)]
pub(super) fn with_declared_bridge_context<T>(
    ctx: DeclaredBridgeTestContext,
    run: impl FnOnce() -> T,
) -> T {
    with_lab_hook(LabHook::DeclaredBridge(Box::new(ctx)), run)
}

#[cfg(test)]
fn evaluate_lab_pre_mutation(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
) -> Option<PreMutationDecision> {
    enum LabOutcome {
        Proof(std::rc::Rc<dyn ProofSource>),
        Manifest {
            manifest: Box<VerifiedTargetManifest>,
            target_version: String,
        },
        Bridge(Box<DeclaredBridgeTestContext>),
    }
    let hook = LAB.with(|slot| match &*slot.borrow() {
        Some(LabHook::ProofSource(source)) => Some(LabOutcome::Proof(std::rc::Rc::clone(source))),
        Some(LabHook::VerifiedTargetManifest {
            manifest,
            target_version,
        }) => Some(LabOutcome::Manifest {
            manifest: manifest.clone(),
            target_version: target_version.clone(),
        }),
        Some(LabHook::DeclaredBridge(ctx)) => Some(LabOutcome::Bridge(ctx.clone())),
        Some(LabHook::TargetVersion(_)) | None => None,
    })?;
    match hook {
        LabOutcome::Proof(source) => {
            route(paths, job_id, Some(&*source)).map(PreMutationDecision::Handled)
        }
        LabOutcome::Manifest {
            manifest,
            target_version,
        } => {
            if let Some(decision) = try_handle_existing_bridge_journal(
                paths,
                job_id,
                snapshot,
                None,
                true,
                &target_version,
            ) {
                return Some(decision);
            }
            let snapshot = snapshot?;
            let Ok(local_source_sha256) = read_local_current_binary_sha256(paths) else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            let Ok(target_platform) = super::current_target() else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            Some(evaluate_verified_manifest(
                paths,
                snapshot,
                *manifest,
                None,
                target_platform,
                local_source_sha256,
                None,
                &target_version,
            ))
        }
        LabOutcome::Bridge(ctx) => {
            if let Some(decision) = try_handle_existing_bridge_journal(
                paths,
                job_id,
                snapshot,
                Some(&ctx),
                true,
                &ctx.target_version,
            ) {
                return Some(decision);
            }
            if let Some(hook) = &ctx.after_no_journal_hook {
                hook();
            }
            let snapshot = snapshot?;
            let Ok(local_source_sha256) = read_local_current_binary_sha256(paths) else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            let Ok(target_platform) = super::current_target() else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            let target_version = ctx.target_version.clone();
            Some(evaluate_verified_manifest(
                paths,
                snapshot,
                ctx.target_manifest.clone(),
                None,
                target_platform,
                local_source_sha256,
                Some(&ctx),
                &target_version,
            ))
        }
    }
}

#[cfg(test)]
mod target_version_tests {
    use super::*;

    #[test]
    fn legacy_worker_runtime_target_version_without_lab_hook_is_compiled_version() {
        assert_eq!(
            active_target_version_for_runtime(),
            legacy_pair::compiled_bridge_target_version()
        );
    }
}
