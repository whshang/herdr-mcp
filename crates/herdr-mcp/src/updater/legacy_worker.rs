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
    platform_observe_macos::{self, ObserveError, ProcessObservation},
    release_trust::{self, ReleaseIdentity},
    service_manager::{self, ServiceLayout, ServiceMutationLease},
    updater_store::{
        BRIDGE_CLAIM_DETAIL_PREFIX, FileObjectIdentity, UpdateJobRecord, UpdateJobSnapshot,
        UpdateStore,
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
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use url::Url;

const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const PLIST_MAX_BYTES: usize = 256 * 1024;
const JOURNAL_MAX_BYTES: usize = 64 * 1024;
const RUNTIME_MANIFEST_NAME: &str = "runtime-manifest.json";
const BRIDGE_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const BRIDGE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(3);
const LAUNCHCTL_MAX_BYTES: usize = 64 * 1024;
const STOCK_DEAD_WORKER_RECOVERY_DETAIL: &str = "previous update worker is no longer running";
const BRIDGE_CHOSEN_DETAIL_PREFIX: &str = "legacy_bridge_chosen:";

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
    },
    UnverifiedManifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BridgeTxPhase {
    Claiming,
    Claimed,
    Chosen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BridgeProgramTxJournal {
    schema_version: u64,
    job_id: String,
    instance: String,
    epoch: u64,
    edge_serial: u64,
    pair_digest: String,
    source_sha256: String,
    target_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_asset_name: Option<String>,
    source_generation: String,
    target_generation: String,
    install_dev: u64,
    install_ino: u64,
    store_dev: u64,
    store_ino: u64,
    service_label: String,
    source_plist_sha256: String,
    target_plist_sha256: String,
    claimed_worker_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_worker_pid: Option<u32>,
    phase: BridgeTxPhase,
    #[serde(default)]
    edge_complete_confirmed: bool,
    business_admitted: bool,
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

    if let Some(decision) = try_handle_existing_bridge_journal(paths, job_id, snapshot, None, true)
    {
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
    )
}

pub(super) fn has_bridge_journal_or_corrupt(paths: &RuntimePaths) -> bool {
    !matches!(read_existing_bridge_journal(&paths.config_dir), Ok(None))
}

pub(super) fn handoff_existing_bridge_journal_for_active_recovery(
    paths: &RuntimePaths,
    active_job: Option<&UpdateJobRecord>,
) -> Result<Option<ExitCode>, String> {
    let Some(journal) = read_existing_bridge_journal(&paths.config_dir)? else {
        return Ok(None);
    };
    let dispatch_job_id = match active_job {
        Some(active) if active.job_id != journal.job_id && active.state == "queued" => {
            validate_journal_invariants(paths, &journal)?;
            verify_job_matches_journal_target_identity(paths, active, &journal)?;
            active.job_id.clone()
        }
        _ => journal.job_id.clone(),
    };
    let snapshot = UpdateStore::read_existing_job_snapshot(paths, &dispatch_job_id)?;
    handoff_existing_bridge_journal(paths, &dispatch_job_id, snapshot.as_ref()).map(Some)
}

pub(super) fn handoff_existing_bridge_journal(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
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

    match try_handle_existing_bridge_journal(paths, job_id, snapshot, harness, false) {
        Some(PreMutationDecision::Handled(result)) => result,
        _ => Err("legacy_bridge_refused:conflicting_journal".to_owned()),
    }
}

pub(super) fn recheck_under_lock(
    paths: &RuntimePaths,
    decision: &PreMutationDecision,
) -> Result<(), String> {
    if read_existing_bridge_journal(&paths.config_dir)?.is_some() {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    let PreMutationDecision::NoDeclarationVerified {
        target_manifest,
        target_platform,
    } = decision
    else {
        return Ok(());
    };
    let local_source_sha256 = read_local_current_binary_sha256(paths)
        .map_err(|error| format!("legacy_bridge_refused:local_identity:{error}"))?;
    match legacy_pair::inspect_target_declaration(
        target_manifest,
        target_platform,
        local_source_sha256.as_deref(),
    ) {
        TargetBridgeDeclaration::NotDeclared => Ok(()),
        TargetBridgeDeclaration::Declared { .. } => {
            Err("legacy_bridge_refused:declaration_changed_under_lock".to_owned())
        }
        TargetBridgeDeclaration::DeclaredInvalid(refusal) => {
            Err(format!("legacy_bridge_refused:{}", refusal.code()))
        }
    }
}

fn try_handle_existing_bridge_journal(
    paths: &RuntimePaths,
    job_id: &str,
    snapshot: Option<&UpdateJobSnapshot>,
    test_harness: Option<&DeclaredBridgeTestContext>,
    allow_retire_for_fresh_attempt: bool,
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
        );
    }
    Some(PreMutationDecision::Handled(continue_bridge_from_journal(
        paths,
        snapshot,
        journal,
        test_harness,
        None,
    )))
}

fn evaluate_verified_manifest(
    paths: &RuntimePaths,
    snapshot: &UpdateJobSnapshot,
    target_manifest: VerifiedTargetManifest,
    fetched_target_manifest: Option<(Vec<u8>, Vec<u8>)>,
    target_platform: &str,
    local_source_sha256: Option<String>,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> PreMutationDecision {
    match legacy_pair::inspect_target_declaration(
        &target_manifest,
        target_platform,
        local_source_sha256.as_deref(),
    ) {
        TargetBridgeDeclaration::NotDeclared => PreMutationDecision::NoDeclarationVerified {
            target_manifest: Box::new(target_manifest),
            target_platform: target_platform.to_owned(),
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
    let job = &preflight_snapshot.job;
    if job.state != "queued"
        || job.version != "1.5.0"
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

    let owner_pid = resolve_running_owner_pid(&pinned.service_label, test_harness, false)?;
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
    let _lease = ServiceMutationLease::acquire(&pinned.config_path)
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
        phase: BridgeTxPhase::Claiming,
        edge_complete_confirmed: false,
        business_admitted: false,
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

    let under_lease_owner_pid =
        resolve_running_owner_pid(&under_lease_pinned.service_label, test_harness, true)?;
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

    // Step 7: Choose program (runtime/current + split plist; broker, Link, and state.db untouched).
    record_step("choose_program");
    let chosen_journal = commit_program_choice(
        &under_lease_pinned,
        &target_generation,
        &journal_path,
        &claimed_journal,
        false,
        test_harness,
    )
    .map_err(|error| format!("legacy_bridge_refused:uncertain_commit:{error}"))?;

    // Step 8: Edge complete only AFTER program choice is durable; exit 75 with business_admitted=false.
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
    reconcile_chosen_job_row(paths, &final_journal, grant_completion)?;
    write_bridge_pending_json(&job.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn bridge_chosen_detail_marker(journal: &BridgeProgramTxJournal, grant_completion: &str) -> String {
    format!(
        "{BRIDGE_CHOSEN_DETAIL_PREFIX}epoch={}:serial={}:pair={}:edge_complete={grant_completion}",
        journal.epoch, journal.edge_serial, journal.pair_digest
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

fn reconcile_chosen_job_row(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
    grant_completion: &str,
) -> Result<bool, String> {
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    let mut store = UpdateStore::open(paths)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
    let existing = store
        .update_job(&journal.job_id)
        .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?
        .ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    if existing.job_id != journal.job_id
        || existing.version != "1.5.0"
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
    if chosen_row_already_reconciled(&existing, journal, grant_completion) {
        return Ok(false);
    }

    let expected_claim =
        bridge_claim_detail_marker(journal.epoch, journal.edge_serial, &journal.pair_digest);
    let expected_unconfirmed = bridge_chosen_detail_marker(journal, "unconfirmed");
    let eligible = (existing.state == "queued"
        && existing.detail.as_deref() == Some(expected_claim.as_str())
        && existing.worker_pid == Some(journal.claimed_worker_pid))
        || (existing.state == "program_chosen_pending_new_owner"
            && existing.detail.as_deref() == Some(expected_unconfirmed.as_str()))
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
    let app_tx_dir = config_dir.join("app-transactions");
    match fs::symlink_metadata(&app_tx_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("legacy_bridge_refused:conflicting_transaction".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("legacy_bridge_refused:conflicting_transaction".to_owned()),
    }
    match fs::symlink_metadata(app_tx_dir.join("active.json")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) | Err(_) => Err("legacy_bridge_refused:conflicting_transaction".to_owned()),
    }
}

pub(super) fn is_bridge_claim_detail(detail: Option<&str>) -> bool {
    detail.is_some_and(|value| value.starts_with(BRIDGE_CLAIM_DETAIL_PREFIX))
}

fn bridge_claim_detail_marker(epoch: u64, edge_serial: u64, pair_digest: &str) -> String {
    format!("{BRIDGE_CLAIM_DETAIL_PREFIX}epoch={epoch}:serial={edge_serial}:pair={pair_digest}")
}

fn validate_fresh_job_pid(worker_pid: Option<u32>) -> Result<(), String> {
    match worker_pid {
        None => Ok(()),
        Some(pid) if pid == std::process::id() => Ok(()),
        Some(_) => Err("legacy_bridge_refused:attempt".to_owned()),
    }
}

fn validate_journal_invariants(
    paths: &RuntimePaths,
    journal: &BridgeProgramTxJournal,
) -> Result<(), String> {
    let instance_key = paths.instance.name().unwrap_or("default");
    if journal.schema_version != 1
        || journal.business_admitted
        || !super::valid_job_id(&journal.job_id)
        || journal.instance != instance_key
        || journal.epoch == 0
        || journal.edge_serial == 0
        || journal.claimed_worker_pid == 0
        || journal.initial_worker_pid == Some(0)
        || journal.service_label.is_empty()
        || !valid_sha256(&journal.pair_digest)
        || !valid_sha256(&journal.source_sha256)
        || !valid_sha256(&journal.target_sha256)
        || !valid_sha256(&journal.source_plist_sha256)
        || !valid_sha256(&journal.target_plist_sha256)
        || journal
            .target_version
            .as_deref()
            .is_some_and(|version| version != "1.5.0")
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

fn continue_bridge_from_journal(
    paths: &RuntimePaths,
    preflight_snapshot: Option<&UpdateJobSnapshot>,
    journal: BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
    superseding_j2: Option<&UpdateJobSnapshot>,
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
    validate_journal_invariants(paths, &journal)?;

    if journal.phase == BridgeTxPhase::Chosen {
        return handle_chosen_direct_reentry(paths, preflight_snapshot, &journal, test_harness);
    }

    record_step("journal_reentry");
    let preflight_snapshot =
        preflight_snapshot.ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    let job = &preflight_snapshot.job;
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    let preflight_stock_overwritten = is_stock_v141_dead_worker_overwrite(job, &journal, paths);
    if job.job_id != journal.job_id
        || (job.state != "queued" && !preflight_stock_overwritten)
        || job.version != "1.5.0"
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
    let owner_pid = resolve_running_owner_pid(&pinned.service_label, test_harness, false)?;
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

    let _lease = ServiceMutationLease::acquire(&pinned.config_path)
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
            let j2_staged_identity =
                verify_job_matches_journal_target_identity(paths, &j2_now.job, &existing_journal)?;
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

    let under_lease_owner_pid =
        resolve_running_owner_pid(&under_lease_pinned.service_label, test_harness, true)?;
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
        BridgeTxPhase::Chosen => unreachable!("handled before lease"),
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

    record_step("choose_program");
    let chosen_journal = commit_program_choice(
        &under_lease_pinned,
        &claimed_journal.target_generation,
        &journal_path,
        &claimed_journal,
        matches!(journal.phase, BridgeTxPhase::Claimed),
        test_harness,
    )
    .map_err(|error| format!("legacy_bridge_refused:uncertain_commit:{error}"))?;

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
    reconcile_chosen_job_row(paths, &final_journal, grant_completion)?;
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
    write_bridge_pending_json(&final_journal.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn handle_chosen_direct_reentry(
    paths: &RuntimePaths,
    preflight_snapshot: Option<&UpdateJobSnapshot>,
    journal: &BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<ExitCode, String> {
    if journal.edge_complete_confirmed {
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
            return Err("legacy_bridge_refused:uncertain_commit:program_already_chosen".to_owned());
        }
    }

    let _lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
    let current_journal = read_existing_bridge_journal(&paths.config_dir)?
        .ok_or_else(|| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    if current_journal != *journal {
        return Err("legacy_bridge_refused:conflicting_journal".to_owned());
    }
    if current_journal.edge_complete_confirmed {
        let store = UpdateStore::open(paths)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        let existing = store
            .update_job(&current_journal.job_id)
            .map_err(|error| format!("legacy_bridge_refused:job_store:{error}"))?;
        if existing
            .as_ref()
            .is_some_and(|row| chosen_row_already_reconciled(row, &current_journal, "confirmed"))
        {
            return Err("legacy_bridge_refused:uncertain_commit:program_already_chosen".to_owned());
        }
        drop(store);
    }

    verify_chosen_on_disk_readonly(paths, &current_journal)?;

    let confirmed = if current_journal.edge_complete_confirmed {
        current_journal
    } else {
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
        confirmed
    };
    reconcile_chosen_job_row(paths, &confirmed, "confirmed")?;
    write_bridge_pending_json(&confirmed.job_id, "confirmed")?;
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
) -> Result<FileObjectIdentity, String> {
    let target_platform = super::current_target()
        .map_err(|_| "legacy_bridge_refused:conflicting_journal".to_owned())?;
    let expected_platform = journal
        .target_platform
        .as_deref()
        .unwrap_or(target_platform);
    let expected_version = journal.target_version.as_deref().unwrap_or("1.5.0");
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
        || job.version != "1.5.0"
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
) -> Result<&'a UpdateJobSnapshot, String> {
    let j2_snapshot =
        snapshot.ok_or_else(|| "legacy_bridge_refused:claimed_job_missing".to_owned())?;
    let j2 = &j2_snapshot.job;
    let target_platform =
        super::current_target().map_err(|_| "legacy_bridge_refused:incompatible".to_owned())?;
    if j2.job_id != job_id
        || j2.state != "queued"
        || j2.version != "1.5.0"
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
        verify_job_matches_journal_target_identity(paths, j2, journal)?;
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
    if let Err(err) = validate_journal_invariants(paths, &journal) {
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
    let is_post_switch_convergence = journal.phase == BridgeTxPhase::Chosen
        || (journal.phase == BridgeTxPhase::Claimed && current_points_to_target(paths, &journal));
    let j2_snapshot = match validate_j2_for_convergence(
        paths,
        job_id,
        snapshot,
        &journal,
        is_post_switch_convergence,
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
        )));
    }

    // Branch 1c: Pre-switch J1 (`Claiming`, or `Claimed` with current/plist still at source) and
    // J1's claimer is ProcessGone -> durably retire J1's journal and let J2 run fresh with its own epoch.
    if !allow_retire_for_fresh_attempt {
        return Some(PreMutationDecision::Handled(Err(
            "legacy_bridge_refused:conflicting_journal".to_owned(),
        )));
    }
    match retire_pre_switch_bridge_journal_for_j2(paths, j2_snapshot, &journal) {
        Ok(()) => None,
        Err(err) => Some(PreMutationDecision::Handled(Err(err))),
    }
}

fn converge_j2_onto_chosen_j1(
    paths: &RuntimePaths,
    j2_snapshot: &UpdateJobSnapshot,
    journal: BridgeProgramTxJournal,
    test_harness: Option<&DeclaredBridgeTestContext>,
) -> Result<ExitCode, String> {
    let _lease = ServiceMutationLease::acquire(&paths.config_dir)
        .map_err(|error| format!("legacy_bridge_refused:lease:{error}"))?;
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
    let j2_staged_identity =
        verify_job_matches_journal_target_identity(paths, &under_lease_j2.job, &existing_journal)?;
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

    reconcile_chosen_job_row(paths, &final_journal, grant_completion)?;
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
    write_bridge_pending_json(&final_journal.job_id, grant_completion)?;
    Ok(ExitCode::from(75))
}

fn retire_pre_switch_bridge_journal_for_j2(
    paths: &RuntimePaths,
    j2_snapshot: &UpdateJobSnapshot,
    journal: &BridgeProgramTxJournal,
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
    let tx_dir = paths.config_dir.join("update/bridge-tx");
    let retired_root = tx_dir.join("retired");
    service_manager::ensure_secure_dir(&retired_root)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    service_manager::sync_dir(&tx_dir)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let archive_dir = retired_root.join(format!(
        "{}-{}-{}",
        existing_journal.job_id,
        stamp,
        std::process::id()
    ));
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&archive_dir)
            .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    }
    let active_src = tx_dir.join("active.json");
    let active_dst = archive_dir.join("active.json");
    fs::rename(&active_src, &active_dst)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    let archived_active = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&active_dst)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    archived_active
        .sync_all()
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;

    let backup_name = format!("source-plist-{}.bak", existing_journal.job_id);
    let backup_src = tx_dir.join(&backup_name);
    if let Ok(meta) = fs::symlink_metadata(&backup_src)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let backup_dst = archive_dir.join(&backup_name);
        fs::rename(&backup_src, &backup_dst)
            .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
        let archived_backup = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&backup_dst)
            .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
        archived_backup
            .sync_all()
            .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    }

    service_manager::sync_dir(&archive_dir)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    service_manager::sync_dir(&retired_root)
        .map_err(|error| format!("legacy_bridge_refused:journal:{error}"))?;
    service_manager::sync_dir(&tx_dir)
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
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeClaimState {
    Committed { claimed_pid: u32 },
    Uncommitted { expected_dead_db_pid: Option<u32> },
}

fn current_points_to_target(paths: &RuntimePaths, journal: &BridgeProgramTxJournal) -> bool {
    let current_link = paths.config_dir.join("runtime/current");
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

fn read_existing_bridge_journal(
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

fn write_bridge_journal(path: &Path, journal: &BridgeProgramTxJournal) -> Result<(), String> {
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
        BridgeTxPhase::Chosen => unreachable!("chosen phase handled before resume"),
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

fn launchd_service_pid(label: &str) -> Option<libc::pid_t> {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let target = format!("gui/{}/{}", unsafe { libc::getuid() }, label);
    let mut command = std::process::Command::new("/bin/launchctl");
    command.args(["print", &target]);
    let output = crate::child_process::run_bounded_output(
        &mut command,
        LAUNCHCTL_TIMEOUT,
        LAUNCHCTL_MAX_BYTES,
    )
    .ok()??;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().find_map(|line| {
        let value = line.trim().strip_prefix("pid = ")?;
        value.parse::<libc::pid_t>().ok().filter(|pid| *pid > 0)
    })
}

fn resolve_running_owner_pid(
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
            launchd_service_pid(service_label)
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

fn verify_dual_release_material(
    platform: &str,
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
        }))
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

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BridgeCrashPoint {
    AfterConsumeBeforeLease,
    ExitAfterClaimBeforeClaimedJournal,
    AfterJournalBeforeChoose,
    ExitAfterCurrentRenameBeforeDirSync,
    ExitAfterCurrentBeforePlist,
    ExitAfterPlistRenameBeforeDirSync,
    ExitAfterChosenConfirmedBeforeRowReconcile,
    TamperPlistBeforeReplace,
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

    fn exit_after_current_rename_before_dir_sync(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterCurrentRenameBeforeDirSync)
    }

    fn exit_after_current_before_plist(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterCurrentBeforePlist)
    }

    fn exit_after_plist_rename_before_dir_sync(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterPlistRenameBeforeDirSync)
    }

    fn exit_after_chosen_confirmed_before_row_reconcile(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::ExitAfterChosenConfirmedBeforeRowReconcile)
    }

    fn tamper_plist_before_replace(&self) -> bool {
        self.crash_point == Some(BridgeCrashPoint::TamperPlistBeforeReplace)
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
    VerifiedTargetManifest(Box<VerifiedTargetManifest>),
    DeclaredBridge(Box<DeclaredBridgeTestContext>),
}

#[cfg(test)]
thread_local! {
    static LAB: std::cell::RefCell<Option<LabHook>> =
        const { std::cell::RefCell::new(None) };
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
    run: impl FnOnce() -> T,
) -> T {
    with_lab_hook(LabHook::VerifiedTargetManifest(Box::new(manifest)), run)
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
        Manifest(Box<VerifiedTargetManifest>),
        Bridge(Box<DeclaredBridgeTestContext>),
    }
    let hook = LAB.with(|slot| match &*slot.borrow() {
        Some(LabHook::ProofSource(source)) => Some(LabOutcome::Proof(std::rc::Rc::clone(source))),
        Some(LabHook::VerifiedTargetManifest(manifest)) => {
            Some(LabOutcome::Manifest(manifest.clone()))
        }
        Some(LabHook::DeclaredBridge(ctx)) => Some(LabOutcome::Bridge(ctx.clone())),
        None => None,
    })?;
    match hook {
        LabOutcome::Proof(source) => {
            route(paths, job_id, Some(&*source)).map(PreMutationDecision::Handled)
        }
        LabOutcome::Manifest(manifest) => {
            if let Some(decision) =
                try_handle_existing_bridge_journal(paths, job_id, snapshot, None, true)
            {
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
            ))
        }
        LabOutcome::Bridge(ctx) => {
            if let Some(decision) =
                try_handle_existing_bridge_journal(paths, job_id, snapshot, Some(&ctx), true)
            {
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
            Some(evaluate_verified_manifest(
                paths,
                snapshot,
                ctx.target_manifest.clone(),
                None,
                target_platform,
                local_source_sha256,
                Some(&ctx),
            ))
        }
    }
}
