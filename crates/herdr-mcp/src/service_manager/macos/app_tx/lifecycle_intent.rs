//! Evidence projections only. No result permits a caller to write.
use super::*;
use crate::service_manager::lifecycle_probe::{
    LifecycleIntent as I, LifecycleRequest as R, NoTransition as N,
};
use std::io::ErrorKind;

fn exists(p: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_symlink() => Err("symlink_or_unowned_path"),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err("path_not_inspectable"),
    }
}

// A symlink, unexpected non-directory or unnormalised ancestor is never absence.
fn real_ancestors(p: &Path) -> Result<(), &'static str> {
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("not_a_normal_absolute_path");
    }
    for dir in p.ancestors().skip(1) {
        match fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() && !m.is_symlink() => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            _ => return Err("unsafe_parent"),
        }
    }
    Ok(())
}

fn hash_file(p: &Path) -> Result<String, &'static str> {
    use std::os::unix::fs::OpenOptionsExt;
    real_ancestors(p)?;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .map_err(|_| "payload_unreadable")?;
    if !f.metadata().map_err(|_| "payload_stat")?.is_file() {
        return Err("not_regular");
    }
    let mut h = Sha256::new();
    let mut b = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut b).map_err(|_| "payload_read")?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

fn terminal(
    p: &ServicePaths,
    j: &AppTransactionJournal,
    generation: &str,
    plist: &[u8],
) -> Result<I, &'static str> {
    let r = j
        .recovery
        .as_ref()
        .ok_or("terminal_without_bound_context")?;
    let (expected_gen, bundle_hash, plist_hash) =
        match (j.state, j.cutover_committed, j.app_bundle.rename_stage) {
            (AppTransactionState::Committed, true, AppBundleRenameStage::Committed) => (
                j.app_bundle.new_generation_id.as_str(),
                j.app_bundle.new_bundle_sha256.as_str(),
                r.new_plist_snapshot_sha256
                    .as_deref()
                    .ok_or("no_target_plist_digest")?,
            ),
            (AppTransactionState::RolledBack, false, AppBundleRenameStage::RestoredOld) => (
                j.app_bundle
                    .old_generation_id
                    .as_deref()
                    .ok_or("no_source_generation")?,
                j.app_bundle
                    .old_bundle_sha256
                    .as_deref()
                    .ok_or("no_source_digest")?,
                r.plist_snapshot_sha256.as_str(),
            ),
            _ => return Err("not_a_consistent_terminal"),
        };
    let marker = read_app_layout_marker(p)
        .map_err(|_| "invalid_layout_marker")?
        .ok_or("missing_layout_marker")?;
    if expected_gen != generation
        || r.snapshot_dir != tx_snapshot_dir_name(&j.transaction_id)
        || j.app_bundle.app_path != p.stable_app_bundle.to_string_lossy()
        || marker.stable_app_path != j.app_bundle.app_path
        || marker.generation_id != generation
        || marker.manifest_sha256 != bundle_hash
        || sha256_bytes(plist) != plist_hash
        || bundle_manifest_sha256(&p.stable_app_bundle).map_err(|_| "stable_manifest_unreadable")?
            != bundle_hash
    {
        return Err("terminal_evidence_disagrees");
    }
    Ok(I::NoTransition(N::TerminalCleanup {
        transaction: j.transaction_id.clone(),
        generation: generation.to_owned(),
    }))
}

#[cfg(test)]
pub(in crate::service_manager) fn project_in(p: &ServicePaths, request: R<'_>) -> I {
    project_with_root(p, request, None)
}

#[cfg(test)]
pub(in crate::service_manager) fn project_with_root(
    p: &ServicePaths,
    request: R<'_>,
    caller_state: Option<&Path>,
) -> I {
    project_with_roots(
        p,
        request,
        caller_state,
        &p.config_dir.join("standalone-fixture"),
    )
}

pub(in crate::service_manager) fn project_with_roots(
    p: &ServicePaths,
    request: R<'_>,
    caller_state: Option<&Path>,
    default_candidate: &Path,
) -> I {
    match project(p, request, caller_state, default_candidate) {
        Ok(intent) => intent,
        Err(why) => I::Unknown(why),
    }
}

fn other_root_has_ledger(root: &Path) -> Result<bool, &'static str> {
    let mut present = false;
    for name in STATE_LEDGER_FILES {
        let p = root.join(name);
        real_ancestors(&p)?;
        present |= exists(&p)?;
    }
    Ok(present)
}

fn inspect_other_root(root: &Path, lifecycle_root: &Path) -> Result<(), &'static str> {
    if root == lifecycle_root {
        return Ok(());
    }
    Err(if other_root_has_ledger(root)? {
        "another_state_root_contains_ledger_or_sidecar"
    } else {
        "distinct_state_root_not_bound"
    })
}

fn has_app_tx_sibling(dir: &Path) -> Result<bool, &'static str> {
    let it = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("applications_not_inspectable"),
    };
    let prefix = format!(".{APP_BUNDLE_NAME}.aptx-");
    for item in it {
        if item
            .map_err(|_| "applications_not_inspectable")?
            .file_name()
            .to_string_lossy()
            .starts_with(&prefix)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn project(
    p: &ServicePaths,
    req: R<'_>,
    caller_state: Option<&Path>,
    default_candidate: &Path,
) -> Result<I, &'static str> {
    if req == R::ObserveOnly {
        return Ok(I::NoTransition(N::ObserveOnly));
    }
    for path in [
        &p.plist,
        &p.current_link,
        &p.stable_app_bundle,
        &app_layout_marker_path(p),
        &app_transactions_dir(p).join(ACTIVE_APP_TX_FILE),
    ] {
        real_ancestors(path)?;
    }
    if default_candidate != p.config_dir && other_root_has_ledger(default_candidate)? {
        return Err("standalone_candidate_contains_ledger_or_sidecar");
    }
    if let Some(alt) = caller_state {
        inspect_other_root(alt, &p.config_dir)?;
    }
    if matches!(req, R::Pending(_)) {
        return Err("public_target_not_yet_resolved");
    }
    let plist_bytes = read_optional_bounded(&p.plist, 256 * 1024).map_err(|_| "invalid_plist")?;
    if let Some(bytes) = plist_bytes.as_deref() {
        let desc = describe_service(Some(bytes), p).map_err(|_| "invalid_plist")?;
        if let Some(alt) = desc.env.get("HERDR_MCP_STATE_DIR") {
            inspect_other_root(Path::new(alt), &p.config_dir)?;
        }
    }
    let snap =
        crate::service_manager::inspect_service_artifacts(&p.home, &p.config_dir, &p.instance);
    if snap.plist_error.is_some() || snap.current_target_error.is_some() {
        return Err("malformed_service_artifacts");
    }
    let mut files = [false; 4];
    for (i, name) in STATE_LEDGER_FILES.iter().enumerate() {
        let path = p.config_dir.join(name);
        files[i] = exists(&path)?;
        if files[i]
            && !fs::symlink_metadata(&path)
                .map_err(|_| "ledger_stat")?
                .is_file()
        {
            return Err("not_a_regular_ledger");
        }
    }
    let j = read_active_app_transaction(p).map_err(|_| "invalid_app_journal")?;
    if let Some(j) = j {
        if req != R::CleanupOnly {
            return Err("separate_journal_and_requested_action");
        }
        if snap.service_layout != Some(ServiceLayout::SingleHostAppV1) {
            return Err("cannot_bind_terminal_layout");
        }
        let generation = snap
            .current_generation
            .as_deref()
            .ok_or("missing_active_generation")?;
        if snap.plist_generation.as_deref() != Some(generation) {
            return Err("generation_mismatch");
        }
        return terminal(
            p,
            &j,
            generation,
            plist_bytes.as_deref().ok_or("missing_plist")?,
        );
    }
    if req == R::CleanupOnly {
        return Err("no_verified_terminal");
    }
    if let R::DirectInstall { override_payload } = req
        && snap.implementation == "missing"
        && !snap.current_target_present
        && !files.iter().any(|x| *x)
        && fs::symlink_metadata(&p.home).is_ok_and(|m| m.is_dir() && !m.is_symlink())
        && !exists(&p.config_dir)?
        && !exists(&p.stable_app_bundle)?
        && !has_app_tx_sibling(&p.applications_dir)?
        && !exists(&p.watchdog_plist)?
        && !exists(&p.health_watchdog_plist)?
    {
        return Ok(I::FreshOnDisk {
            target_sha256: hash_file(override_payload.unwrap_or(&p.source_binary))?,
        });
    }
    if !files[0] {
        return Err("no_bound_live_ledger");
    }
    if req == R::DirectRollback {
        return Err("rollback_target_not_available_before_mutating_open");
    }
    let target = match req {
        R::DirectInstall { override_payload } => override_payload.unwrap_or(&p.source_binary),
        R::Worker { job_id } => {
            if p.source_binary.parent()
                != Some(p.config_dir.join("update/jobs").join(job_id).as_path())
            {
                return Err("worker_target_not_confined_to_job");
            }
            return Err("worker_job_target_digest_not_yet_bound");
        }
        _ => return Err("unknown_target"),
    };
    if snap.service_layout != Some(ServiceLayout::SplitCandidateV1) {
        return Err("not_a_bound_split_source");
    }
    let generation = snap
        .current_generation
        .as_deref()
        .ok_or("missing_current")?;
    if snap.plist_generation.as_deref() != Some(generation) {
        return Err("mismatched_current");
    }
    let source = hash_file(&p.generations_dir.join(generation).join("herdr-mcp"))?;
    if generation != format!("rust-{}", &source[..16]) {
        return Err("source_bytes_disagree_with_generation");
    }
    let target = hash_file(target)?;
    if source == target {
        return Err("equal_payload_without_health_or_effective_noop");
    }
    Ok(I::RequiresOffline {
        source_sha256: source,
        target_sha256: target,
    })
}
