//! Compatibility-bridge worker routing and production declaration source.
//!
//! Reads the bridge declaration from the Sigstore-verified target `runtime-manifest.json`
//! independently of local layout, verifies proof + Edge one-shot CAS consumption before
//! touching `UpdateStore` or `GenericInstall`, and preserves baseline routing when the
//! signed target release declares no bridge for this installed source binary.
#![cfg_attr(not(test), allow(dead_code))]

use super::{
    ATTESTATION_MAX_BYTES, BINARY_MAX_BYTES,
    edge_cas::{EdgeCasClient, EdgeCasOutcome, EdgeCasRequest},
    legacy_pair::{self, TargetBridgeDeclaration, VerifiedProofSummary, VerifiedTargetManifest},
    release_plan::MANIFEST_CACHE_MAX_AGE_SECS,
    sha256_bytes, update_redirect_allowed, valid_sha256,
};
use crate::{
    config::UpdateChannel,
    paths::RuntimePaths,
    release_trust::{self, ReleaseIdentity},
    updater_store::{UpdateJobRecord, UpdateStore},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::blocking::Client;
use semver::Version;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::ExitCode,
    time::Duration,
};
use url::Url;

const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const MANIFEST_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const RUNTIME_MANIFEST_NAME: &str = "runtime-manifest.json";
const BRIDGE_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const BRIDGE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) trait ProofSource {
    /// Independently issued claim for this exact job id, not proof of eligibility.
    fn claimed_job(&self) -> &str;
    fn verify(
        &self,
        paths: &RuntimePaths,
        job: &UpdateJobRecord,
    ) -> Result<VerifiedProofSummary, legacy_pair::Refusal>;
    /// Returned capability is strictly for installation layout selection, never business DB.
    fn consume<'a>(
        &'a self,
        proof: &VerifiedProofSummary,
    ) -> Result<Box<dyn LayoutTransaction + 'a>, String>;
}

pub(super) trait LayoutTransaction {
    fn choose(&self) -> Result<Choice, String>;
    fn complete(&self) -> Result<(), String> {
        Ok(())
    }
    /// Valid ONLY when installation authority proves pre-choice / zero business admission.
    fn restore_program_selection(&self) -> Result<(), String>;
}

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

pub(super) fn evaluate_pre_mutation(paths: &RuntimePaths, job_id: &str) -> PreMutationDecision {
    #[cfg(test)]
    if let Some(decision) = evaluate_lab_pre_mutation(paths, job_id) {
        return decision;
    }

    let job = match UpdateStore::read_existing_job(paths, job_id) {
        Ok(Some(job)) => job,
        Ok(None) => return PreMutationDecision::UnverifiedManifest,
        Err(_) => return PreMutationDecision::UnverifiedManifest,
    };
    let Ok(target_platform) = super::current_target() else {
        return PreMutationDecision::UnverifiedManifest;
    };
    if job.target != target_platform
        || Version::parse(&job.version).is_err()
        || !valid_sha256(&job.sha256)
    {
        return PreMutationDecision::UnverifiedManifest;
    }
    let Ok(local_source_sha256) = read_local_current_binary_sha256(paths) else {
        return PreMutationDecision::UnverifiedManifest;
    };
    let Ok(manifest) = load_verified_target_manifest(paths, &job) else {
        return PreMutationDecision::UnverifiedManifest;
    };
    evaluate_verified_manifest(paths, &job, manifest, target_platform, local_source_sha256)
}

pub(super) fn recheck_under_lock(
    paths: &RuntimePaths,
    decision: &PreMutationDecision,
) -> Result<(), String> {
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

fn evaluate_verified_manifest(
    paths: &RuntimePaths,
    _job: &UpdateJobRecord,
    target_manifest: VerifiedTargetManifest,
    target_platform: &str,
    local_source_sha256: Option<String>,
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
        TargetBridgeDeclaration::Declared { .. } => {
            // Production currently has no out-of-band platform LiveAttempt/ActiveAttempt
            // or signed source-release Envelope provider. A bridge-declared job MUST refuse
            // fail-closed before touching UpdateStore or falling through to GenericInstall,
            // regardless of what local layout is on disk.
            if let Err(error) = EdgeCasClient::from_paths(paths) {
                let _ = error;
            }
            PreMutationDecision::Handled(Err("legacy_bridge_refused:unknown_owner".to_owned()))
        }
    }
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

#[derive(Deserialize)]
struct CachedManifestMeta {
    schema_version: u64,
    manifest_name: String,
    tag: String,
    fetched_at_secs: i64,
    manifest_b64: String,
    attestation_b64: String,
}

fn load_verified_target_manifest(
    paths: &RuntimePaths,
    job: &UpdateJobRecord,
) -> Result<VerifiedTargetManifest, String> {
    let expected_tag = format!("v{}", job.version);
    let client = bridge_http_client()?;

    if let Some((manifest_bytes, manifest_attestation)) =
        read_cached_manifest_for_tag(&paths.config_dir, &expected_tag)
    {
        let value: serde_json::Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|error| format!("cached manifest invalid JSON: {error}"))?;
        if let Ok(identity) = release_trust::parse_manifest_identity(&value, &expected_tag)
            && let Ok(binary_attestation) =
                fetch_github_attestation(&client, &job.sha256, &job.asset_name, &identity)
            && let Ok(verified) = legacy_pair::authenticate_target_manifest(
                &legacy_pair::Envelope {
                    bytes: &manifest_bytes,
                    manifest_attestation: &manifest_attestation,
                    binary_attestation: &binary_attestation,
                },
                &expected_tag,
                &job.sha256,
            )
        {
            return Ok(verified);
        }
    }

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
    let binary_attestation =
        fetch_github_attestation(&client, &job.sha256, &job.asset_name, &identity)?;

    legacy_pair::authenticate_target_manifest(
        &legacy_pair::Envelope {
            bytes: &manifest_bytes,
            manifest_attestation: &manifest_attestation,
            binary_attestation: &binary_attestation,
        },
        &expected_tag,
        &job.sha256,
    )
    .map_err(|refusal| format!("target manifest attestation failed: {}", refusal.code()))
}

fn read_cached_manifest_for_tag(
    config_dir: &Path,
    expected_tag: &str,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let update_dir = config_dir.join("update");
    for dir in [config_dir, update_dir.as_path()] {
        let meta = fs::symlink_metadata(dir).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    let now_secs = super::now_unix_seconds();
    for channel in [UpdateChannel::Stable, UpdateChannel::Preview] {
        let path = update_dir.join(format!("manifest-cache-{}.json", channel.as_str()));
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.len() > MANIFEST_CACHE_MAX_BYTES as u64
        {
            continue;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        else {
            continue;
        };
        let mut raw = Vec::new();
        if file
            .take(MANIFEST_CACHE_MAX_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .is_err()
            || raw.len() > MANIFEST_CACHE_MAX_BYTES
        {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<CachedManifestMeta>(&raw) else {
            continue;
        };
        if record.schema_version != 1
            || record.manifest_name != RUNTIME_MANIFEST_NAME
            || record.tag != expected_tag
            || record.fetched_at_secs <= 0
            || now_secs < record.fetched_at_secs
            || now_secs - record.fetched_at_secs > MANIFEST_CACHE_MAX_AGE_SECS
        {
            continue;
        }
        let Ok(manifest_bytes) = STANDARD.decode(record.manifest_b64.as_bytes()) else {
            continue;
        };
        let Ok(attestation_bytes) = STANDARD.decode(record.attestation_b64.as_bytes()) else {
            continue;
        };
        if manifest_bytes.is_empty()
            || manifest_bytes.len() > MANIFEST_MAX_BYTES
            || attestation_bytes.is_empty()
            || attestation_bytes.len() > ATTESTATION_MAX_BYTES
        {
            continue;
        }
        return Some((manifest_bytes, attestation_bytes));
    }
    None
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
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &payload)
        .map_err(|error| format!("cannot encode bridge worker result: {error}"))?;
    stdout
        .write_all(b"\n")
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("cannot write bridge worker result: {error}"))
}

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
pub(super) enum LabHook {
    ProofSource(std::rc::Rc<dyn ProofSource>),
    VerifiedTargetManifest(Box<VerifiedTargetManifest>),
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
fn evaluate_lab_pre_mutation(paths: &RuntimePaths, job_id: &str) -> Option<PreMutationDecision> {
    let hook = LAB.with(|slot| match &*slot.borrow() {
        Some(LabHook::ProofSource(source)) => Some(Ok(std::rc::Rc::clone(source))),
        Some(LabHook::VerifiedTargetManifest(manifest)) => Some(Err((**manifest).clone())),
        None => None,
    })?;
    match hook {
        Ok(source) => route(paths, job_id, Some(&*source)).map(PreMutationDecision::Handled),
        Err(manifest) => {
            let Ok(Some(job)) = UpdateStore::read_existing_job(paths, job_id) else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            let Ok(local_source_sha256) = read_local_current_binary_sha256(paths) else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            let Ok(target_platform) = super::current_target() else {
                return Some(PreMutationDecision::UnverifiedManifest);
            };
            Some(evaluate_verified_manifest(
                paths,
                &job,
                manifest,
                target_platform,
                local_source_sha256,
            ))
        }
    }
}
