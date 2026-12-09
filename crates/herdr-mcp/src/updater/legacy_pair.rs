//! Candidate-only verification boundary. No caller in service install, updater dispatch,
//! or release generation until the release and platform evidence actually exist.
#![allow(dead_code)]
use super::{
    ATTESTATION_MAX_BYTES, BINARY_MAX_BYTES, release_plan::parse_release_plan, sha256_bytes,
    valid_job_id, valid_sha256,
};
use crate::{release_trust, updater_store::UpdateJobRecord};
use serde::Deserialize;
use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

const PLATFORM: &str = "aarch64-apple-darwin";
const STOCK: &str = "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03";
const MANIFEST: &str = "runtime-manifest.json";

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    ReleaseTrust,
    MissingPair,
    Incompatible,
    Qualification,
    UnknownOwner,
    Attempt,
    LocalIdentity,
    ImageChanged,
}
impl Refusal {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::ReleaseTrust => "release_trust",
            Self::MissingPair => "missing_pair",
            Self::Incompatible => "incompatible",
            Self::Qualification => "qualification",
            Self::UnknownOwner => "unknown_owner",
            Self::Attempt => "attempt",
            Self::LocalIdentity => "local_identity",
            Self::ImageChanged => "image_changed",
        }
    }
}
type Check<T> = Result<T, Refusal>;

/// Exact bytes and GitHub responses; this input is never an authorization.
pub(super) struct Envelope<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) manifest_attestation: &'a [u8],
    pub(super) binary_attestation: &'a [u8],
}
struct AuthenticRelease {
    plan: super::ReleasePlan,
    value: serde_json::Value,
    manifest_digest: String,
}
fn authenticate(e: &Envelope<'_>, tag: &str) -> Check<AuthenticRelease> {
    if e.bytes.is_empty()
        || e.bytes.len() > 1024 * 1024
        || [e.manifest_attestation, e.binary_attestation]
            .iter()
            .any(|a| a.is_empty() || a.len() > ATTESTATION_MAX_BYTES)
    {
        return Err(Refusal::ReleaseTrust);
    }
    let value = serde_json::from_slice(e.bytes).map_err(|_| Refusal::ReleaseTrust)?;
    let plan = parse_release_plan(&value, PLATFORM).map_err(|_| Refusal::ReleaseTrust)?;
    if plan.tag != tag {
        return Err(Refusal::ReleaseTrust);
    }
    let digest = sha256_bytes(e.bytes);
    release_trust::verify_github_attestations(
        e.manifest_attestation,
        MANIFEST,
        &digest,
        &plan.identity,
    )
    .map_err(|_| Refusal::ReleaseTrust)?;
    release_trust::verify_github_attestations(
        e.binary_attestation,
        &plan.asset.name,
        &plan.asset.sha256,
        &plan.identity,
    )
    .map_err(|_| Refusal::ReleaseTrust)?;
    Ok(AuthenticRelease {
        plan,
        value,
        manifest_digest: digest,
    })
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    platform: String,
    source_commit: String,
    source_sha256: String,
    target_sha256: String,
    qualification_sha256: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Qualification {
    profile: String,
    platform: String,
    source_sha256: String,
    target_sha256: String,
    state_schema: i64,
    control_hash: String,
    data: String,
    auth: String,
    layout: String,
    link: String,
}
/// Non-Deserialize, private construction; retained manifest digests identify both exact releases.
struct QualifiedPair {
    source: String,
    target: String,
    source_manifest: String,
    target_manifest: String,
    asset_name: String,
    qualifier: String,
    schema: i64,
}
fn qualify(s: &AuthenticRelease, t: &AuthenticRelease, evidence: &[u8]) -> Check<QualifiedPair> {
    if s.plan.tag != "v1.4.1"
        || s.plan.identity.source_commit != STOCK
        || t.plan.tag != "v1.5.0"
        || s.plan.asset.target != PLATFORM
        || t.plan.asset.target != PLATFORM
        || s.plan.asset.sha256 == t.plan.asset.sha256
        || s.plan.state_schema_migration.is_some()
        || t.plan.state_schema_migration.is_some()
        || s.plan.contract != t.plan.contract
        || s.plan.contract != crate::contract::identity().map_err(|_| Refusal::Incompatible)?
        || s.value["state_schema"].as_i64() != Some(crate::state_store::SCHEMA_VERSION)
        || t.value["state_schema"] != s.value["state_schema"]
    {
        return Err(Refusal::Incompatible);
    }
    let rows = t
        .value
        .get("legacy_compatible_pairs")
        .and_then(|v| v.as_array())
        .ok_or(Refusal::MissingPair)?;
    let mut rows = rows.iter().filter(|r| {
        r["platform"].as_str() == Some(PLATFORM) && r["source_commit"].as_str() == Some(STOCK)
    });
    let row = rows.next().ok_or(Refusal::MissingPair)?;
    if rows.next().is_some() {
        return Err(Refusal::MissingPair);
    }
    let row: Declaration = serde_json::from_value(row.clone()).map_err(|_| Refusal::MissingPair)?;
    if row.platform != PLATFORM
        || row.source_commit != STOCK
        || row.source_sha256 != s.plan.asset.sha256
        || row.target_sha256 != t.plan.asset.sha256
        || !valid_sha256(&row.qualification_sha256)
        || evidence.is_empty()
        || evidence.len() > 128 * 1024
        || sha256_bytes(evidence) != row.qualification_sha256
    {
        return Err(Refusal::Qualification);
    }
    let q: Qualification = serde_json::from_slice(evidence).map_err(|_| Refusal::Qualification)?;
    if q.profile != "stock-1.4.1-split-v1"
        || q.platform != PLATFORM
        || q.source_sha256 != row.source_sha256
        || q.target_sha256 != row.target_sha256
        || q.state_schema != crate::state_store::SCHEMA_VERSION
        || q.control_hash != s.plan.contract.hash
        || q.data != "bidirectional-same-store-no-rewind"
        || q.auth != "existing-broker-identity-no-prompt"
        || q.layout != "split-candidate-no-host-migration"
        || q.link != "preserve-existing-owner-and-credentials"
    {
        return Err(Refusal::Qualification);
    }
    Ok(QualifiedPair {
        source: row.source_sha256,
        target: row.target_sha256,
        source_manifest: s.manifest_digest.clone(),
        target_manifest: t.manifest_digest.clone(),
        asset_name: t.plan.asset.name.clone(),
        qualifier: row.qualification_sha256,
        schema: q.state_schema,
    })
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Object(u64, u64);
fn object(f: &File) -> Check<Object> {
    let m = f.metadata().map_err(|_| Refusal::LocalIdentity)?;
    Ok(Object(m.dev(), m.ino()))
}
fn named_object(p: &Path, file: &File) -> Check<()> {
    let resolved = p.canonicalize().map_err(|_| Refusal::LocalIdentity)?;
    if resolved != p {
        return Err(Refusal::LocalIdentity);
    }
    let m = p.symlink_metadata().map_err(|_| Refusal::LocalIdentity)?;
    if m.file_type().is_symlink() || Object(m.dev(), m.ino()) != object(file)? {
        return Err(Refusal::LocalIdentity);
    }
    Ok(())
}
fn verify_image(f: &File, expected: &str) -> Check<()> {
    use sha2::{Digest, Sha256};
    let meta = || f.metadata().map_err(|_| Refusal::ImageChanged);
    let stamp = |m: &std::fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
        )
    };
    let before = meta()?;
    if !before.is_file() || before.len() == 0 || before.len() > BINARY_MAX_BYTES {
        return Err(Refusal::ImageChanged);
    }
    let mut h = Sha256::new();
    let mut at = 0;
    let mut buf = [0u8; 65536];
    while at < before.len() {
        let n = f.read_at(&mut buf, at).map_err(|_| Refusal::ImageChanged)?;
        if n == 0 {
            return Err(Refusal::ImageChanged);
        }
        h.update(&buf[..n]);
        at += n as u64;
    }
    if stamp(&before) != stamp(&meta()?) || format!("{:x}", h.finalize()) != expected {
        return Err(Refusal::ImageChanged);
    }
    Ok(())
}

/// No constructor from a path, plist, PID, env or job. A future platform component must
/// bind real registered owner/process launch identity and open image descriptors, plus a
/// still-current unique install attempt. It does NOT exist in production yet. Tests fabricate
/// only this boundary. No claim that an open vnode alone identifies the executed mapping.
// Authenticated, running process image—not the hash of a file looked up by path.
// A real provider must derive this from process lifetime + code identity bound to the
// release's exact artifact, or return unknown.
struct RunningImage {
    process_lifetime_id: u64,
    loaded_artifact_sha256: String,
    vnode: File,
}
pub(super) struct LiveAttempt {
    job_id: String,
    instance: String,
    config_path: PathBuf,
    install: Object,
    store: Object,
    source_process: RunningImage,
    worker_process: RunningImage,
    launch_layout: crate::service_manager::ServiceLayout,
    launched_generation: String,
    epoch: u64,
}
// An independent observation of the active durable attempt. Same ID is not sufficient after
// retry/consume; this type also cannot be constructed from raw journal JSON or env by callers.
pub(super) struct ActiveAttempt {
    job_id: String,
    install: Object,
    epoch: u64,
}
pub(super) struct OnDisk<'a> {
    pub(super) instance: &'a str,
    pub(super) config_path: &'a Path,
    pub(super) config: &'a File,
    pub(super) business_store: &'a File,
    pub(super) installed: &'a File,
    pub(super) staged: &'a File,
    pub(super) layout: crate::service_manager::ServiceLayout,
    pub(super) generation: &'a str,
}
/// Not a replayable promotion token. This is a scoped read-only verification result; an
/// eventual admission/durable consume must re-establish the same evidence under ownership.
#[derive(Debug, Clone)]
pub(super) struct VerifiedTargetManifest {
    pub(super) value: serde_json::Value,
    pub(super) plan: super::ReleasePlan,
    pub(super) manifest_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TargetBridgeDeclaration {
    Declared {
        target: String,
        source_commit: String,
        source_sha256: String,
        target_sha256: String,
        qualification_sha256: String,
    },
    DeclaredInvalid(Refusal),
    NotDeclared,
}

pub(super) fn authenticate_target_manifest(
    e: &Envelope<'_>,
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    let auth = authenticate(e, expected_tag)?;
    if auth.plan.asset.sha256 != expected_target_sha256 {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(VerifiedTargetManifest {
        value: auth.value,
        plan: auth.plan,
        manifest_digest: auth.manifest_digest,
    })
}

#[cfg(test)]
pub(super) fn verified_target_manifest_after_sigstore_for_test(
    bytes: &[u8],
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Refusal::ReleaseTrust)?;
    let plan = parse_release_plan(&value, PLATFORM).map_err(|_| Refusal::ReleaseTrust)?;
    if plan.tag != expected_tag || plan.asset.sha256 != expected_target_sha256 {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(VerifiedTargetManifest {
        value,
        plan,
        manifest_digest: sha256_bytes(bytes),
    })
}

pub(super) fn inspect_target_declaration(
    manifest: &VerifiedTargetManifest,
    expected_platform: &str,
    local_source_sha256: Option<&str>,
) -> TargetBridgeDeclaration {
    let Some(raw_pairs) = manifest.value.get("legacy_compatible_pairs") else {
        return TargetBridgeDeclaration::NotDeclared;
    };
    let Some(rows) = raw_pairs.as_array() else {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::MissingPair);
    };
    let Some(source_sha) = local_source_sha256 else {
        return TargetBridgeDeclaration::NotDeclared;
    };
    let mut matching = rows.iter().filter(|row| {
        row.get("platform").and_then(|v| v.as_str()) == Some(expected_platform)
            && match row.get("source_sha256").and_then(|v| v.as_str()) {
                Some(declared_src) => declared_src == source_sha,
                None => true,
            }
    });
    let Some(first) = matching.next() else {
        return TargetBridgeDeclaration::NotDeclared;
    };
    if matching.next().is_some() {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::MissingPair);
    }
    let Ok(row) = serde_json::from_value::<Declaration>(first.clone()) else {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::MissingPair);
    };
    if row.platform != expected_platform
        || row.source_sha256 != source_sha
        || row.target_sha256 != manifest.plan.asset.sha256
        || !valid_sha256(&row.source_sha256)
        || !valid_sha256(&row.target_sha256)
        || !valid_sha256(&row.qualification_sha256)
    {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::Qualification);
    }
    TargetBridgeDeclaration::Declared {
        target: row.platform,
        source_commit: row.source_commit,
        source_sha256: row.source_sha256,
        target_sha256: row.target_sha256,
        qualification_sha256: row.qualification_sha256,
    }
}

pub(super) struct VerifiedPair<'a> {
    pair: QualifiedPair,
    live: &'a LiveAttempt,
    install: Object,
    job: &'a str,
}

/// Non-Deserialize owned proof summary constructed exclusively from `&VerifiedPair<'_>`.
pub(super) struct VerifiedProofSummary {
    job_id: String,
    source_sha256: String,
    target_sha256: String,
    qualifier_sha256: String,
    install_id: String,
    epoch: u64,
}

impl VerifiedProofSummary {
    pub(super) fn job_id(&self) -> &str {
        &self.job_id
    }
    pub(super) fn source_sha256(&self) -> &str {
        &self.source_sha256
    }
    pub(super) fn target_sha256(&self) -> &str {
        &self.target_sha256
    }
    pub(super) fn qualifier_sha256(&self) -> &str {
        &self.qualifier_sha256
    }
    pub(super) fn install_id(&self) -> &str {
        &self.install_id
    }
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl<'a> VerifiedPair<'a> {
    pub(super) fn summary(&self) -> VerifiedProofSummary {
        VerifiedProofSummary {
            job_id: self.job.to_owned(),
            source_sha256: self.pair.source.clone(),
            target_sha256: self.pair.target.clone(),
            qualifier_sha256: self.pair.qualifier.clone(),
            install_id: format!("{}:{}", self.install.0, self.install.1),
            epoch: self.live.epoch,
        }
    }
}

#[cfg(test)]
impl<'a> VerifiedPair<'a> {
    pub(super) fn job_id(&self) -> &str {
        self.job
    }
    pub(super) fn source_sha256(&self) -> &str {
        &self.pair.source
    }
    pub(super) fn target_sha256(&self) -> &str {
        &self.pair.target
    }
    pub(super) fn qualifier_sha256(&self) -> &str {
        &self.pair.qualifier
    }
    pub(super) fn install_id(&self) -> String {
        format!("{}:{}", self.install.0, self.install.1)
    }
    pub(super) fn epoch(&self) -> u64 {
        self.live.epoch
    }
}

#[cfg(test)]
impl LiveAttempt {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_test(
        job_id: String,
        instance: String,
        config_path: PathBuf,
        config_file: &File,
        business_store_file: &File,
        source_lifetime_id: u64,
        source_sha256: String,
        source_vnode: File,
        worker_lifetime_id: u64,
        worker_sha256: String,
        worker_vnode: File,
        launch_layout: crate::service_manager::ServiceLayout,
        launched_generation: String,
        epoch: u64,
    ) -> Check<Self> {
        Ok(Self {
            job_id,
            instance,
            config_path,
            install: object(config_file)?,
            store: object(business_store_file)?,
            source_process: RunningImage {
                process_lifetime_id: source_lifetime_id,
                loaded_artifact_sha256: source_sha256,
                vnode: source_vnode,
            },
            worker_process: RunningImage {
                process_lifetime_id: worker_lifetime_id,
                loaded_artifact_sha256: worker_sha256,
                vnode: worker_vnode,
            },
            launch_layout,
            launched_generation,
            epoch,
        })
    }
}

#[cfg(test)]
impl ActiveAttempt {
    pub(super) fn for_test(job_id: String, config_file: &File, epoch: u64) -> Check<Self> {
        Ok(Self {
            job_id,
            install: object(config_file)?,
            epoch,
        })
    }
}

#[cfg(test)]
pub(super) fn verify_after_sigstore_for_test<'a>(
    source_manifest: &[u8],
    target_manifest: &[u8],
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let parse = |bytes: &[u8], tag: &str| -> Check<AuthenticRelease> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| Refusal::ReleaseTrust)?;
        let plan = parse_release_plan(&value, PLATFORM).map_err(|_| Refusal::ReleaseTrust)?;
        if plan.tag != tag {
            return Err(Refusal::ReleaseTrust);
        }
        Ok(AuthenticRelease {
            plan,
            value,
            manifest_digest: sha256_bytes(bytes),
        })
    };
    let s = parse(source_manifest, "v1.4.1")?;
    let t = parse(target_manifest, "v1.5.0")?;
    bind(qualify(&s, &t, qualification)?, live, active, disk, job)
}

fn bind<'a>(
    pair: QualifiedPair,
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let live = live.ok_or(Refusal::UnknownOwner)?;
    let active = active.ok_or(Refusal::Attempt)?;
    if active.job_id != job.job_id || active.install != live.install || active.epoch != live.epoch {
        return Err(Refusal::Attempt);
    }
    if !valid_job_id(&job.job_id)
        || job.job_id != live.job_id
        || live.epoch == 0
        || job.state != "queued"
        || job.version != "1.5.0"
        || job.target != PLATFORM
        || job.asset_name != pair.asset_name
        || job.sha256 != pair.target
        || job.state_schema_source != pair.schema
        || job.state_schema_target != pair.schema
        || Path::new(&job.binary_path)
            != disk
                .config_path
                .join("update/jobs")
                .join(&job.job_id)
                .join("herdr-mcp-candidate")
    {
        return Err(Refusal::Attempt);
    }
    let generation = format!("rust-{}", &pair.source[..16]);
    if live.instance != disk.instance
        || live.config_path != disk.config_path
        || disk.generation != generation
        || live.launched_generation != generation
        || disk.layout != crate::service_manager::ServiceLayout::SplitCandidateV1
        || live.launch_layout != disk.layout
        || object(disk.config)? != live.install
        || object(disk.business_store)? != live.store
        || live.source_process.process_lifetime_id == 0
        || live.worker_process.process_lifetime_id == 0
        || live.source_process.process_lifetime_id == live.worker_process.process_lifetime_id
        || live.source_process.loaded_artifact_sha256 != pair.source
        || live.worker_process.loaded_artifact_sha256 != pair.target
        || object(disk.installed)? != object(&live.source_process.vnode)?
        || object(disk.staged)? != object(&live.worker_process.vnode)?
    {
        return Err(Refusal::LocalIdentity);
    }
    let local_binding = || {
        named_object(disk.config_path, disk.config)?;
        named_object(&disk.config_path.join("state.db"), disk.business_store)?;
        named_object(Path::new(&job.binary_path), disk.staged)?;
        let current = disk.config_path.join("runtime/current");
        let expected = Path::new("generations").join(&generation);
        if std::fs::read_link(current).map_err(|_| Refusal::LocalIdentity)? != expected {
            return Err(Refusal::LocalIdentity);
        }
        named_object(
            &disk
                .config_path
                .join("runtime")
                .join(expected)
                .join("herdr-mcp"),
            disk.installed,
        )
    };
    local_binding()?;
    verify_image(disk.installed, &pair.source)?;
    verify_image(disk.staged, &pair.target)?;
    local_binding()?;
    Ok(VerifiedPair {
        pair,
        live,
        install: live.install,
        job: &job.job_id,
    })
}
/// Claimed-bridge verifier: failure can yield only a refusal, never generic install.
/// Not wired into the legacy production worker.
pub(super) fn verify_claimed<'a>(
    s: Envelope<'_>,
    t: Envelope<'_>,
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let s = authenticate(&s, "v1.4.1")?;
    let t = authenticate(&t, "v1.5.0")?;
    bind(qualify(&s, &t, qualification)?, live, active, disk, job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::symlink;

    fn manifest(version: &str, commit: &str, bytes: &[u8]) -> Value {
        let c = crate::contract::identity().unwrap();
        let tag = format!("v{version}");
        let name = format!("herdr-mcp-{version}-{PLATFORM}");
        json!({"schema_version": release_trust::MANIFEST_SCHEMA_VERSION,
          "product":"herdr-mcp","state_schema":crate::state_store::SCHEMA_VERSION,"version":version,"tag":tag,
          "release_identity":{"tag":tag,"source_commit":commit,"source_ref":format!("refs/tags/{tag}")},
          "repository_identity":{"repository":release_trust::RELEASE_REPOSITORY,"repository_id":release_trust::RELEASE_REPOSITORY_ID},
          "provenance":{"predicate_type":release_trust::SLSA_PROVENANCE_V1,"attestation":release_trust::GITHUB_ARTIFACT_ATTESTATION,
              "bundle_media_type":release_trust::SIGSTORE_BUNDLE_V03,"workflow":release_trust::RELEASE_WORKFLOW,
              "workflow_name":release_trust::RELEASE_WORKFLOW_NAME,"issuer":release_trust::RELEASE_ISSUER,"runner_environment":release_trust::RELEASE_RUNNER_ENVIRONMENT},
          "contract":{"epoch":c.epoch,"hash":c.hash,"tool_count":c.tool_count},
          "assets":[{"name":name,"target":PLATFORM,"size":bytes.len(),"sha256":sha256_bytes(bytes),
              "url":format!("https://github.com/{}/releases/download/{tag}/{name}",release_trust::RELEASE_REPOSITORY)}]
        })
    }
    const A: &[u8] = b"isolated old artifact";
    const B: &[u8] = b"isolated new artifact";
    struct Claims {
        s: Value,
        t: Value,
        q: Value,
    }
    impl Claims {
        fn new() -> Self {
            let s = manifest("1.4.1", STOCK, A);
            let mut t = manifest("1.5.0", &"b".repeat(40), B);
            let q = json!({"profile":"stock-1.4.1-split-v1","platform":PLATFORM,"source_sha256":sha256_bytes(A),"target_sha256":sha256_bytes(B),
                "state_schema":crate::state_store::SCHEMA_VERSION,"control_hash":crate::contract::identity().unwrap().hash,
                "data":"bidirectional-same-store-no-rewind","auth":"existing-broker-identity-no-prompt","layout":"split-candidate-no-host-migration",
                "link":"preserve-existing-owner-and-credentials"});
            t["legacy_compatible_pairs"] = json!([{"platform":PLATFORM,"source_commit":STOCK,"source_sha256":sha256_bytes(A),"target_sha256":sha256_bytes(B),
                "qualification_sha256":sha256_bytes(&serde_json::to_vec(&q).unwrap())}]);
            Self { s, t, q }
        }
        // Only test-only constructor bypasses external cryptography. Production has no such API.
        fn fixture_verified(v: &Value) -> AuthenticRelease {
            AuthenticRelease {
                plan: parse_release_plan(v, PLATFORM).unwrap(),
                value: v.clone(),
                manifest_digest: sha256_bytes(&serde_json::to_vec(v).unwrap()),
            }
        }
        fn pair(&self) -> Check<QualifiedPair> {
            qualify(
                &Self::fixture_verified(&self.s),
                &Self::fixture_verified(&self.t),
                &serde_json::to_vec(&self.q).unwrap(),
            )
        }
    }
    #[test]
    fn legacy_pair_raw_manifest_or_attestation_for_another_subject_cannot_authorize() {
        let c = Claims::new();
        let b = serde_json::to_vec(&c.t).unwrap();
        let unrelated = include_bytes!("../../testdata/github-attestation-alpha3.json");
        for (ma, ba) in [
            (b"".as_slice(), unrelated.as_slice()),
            (unrelated.as_slice(), unrelated.as_slice()),
        ] {
            assert!(matches!(
                authenticate(
                    &Envelope {
                        bytes: &b,
                        manifest_attestation: ma,
                        binary_attestation: ba
                    },
                    "v1.5.0"
                ),
                Err(Refusal::ReleaseTrust)
            ));
        }
    }
    #[test]
    fn legacy_pair_same_schema_and_signed_but_wrong_qualification_are_rejected() {
        let mut c = Claims::new();
        let accepted = c.pair().unwrap();
        assert_eq!(accepted.source, sha256_bytes(A));
        assert_eq!(accepted.target, sha256_bytes(B));
        assert_ne!(accepted.source_manifest, accepted.target_manifest);
        c.t.as_object_mut()
            .unwrap()
            .remove("legacy_compatible_pairs");
        assert!(matches!(c.pair(), Err(Refusal::MissingPair)));
        let mut c = Claims::new();
        c.s["release_identity"]["source_commit"] = json!("f".repeat(40));
        assert!(matches!(c.pair(), Err(Refusal::Incompatible)));
        let mut c = Claims::new();
        c.t["legacy_compatible_pairs"][0]["target_sha256"] = json!(sha256_bytes(A));
        assert!(matches!(c.pair(), Err(Refusal::Qualification)));
        let mut c = Claims::new();
        c.q["auth"] = json!("unreviewed");
        assert!(matches!(c.pair(), Err(Refusal::Qualification))); // altered evidence outside signed digest
        for key in [
            "data",
            "auth",
            "layout",
            "link",
            "control_hash",
            "state_schema",
        ] {
            let mut c = Claims::new();
            c.q[key] = if key == "state_schema" {
                json!(9)
            } else {
                json!("unsupported")
            };
            c.t["legacy_compatible_pairs"][0]["qualification_sha256"] =
                json!(sha256_bytes(&serde_json::to_vec(&c.q).unwrap()));
            assert!(matches!(c.pair(), Err(Refusal::Qualification)), "{key}"); // even an endorsed unsupported contract
        }
        let mut c = Claims::new();
        let mut rows = c.t["legacy_compatible_pairs"].as_array().unwrap().clone();
        rows.push(rows[0].clone());
        c.t["legacy_compatible_pairs"] = Value::Array(rows);
        assert!(matches!(c.pair(), Err(Refusal::MissingPair)));
    }
    struct Root(PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn legacy_pair_local_handles_job_install_and_attempt_are_bound_without_actions() {
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "herdr-legacy-pair-{}-{}",
            std::process::id(),
            super::super::now_ms_i64()
        ));
        fs::create_dir(&base).unwrap();
        let _cleanup = Root(base.clone());
        let c = Claims::new();
        let generation = format!("rust-{}", &sha256_bytes(A)[..16]);
        let id = "upd-lab-queued-attempt";
        let stage = base
            .join("update/jobs")
            .join(id)
            .join("herdr-mcp-candidate");
        let gen_dir = base.join("runtime/generations").join(&generation);
        fs::create_dir_all(&gen_dir).unwrap();
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        symlink(
            Path::new("generations").join(&generation),
            base.join("runtime/current"),
        )
        .unwrap();
        let old = gen_dir.join("herdr-mcp");
        fs::write(&old, A).unwrap();
        fs::write(&stage, B).unwrap();
        fs::write(
            base.join("state.db"),
            b"business DB sentinel; never opened as SQLite",
        )
        .unwrap();
        fs::write(base.join("state.db-wal"), b"WAL sentinel").unwrap();
        let cfg = File::open(&base).unwrap();
        let store = File::open(base.join("state.db")).unwrap();
        let a = File::open(&old).unwrap();
        let b = File::open(&stage).unwrap();
        let split = crate::service_manager::ServiceLayout::SplitCandidateV1;
        let mut disk = OnDisk {
            instance: "prod-test",
            config_path: &base,
            config: &cfg,
            business_store: &store,
            installed: &a,
            staged: &b,
            layout: split,
            generation: &generation,
        };
        let mut live = LiveAttempt {
            job_id: id.into(),
            instance: "prod-test".into(),
            config_path: base.clone(),
            install: object(&cfg).unwrap(),
            store: object(&store).unwrap(),
            source_process: RunningImage {
                process_lifetime_id: 802,
                loaded_artifact_sha256: sha256_bytes(A),
                vnode: File::open(&old).unwrap(),
            },
            worker_process: RunningImage {
                process_lifetime_id: 923,
                loaded_artifact_sha256: sha256_bytes(B),
                vnode: File::open(&stage).unwrap(),
            },
            launch_layout: split,
            launched_generation: generation.clone(),
            epoch: 12,
        };
        let mut active = ActiveAttempt {
            job_id: id.into(),
            install: live.install,
            epoch: 12,
        };
        let mut job = UpdateJobRecord {
            job_id: id.into(),
            version: "1.5.0".into(),
            target: PLATFORM.into(),
            asset_name: c.pair().unwrap().asset_name,
            sha256: sha256_bytes(B),
            binary_path: stage.to_str().unwrap().into(),
            state_schema_source: crate::state_store::SCHEMA_VERSION,
            state_schema_target: crate::state_store::SCHEMA_VERSION,
            state: "queued".into(),
            worker_pid: None,
            detail: None,
            created_at: 1,
            updated_at: 1,
        };
        macro_rules! run {
            () => {
                bind(c.pair().unwrap(), Some(&live), Some(&active), &disk, &job)
            };
        }
        {
            let ok = run!().unwrap();
            assert_eq!(ok.job, id);
            assert_eq!(ok.install, active.install);
            assert_eq!(ok.live.epoch, 12);
            assert_eq!(
                ok.pair.qualifier,
                c.t["legacy_compatible_pairs"][0]["qualification_sha256"]
                    .as_str()
                    .unwrap()
            );
        }
        assert!(matches!(
            bind(c.pair().unwrap(), None, Some(&active), &disk, &job),
            Err(Refusal::UnknownOwner)
        ));
        assert!(matches!(
            bind(c.pair().unwrap(), Some(&live), None, &disk, &job),
            Err(Refusal::Attempt)
        ));
        live.worker_process.loaded_artifact_sha256 = sha256_bytes(A);
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        live.worker_process.loaded_artifact_sha256 = sha256_bytes(B);
        live.source_process.process_lifetime_id = 923;
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        live.source_process.process_lifetime_id = 802;
        active.epoch += 1;
        assert!(matches!(run!(), Err(Refusal::Attempt)));
        active.epoch -= 1;
        live.instance = "other".into();
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        live.instance = "prod-test".into();
        live.store.1 += 1;
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        live.store.1 -= 1;
        job.job_id.push('z');
        assert!(matches!(run!(), Err(Refusal::Attempt)));
        job.job_id.pop();
        job.state = "succeeded".into();
        assert!(matches!(run!(), Err(Refusal::Attempt)));
        job.state = "queued".into();
        job.state_schema_target += 1;
        assert!(matches!(run!(), Err(Refusal::Attempt)));
        job.state_schema_target -= 1;
        disk.layout = crate::service_manager::ServiceLayout::SingleHostAppV1;
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        disk.layout = split;
        live.launched_generation.push('x');
        assert!(matches!(run!(), Err(Refusal::LocalIdentity)));
        live.launched_generation.pop();
        job.sha256 = sha256_bytes(A);
        assert!(matches!(run!(), Err(Refusal::Attempt)));
        job.sha256 = sha256_bytes(B);
        fs::write(&old, b"other source build").unwrap();
        assert!(matches!(run!(), Err(Refusal::ImageChanged)));
        fs::write(&old, A).unwrap();
        fs::write(&stage, b"different target bytes").unwrap();
        assert!(matches!(run!(), Err(Refusal::ImageChanged)));
        fs::write(&stage, B).unwrap();
        fs::rename(&stage, stage.with_extension("previous")).unwrap();
        fs::write(&stage, B).unwrap();
        assert!(matches!(run!(), Err(Refusal::LocalIdentity))); // same content, different named inode
        assert_eq!(
            fs::read(base.join("state.db")).unwrap(),
            b"business DB sentinel; never opened as SQLite"
        );
        assert_eq!(
            fs::read(base.join("state.db-wal")).unwrap(),
            b"WAL sentinel"
        );
        assert!(!base.join("state.db-shm").exists());
        assert!(!base.join("state.db-journal").exists());
        assert_eq!(
            fs::read_link(base.join("runtime/current")).unwrap(),
            Path::new("generations").join(generation)
        );
    }
}
