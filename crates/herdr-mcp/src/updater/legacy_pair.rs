//! Candidate-only verification boundary. No caller in service install, updater dispatch,
//! or release generation until the release and platform evidence actually exist.
use super::{
    ATTESTATION_MAX_BYTES, BINARY_MAX_BYTES, release_plan::parse_release_plan, sha256_bytes,
    valid_job_id, valid_sha256,
};
use crate::{release_trust, updater_store::UpdateJobRecord};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

const QUALIFIED_BRIDGE_PLATFORMS: &[&str] = &["aarch64-apple-darwin"];
const STOCK: &str = "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03";
pub(super) const STOCK_1_4_1_ARM64_SHA256: &str =
    "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c";
const MANIFEST: &str = "runtime-manifest.json";
const LEGACY_MANIFEST: &str = "release-manifest.json";
const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
pub(super) const QUALIFICATION_MAX_BYTES: usize = 128 * 1024;

#[cfg(test)]
thread_local! {
    static TEST_STOCK_1_4_1_ARM64_SHA256: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn with_test_stock_1_4_1_sha256<T>(sha256: &str, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<String>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_STOCK_1_4_1_ARM64_SHA256.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let previous =
        TEST_STOCK_1_4_1_ARM64_SHA256.with(|slot| slot.borrow_mut().replace(sha256.to_owned()));
    let _reset = Reset(previous);
    run()
}

pub(super) fn is_stock_legacy_source_sha256(platform: &str, sha256: Option<&str>) -> bool {
    if platform != "aarch64-apple-darwin" {
        return false;
    }
    let Some(sha256) = sha256 else {
        return false;
    };
    #[cfg(test)]
    if let Some(matched) = TEST_STOCK_1_4_1_ARM64_SHA256.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|expected| sha256 == expected.as_str())
    }) {
        return matched;
    }
    sha256 == STOCK_1_4_1_ARM64_SHA256
}

pub(super) fn compiled_bridge_target_version() -> &'static str {
    crate::runtime_meta::runtime_version()
}

/// Strict SemVer 2.0.0 admission for `1.5.x | 1.6.x`, matching
/// `scripts/build-rust-release-manifest.mjs`'s `isLegacyBridgeTargetVersion`.
pub(super) fn is_legacy_bridge_target_version(version: &str) -> bool {
    semver::Version::parse(version)
        .is_ok_and(|parsed| parsed.major == 1 && matches!(parsed.minor, 5 | 6))
}

pub(super) fn admitted_bridge_target_version(version: &str) -> Option<&str> {
    is_legacy_bridge_target_version(version).then_some(version)
}

pub(super) fn is_bridge_qualified_platform(platform: &str) -> bool {
    QUALIFIED_BRIDGE_PLATFORMS.contains(&platform)
}

pub(super) fn qualification_asset_name(version: &str, platform: &str) -> String {
    format!("legacy-pair-qualification-{version}-{platform}.json")
}

pub(super) fn qualification_asset_url(
    identity: &release_trust::ReleaseIdentity,
    asset_name: &str,
) -> Check<url::Url> {
    if !super::valid_asset_name(asset_name) {
        return Err(Refusal::Qualification);
    }
    url::Url::parse(&format!(
        "https://github.com/{}/releases/download/{}/{}",
        identity.repository, identity.tag, asset_name
    ))
    .map_err(|_| Refusal::Qualification)
}

pub(super) fn verify_qualification_bytes(bytes: &[u8], expected_sha256: &str) -> Check<()> {
    if bytes.is_empty()
        || bytes.len() > QUALIFICATION_MAX_BYTES
        || !valid_sha256(expected_sha256)
        || sha256_bytes(bytes) != expected_sha256
    {
        return Err(Refusal::Qualification);
    }
    Ok(())
}

fn valid_git_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_platform_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.contains('-')
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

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

/// Exact manifest bytes + attestation for read-only bridge classification; never authorizes a bridge.
pub(super) struct ManifestEnvelope<'a> {
    pub(super) manifest_name: &'a str,
    pub(super) bytes: &'a [u8],
    pub(super) manifest_attestation: &'a [u8],
}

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
fn authenticate(e: &Envelope<'_>, platform: &str, tag: &str) -> Check<AuthenticRelease> {
    if !valid_platform_name(platform)
        || e.bytes.is_empty()
        || e.bytes.len() > MANIFEST_MAX_BYTES
        || [e.manifest_attestation, e.binary_attestation]
            .iter()
            .any(|a| a.is_empty() || a.len() > ATTESTATION_MAX_BYTES)
    {
        return Err(Refusal::ReleaseTrust);
    }
    let value = serde_json::from_slice(e.bytes).map_err(|_| Refusal::ReleaseTrust)?;
    let plan = parse_release_plan(&value, platform).map_err(|_| Refusal::ReleaseTrust)?;
    if plan.tag != tag || plan.asset.target != platform {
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
    #[serde(default)]
    qualification_asset: Option<String>,
    qualification_sha256: String,
}
struct ValidatedDeclaration {
    platform: String,
    source_commit: String,
    source_sha256: String,
    target_sha256: String,
    qualification_asset: String,
    qualification_sha256: String,
}
fn parse_declarations(
    manifest_value: &serde_json::Value,
    manifest_version: &str,
) -> Check<Option<Vec<ValidatedDeclaration>>> {
    let Some(raw_pairs) = manifest_value.get("legacy_compatible_pairs") else {
        return Ok(None);
    };
    let Some(rows) = raw_pairs.as_array() else {
        return Err(Refusal::MissingPair);
    };
    let mut validated = Vec::with_capacity(rows.len());
    let mut seen_commits = HashSet::new();
    let mut seen_sources = HashSet::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err(Refusal::MissingPair);
        };
        if let Some(asset_val) = obj.get("qualification_asset")
            && !asset_val.is_string()
        {
            return Err(Refusal::MissingPair);
        }
        let decl: Declaration =
            serde_json::from_value(row.clone()).map_err(|_| Refusal::MissingPair)?;
        if !valid_platform_name(&decl.platform)
            || !valid_git_sha(&decl.source_commit)
            || !valid_sha256(&decl.source_sha256)
            || !valid_sha256(&decl.target_sha256)
            || !valid_sha256(&decl.qualification_sha256)
        {
            return Err(Refusal::MissingPair);
        }
        let expected_asset = qualification_asset_name(manifest_version, &decl.platform);
        let qualification_asset = match decl.qualification_asset {
            Some(asset) => {
                if asset != expected_asset || !super::valid_asset_name(&asset) {
                    return Err(Refusal::MissingPair);
                }
                asset
            }
            None => expected_asset,
        };
        if !seen_commits.insert((decl.platform.clone(), decl.source_commit.clone()))
            || !seen_sources.insert((decl.platform.clone(), decl.source_sha256.clone()))
        {
            return Err(Refusal::MissingPair);
        }
        validated.push(ValidatedDeclaration {
            platform: decl.platform,
            source_commit: decl.source_commit,
            source_sha256: decl.source_sha256,
            target_sha256: decl.target_sha256,
            qualification_asset,
            qualification_sha256: decl.qualification_sha256,
        });
    }
    Ok(Some(validated))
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
    platform: String,
    target_version: String,
    source: String,
    target: String,
    #[cfg_attr(not(test), allow(dead_code))]
    source_manifest: String,
    #[cfg_attr(not(test), allow(dead_code))]
    target_manifest: String,
    asset_name: String,
    #[allow(dead_code)]
    qualification_asset: String,
    qualifier: String,
    schema: i64,
}
fn qualify(
    s: &AuthenticRelease,
    t: &AuthenticRelease,
    evidence: &[u8],
    expected_target_version: &str,
) -> Check<QualifiedPair> {
    let expected_contract = crate::contract::identity().map_err(|_| Refusal::Incompatible)?;
    qualify_for_contract(s, t, evidence, expected_target_version, &expected_contract)
}

fn qualify_for_contract(
    s: &AuthenticRelease,
    t: &AuthenticRelease,
    evidence: &[u8],
    expected_target_version: &str,
    expected_contract: &crate::contract::ContractIdentity,
) -> Check<QualifiedPair> {
    let Some(expected_version) = admitted_bridge_target_version(expected_target_version) else {
        return Err(Refusal::Incompatible);
    };
    let expected_tag = format!("v{expected_version}");
    let platform = s.plan.asset.target.as_str();
    if s.plan.tag != "v1.4.1"
        || s.plan.identity.source_commit != STOCK
        || t.plan.tag != expected_tag
        || t.plan.version.to_string() != expected_version
        || !valid_platform_name(platform)
        || t.plan.asset.target != platform
        || s.plan.asset.sha256 == t.plan.asset.sha256
        || s.plan.state_schema_migration.is_some()
        || t.plan.state_schema_migration.is_some()
        || s.plan.contract != t.plan.contract
        || s.plan.contract != *expected_contract
        || s.value["state_schema"].as_i64() != Some(crate::state_store::SCHEMA_VERSION)
        || t.value["state_schema"] != s.value["state_schema"]
    {
        return Err(Refusal::Incompatible);
    }
    let rows =
        parse_declarations(&t.value, &t.plan.version.to_string())?.ok_or(Refusal::MissingPair)?;
    let mut matching = rows
        .into_iter()
        .filter(|r| r.platform == platform && r.source_commit == STOCK);
    let row = matching.next().ok_or(Refusal::MissingPair)?;
    if matching.next().is_some() {
        return Err(Refusal::MissingPair);
    }
    if !is_bridge_qualified_platform(platform)
        || row.source_sha256 != s.plan.asset.sha256
        || row.target_sha256 != t.plan.asset.sha256
    {
        return Err(Refusal::Qualification);
    }
    verify_qualification_bytes(evidence, &row.qualification_sha256)?;
    let q: Qualification = serde_json::from_slice(evidence).map_err(|_| Refusal::Qualification)?;
    if q.profile != "stock-1.4.1-split-v1"
        || q.platform != platform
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
        platform: platform.to_owned(),
        target_version: expected_version.to_owned(),
        source: row.source_sha256,
        target: row.target_sha256,
        source_manifest: s.manifest_digest.clone(),
        target_manifest: t.manifest_digest.clone(),
        asset_name: t.plan.asset.name.clone(),
        qualification_asset: row.qualification_asset,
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
        qualification_asset: String,
        qualification_sha256: String,
    },
    DeclaredInvalid(Refusal),
    NotDeclared,
}

fn bind_classification_manifest(
    value: serde_json::Value,
    manifest_digest: String,
    platform: &str,
    expected_tag: &str,
    expected_asset_name: &str,
    expected_target_sha256: &str,
    expected_size: Option<u64>,
) -> Check<VerifiedTargetManifest> {
    if !valid_platform_name(platform)
        || !super::valid_asset_name(expected_asset_name)
        || !valid_sha256(expected_target_sha256)
    {
        return Err(Refusal::ReleaseTrust);
    }
    let plan = parse_release_plan(&value, platform).map_err(|_| Refusal::ReleaseTrust)?;
    if plan.tag != expected_tag
        || plan.asset.target != platform
        || plan.asset.name != expected_asset_name
        || plan.asset.sha256 != expected_target_sha256
        || expected_size.is_some_and(|size| plan.asset.size != size)
    {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(VerifiedTargetManifest {
        value,
        plan,
        manifest_digest,
    })
}

pub(super) fn authenticate_manifest_for_classification_with<Verify>(
    e: &ManifestEnvelope<'_>,
    platform: &str,
    expected_tag: &str,
    expected_asset_name: &str,
    expected_target_sha256: &str,
    expected_size: Option<u64>,
    verify_attestation: Verify,
) -> Check<VerifiedTargetManifest>
where
    Verify: Fn(&[u8], &str, &str, &release_trust::ReleaseIdentity) -> Result<(), String>,
{
    if (e.manifest_name != MANIFEST && e.manifest_name != LEGACY_MANIFEST)
        || e.bytes.is_empty()
        || e.bytes.len() > MANIFEST_MAX_BYTES
        || e.manifest_attestation.is_empty()
        || e.manifest_attestation.len() > ATTESTATION_MAX_BYTES
    {
        return Err(Refusal::ReleaseTrust);
    }
    let value: serde_json::Value =
        serde_json::from_slice(e.bytes).map_err(|_| Refusal::ReleaseTrust)?;
    let digest = sha256_bytes(e.bytes);
    let verified = bind_classification_manifest(
        value,
        digest,
        platform,
        expected_tag,
        expected_asset_name,
        expected_target_sha256,
        expected_size,
    )?;
    verify_attestation(
        e.manifest_attestation,
        e.manifest_name,
        &verified.manifest_digest,
        &verified.plan.identity,
    )
    .map_err(|_| Refusal::ReleaseTrust)?;
    Ok(verified)
}

pub(super) fn authenticate_manifest_for_classification(
    e: &ManifestEnvelope<'_>,
    platform: &str,
    expected_tag: &str,
    expected_asset_name: &str,
    expected_target_sha256: &str,
    expected_size: Option<u64>,
) -> Check<VerifiedTargetManifest> {
    authenticate_manifest_for_classification_with(
        e,
        platform,
        expected_tag,
        expected_asset_name,
        expected_target_sha256,
        expected_size,
        release_trust::verify_github_attestations,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_cached_target_manifest_for_classification_with<Verify>(
    config_dir: &Path,
    platform: &str,
    expected_tag: &str,
    expected_asset_name: &str,
    expected_target_sha256: &str,
    expected_size: Option<u64>,
    now_secs: i64,
    verify_attestation: Verify,
) -> Check<VerifiedTargetManifest>
where
    Verify: Fn(&[u8], &str, &str, &release_trust::ReleaseIdentity) -> Result<(), String>,
{
    let cached = super::release_plan::load_verified_cached_manifest_for_tag_with(
        config_dir,
        expected_tag,
        now_secs,
        verify_attestation,
    )
    .map_err(|_| Refusal::ReleaseTrust)?;
    let verified = bind_classification_manifest(
        cached.value,
        cached.manifest_sha256,
        platform,
        expected_tag,
        expected_asset_name,
        expected_target_sha256,
        expected_size,
    )?;
    if verified.plan.identity != cached.identity {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(verified)
}

pub(super) fn load_cached_target_manifest_for_classification(
    config_dir: &Path,
    platform: &str,
    expected_tag: &str,
    expected_asset_name: &str,
    expected_target_sha256: &str,
    expected_size: Option<u64>,
    now_secs: i64,
) -> Check<VerifiedTargetManifest> {
    load_cached_target_manifest_for_classification_with(
        config_dir,
        platform,
        expected_tag,
        expected_asset_name,
        expected_target_sha256,
        expected_size,
        now_secs,
        release_trust::verify_github_attestations,
    )
}

#[allow(dead_code)]
pub(super) fn authenticate_target_manifest_for_platform(
    e: &Envelope<'_>,
    platform: &str,
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    let auth = authenticate(e, platform, expected_tag)?;
    if auth.plan.asset.sha256 != expected_target_sha256 {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(VerifiedTargetManifest {
        value: auth.value,
        plan: auth.plan,
        manifest_digest: auth.manifest_digest,
    })
}

#[allow(dead_code)]
pub(super) fn authenticate_target_manifest(
    e: &Envelope<'_>,
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    let platform = super::current_target().map_err(|_| Refusal::ReleaseTrust)?;
    authenticate_target_manifest_for_platform(e, platform, expected_tag, expected_target_sha256)
}

#[cfg(test)]
pub(super) fn verified_target_manifest_after_sigstore_for_platform_for_test(
    bytes: &[u8],
    platform: &str,
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    if !valid_platform_name(platform) || bytes.is_empty() || bytes.len() > MANIFEST_MAX_BYTES {
        return Err(Refusal::ReleaseTrust);
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Refusal::ReleaseTrust)?;
    let plan = parse_release_plan(&value, platform).map_err(|_| Refusal::ReleaseTrust)?;
    if plan.tag != expected_tag
        || plan.asset.target != platform
        || plan.asset.sha256 != expected_target_sha256
    {
        return Err(Refusal::ReleaseTrust);
    }
    Ok(VerifiedTargetManifest {
        value,
        plan,
        manifest_digest: sha256_bytes(bytes),
    })
}

#[cfg(test)]
pub(super) fn verified_target_manifest_after_sigstore_for_test(
    bytes: &[u8],
    expected_tag: &str,
    expected_target_sha256: &str,
) -> Check<VerifiedTargetManifest> {
    let platform = super::current_target().map_err(|_| Refusal::ReleaseTrust)?;
    verified_target_manifest_after_sigstore_for_platform_for_test(
        bytes,
        platform,
        expected_tag,
        expected_target_sha256,
    )
}

pub(super) fn inspect_target_declaration(
    manifest: &VerifiedTargetManifest,
    expected_platform: &str,
    local_source_sha256: Option<&str>,
) -> TargetBridgeDeclaration {
    if !valid_platform_name(expected_platform) || manifest.plan.asset.target != expected_platform {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::ReleaseTrust);
    }
    let rows = match parse_declarations(&manifest.value, &manifest.plan.version.to_string()) {
        Ok(Some(rows)) => rows,
        Ok(None) => return TargetBridgeDeclaration::NotDeclared,
        Err(refusal) => return TargetBridgeDeclaration::DeclaredInvalid(refusal),
    };
    let platform_rows: Vec<_> = rows
        .into_iter()
        .filter(|row| row.platform == expected_platform)
        .collect();
    if platform_rows.is_empty() {
        return TargetBridgeDeclaration::NotDeclared;
    }
    if platform_rows.iter().any(|row| {
        row.target_sha256 != manifest.plan.asset.sha256 || row.source_sha256 == row.target_sha256
    }) {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::Qualification);
    }
    let Some(source_sha) = local_source_sha256.filter(|sha| valid_sha256(sha)) else {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::LocalIdentity);
    };
    let mut matching = platform_rows
        .into_iter()
        .filter(|row| row.source_sha256 == source_sha);
    let Some(row) = matching.next() else {
        return TargetBridgeDeclaration::NotDeclared;
    };
    if matching.next().is_some() {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::MissingPair);
    }
    if !is_bridge_qualified_platform(&row.platform) {
        return TargetBridgeDeclaration::DeclaredInvalid(Refusal::Qualification);
    }
    TargetBridgeDeclaration::Declared {
        target: row.platform,
        source_commit: row.source_commit,
        source_sha256: row.source_sha256,
        target_sha256: row.target_sha256,
        qualification_asset: row.qualification_asset,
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
#[allow(dead_code)]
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

fn lifetime_id_u64(lifetime: crate::platform_observe_macos::LifetimeId) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(lifetime.pid.to_le_bytes());
    hasher.update(lifetime.started.seconds.to_le_bytes());
    hasher.update(lifetime.started.micros.to_le_bytes());
    let digest = hasher.finalize();
    let raw = u64::from_le_bytes(digest[..8].try_into().expect("8-byte prefix"));
    if raw == 0 { 1 } else { raw }
}

impl LiveAttempt {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_platform_observations(
        job_id: String,
        instance: String,
        config_path: PathBuf,
        config_file: &File,
        business_store_file: &File,
        source_sample_1: &crate::platform_observe_macos::ProcessObservation,
        source_sample_2: &crate::platform_observe_macos::ProcessObservation,
        source_sha256: String,
        source_file: &File,
        worker_sample_1: &crate::platform_observe_macos::ProcessObservation,
        worker_sample_2: &crate::platform_observe_macos::ProcessObservation,
        worker_sha256: String,
        worker_file: &File,
        launch_layout: crate::service_manager::ServiceLayout,
        launched_generation: String,
        epoch: u64,
    ) -> Check<Self> {
        if source_sample_1.lifetime != source_sample_2.lifetime
            || !source_sample_1
                .text_vnode
                .is_same_object(source_sample_2.text_vnode)
            || worker_sample_1.lifetime != worker_sample_2.lifetime
            || !worker_sample_1
                .text_vnode
                .is_same_object(worker_sample_2.text_vnode)
            || source_sample_1.lifetime == worker_sample_1.lifetime
            || source_sample_1.uid != worker_sample_1.uid
        {
            return Err(Refusal::UnknownOwner);
        }
        if !valid_job_id(&job_id) || epoch == 0 {
            return Err(Refusal::Attempt);
        }
        if !valid_sha256(&source_sha256) || !valid_sha256(&worker_sha256) {
            return Err(Refusal::LocalIdentity);
        }
        let source_open = crate::platform_observe_macos::vnode_id_of_open_file(source_file)
            .map_err(|_| Refusal::LocalIdentity)?;
        let worker_open = crate::platform_observe_macos::vnode_id_of_open_file(worker_file)
            .map_err(|_| Refusal::LocalIdentity)?;
        if !source_sample_1.text_vnode.is_same_object(source_open)
            || !worker_sample_1.text_vnode.is_same_object(worker_open)
        {
            return Err(Refusal::ImageChanged);
        }
        let source_lifetime_id = lifetime_id_u64(source_sample_1.lifetime);
        let mut worker_lifetime_id = lifetime_id_u64(worker_sample_1.lifetime);
        if worker_lifetime_id == source_lifetime_id {
            worker_lifetime_id = worker_lifetime_id.wrapping_add(1).max(1);
        }
        let source_vnode = source_file
            .try_clone()
            .map_err(|_| Refusal::LocalIdentity)?;
        let worker_vnode = worker_file
            .try_clone()
            .map_err(|_| Refusal::LocalIdentity)?;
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

impl ActiveAttempt {
    pub(super) fn from_observed_job(job_id: String, config_file: &File, epoch: u64) -> Check<Self> {
        if !valid_job_id(&job_id) || epoch == 0 {
            return Err(Refusal::Attempt);
        }
        Ok(Self {
            job_id,
            install: object(config_file)?,
            epoch,
        })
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
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_after_sigstore_for_platform_for_test<'a>(
    platform: &str,
    expected_target_version: &str,
    source_manifest: &[u8],
    target_manifest: &[u8],
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    if !valid_platform_name(platform) {
        return Err(Refusal::ReleaseTrust);
    }
    let Some(expected_version) = admitted_bridge_target_version(expected_target_version) else {
        return Err(Refusal::Incompatible);
    };
    let expected_tag = format!("v{expected_version}");
    let parse = |bytes: &[u8], tag: &str| -> Check<AuthenticRelease> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| Refusal::ReleaseTrust)?;
        let plan = parse_release_plan(&value, platform).map_err(|_| Refusal::ReleaseTrust)?;
        if plan.tag != tag || plan.asset.target != platform {
            return Err(Refusal::ReleaseTrust);
        }
        Ok(AuthenticRelease {
            plan,
            value,
            manifest_digest: sha256_bytes(bytes),
        })
    };
    let s = parse(source_manifest, "v1.4.1")?;
    let t = parse(target_manifest, &expected_tag)?;
    bind(
        qualify(&s, &t, qualification, expected_version)?,
        live,
        active,
        disk,
        job,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_after_sigstore_for_test<'a>(
    expected_target_version: &str,
    source_manifest: &[u8],
    target_manifest: &[u8],
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let platform = super::current_target().map_err(|_| Refusal::ReleaseTrust)?;
    verify_after_sigstore_for_platform_for_test(
        platform,
        expected_target_version,
        source_manifest,
        target_manifest,
        qualification,
        live,
        active,
        disk,
        job,
    )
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
        || job.version != pair.target_version
        || job.target != pair.platform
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
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_claimed_for_platform<'a>(
    platform: &str,
    expected_target_version: &str,
    s: Envelope<'_>,
    t: Envelope<'_>,
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let Some(expected_version) = admitted_bridge_target_version(expected_target_version) else {
        return Err(Refusal::Incompatible);
    };
    let expected_tag = format!("v{expected_version}");
    let s = authenticate(&s, platform, "v1.4.1")?;
    let t = authenticate(&t, platform, &expected_tag)?;
    bind(
        qualify(&s, &t, qualification, expected_version)?,
        live,
        active,
        disk,
        job,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_claimed<'a>(
    expected_target_version: &str,
    s: Envelope<'_>,
    t: Envelope<'_>,
    qualification: &[u8],
    live: Option<&'a LiveAttempt>,
    active: Option<&ActiveAttempt>,
    disk: &OnDisk<'_>,
    job: &'a UpdateJobRecord,
) -> Check<VerifiedPair<'a>> {
    let platform = super::current_target().map_err(|_| Refusal::ReleaseTrust)?;
    verify_claimed_for_platform(
        platform,
        expected_target_version,
        s,
        t,
        qualification,
        live,
        active,
        disk,
        job,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::symlink;

    const TEST_ARM64: &str = "aarch64-apple-darwin";
    const TEST_INTEL: &str = "x86_64-apple-darwin";

    fn manifest_for_platforms(version: &str, commit: &str, platforms: &[(&str, &[u8])]) -> Value {
        let c = crate::contract::identity().unwrap();
        let tag = format!("v{version}");
        let assets: Vec<Value> = platforms
            .iter()
            .map(|(platform, bytes)| {
                let name = format!("herdr-mcp-{version}-{platform}");
                json!({
                    "name": name,
                    "target": platform,
                    "size": bytes.len(),
                    "sha256": sha256_bytes(bytes),
                    "url": format!(
                        "https://github.com/{}/releases/download/{tag}/{name}",
                        release_trust::RELEASE_REPOSITORY
                    )
                })
            })
            .collect();
        json!({
            "schema_version": release_trust::MANIFEST_SCHEMA_VERSION,
            "product": "herdr-mcp",
            "state_schema": crate::state_store::SCHEMA_VERSION,
            "version": version,
            "tag": tag,
            "release_identity": {
                "tag": tag,
                "source_commit": commit,
                "source_ref": format!("refs/tags/{tag}")
            },
            "repository_identity": {
                "repository": release_trust::RELEASE_REPOSITORY,
                "repository_id": release_trust::RELEASE_REPOSITORY_ID
            },
            "provenance": {
                "predicate_type": release_trust::SLSA_PROVENANCE_V1,
                "attestation": release_trust::GITHUB_ARTIFACT_ATTESTATION,
                "bundle_media_type": release_trust::SIGSTORE_BUNDLE_V03,
                "workflow": release_trust::RELEASE_WORKFLOW,
                "workflow_name": release_trust::RELEASE_WORKFLOW_NAME,
                "issuer": release_trust::RELEASE_ISSUER,
                "runner_environment": release_trust::RELEASE_RUNNER_ENVIRONMENT
            },
            "contract": {"epoch": c.epoch, "hash": c.hash, "tool_count": c.tool_count},
            "assets": assets
        })
    }

    fn manifest(version: &str, commit: &str, bytes: &[u8]) -> Value {
        manifest_for_platforms(version, commit, &[(TEST_ARM64, bytes)])
    }

    fn qualification_json(platform: &str, source_bytes: &[u8], target_bytes: &[u8]) -> Value {
        json!({
            "profile": "stock-1.4.1-split-v1",
            "platform": platform,
            "source_sha256": sha256_bytes(source_bytes),
            "target_sha256": sha256_bytes(target_bytes),
            "state_schema": crate::state_store::SCHEMA_VERSION,
            "control_hash": crate::contract::identity().unwrap().hash,
            "data": "bidirectional-same-store-no-rewind",
            "auth": "existing-broker-identity-no-prompt",
            "layout": "split-candidate-no-host-migration",
            "link": "preserve-existing-owner-and-credentials"
        })
    }

    const A: &[u8] = b"isolated old artifact";
    const B: &[u8] = b"isolated new artifact";
    const INTEL_A: &[u8] = b"isolated old intel artifact";
    const INTEL_B: &[u8] = b"isolated new intel artifact";

    struct Claims {
        version: String,
        s: Value,
        t: Value,
        q: Value,
    }
    impl Claims {
        fn for_version(version: &str) -> Self {
            let s = manifest("1.4.1", STOCK, A);
            let mut t = manifest(version, &"b".repeat(40), B);
            let q = qualification_json(TEST_ARM64, A, B);
            t["legacy_compatible_pairs"] = json!([{
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_asset": qualification_asset_name(version, TEST_ARM64),
                "qualification_sha256": sha256_bytes(&serde_json::to_vec(&q).unwrap())
            }]);
            Self {
                version: version.to_owned(),
                s,
                t,
                q,
            }
        }
        fn new() -> Self {
            Self::for_version("1.5.0")
        }
        // Only test-only constructor bypasses external cryptography. Production has no such API.
        fn fixture_verified(v: &Value, platform: &str) -> AuthenticRelease {
            AuthenticRelease {
                plan: parse_release_plan(v, platform).unwrap(),
                value: v.clone(),
                manifest_digest: sha256_bytes(&serde_json::to_vec(v).unwrap()),
            }
        }
        fn fixture_verified_for_contract(
            v: &Value,
            platform: &str,
            contract: &crate::contract::ContractIdentity,
        ) -> AuthenticRelease {
            let current = crate::contract::identity().unwrap();
            let mut normalized = v.clone();
            normalized["contract"] = json!({
                "epoch": current.epoch,
                "hash": current.hash,
                "tool_count": current.tool_count,
            });
            let mut plan = parse_release_plan(&normalized, platform).unwrap();
            plan.contract = contract.clone();
            AuthenticRelease {
                plan,
                value: v.clone(),
                manifest_digest: sha256_bytes(&serde_json::to_vec(v).unwrap()),
            }
        }
        fn pair(&self) -> Check<QualifiedPair> {
            qualify(
                &Self::fixture_verified(&self.s, TEST_ARM64),
                &Self::fixture_verified(&self.t, TEST_ARM64),
                &serde_json::to_vec(&self.q).unwrap(),
                &self.version,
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
                    TEST_ARM64,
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
            target: TEST_ARM64.into(),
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

    #[test]
    fn legacy_pair_intel_selects_intel_asset_and_refuses_unqualified_bridge() {
        let arm_q = qualification_json(TEST_ARM64, A, B);
        let arm_q_bytes = serde_json::to_vec(&arm_q).unwrap();
        let intel_q = qualification_json(TEST_INTEL, INTEL_A, INTEL_B);
        let intel_q_bytes = serde_json::to_vec(&intel_q).unwrap();

        let source_multi =
            manifest_for_platforms("1.4.1", STOCK, &[(TEST_ARM64, A), (TEST_INTEL, INTEL_A)]);
        let mut target_arm_only = manifest_for_platforms(
            "1.5.0",
            &"b".repeat(40),
            &[(TEST_ARM64, B), (TEST_INTEL, INTEL_B)],
        );
        target_arm_only["legacy_compatible_pairs"] = json!([{
            "platform": TEST_ARM64,
            "source_commit": STOCK,
            "source_sha256": sha256_bytes(A),
            "target_sha256": sha256_bytes(B),
            "qualification_asset": qualification_asset_name("1.5.0", TEST_ARM64),
            "qualification_sha256": sha256_bytes(&arm_q_bytes)
        }]);
        let target_bytes = serde_json::to_vec(&target_arm_only).unwrap();

        let intel_verified = authenticate_manifest_for_classification_with(
            &ManifestEnvelope {
                manifest_name: MANIFEST,
                bytes: &target_bytes,
                manifest_attestation: br#"{"attestations":[{"bundle":"fixture"}]}"#,
            },
            TEST_INTEL,
            "v1.5.0",
            "herdr-mcp-1.5.0-x86_64-apple-darwin",
            &sha256_bytes(INTEL_B),
            Some(INTEL_B.len() as u64),
            |_, name, sha, _| {
                assert_eq!(name, MANIFEST);
                assert_eq!(sha, sha256_bytes(&target_bytes));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(intel_verified.plan.asset.target, TEST_INTEL);
        assert_eq!(intel_verified.plan.asset.sha256, sha256_bytes(INTEL_B));
        assert_eq!(
            inspect_target_declaration(&intel_verified, TEST_INTEL, Some(&sha256_bytes(INTEL_A)),),
            TargetBridgeDeclaration::NotDeclared
        );

        // Passing the ARM64 binary digest/asset for an Intel host must fail asset binding.
        assert!(matches!(
            authenticate_manifest_for_classification_with(
                &ManifestEnvelope {
                    manifest_name: MANIFEST,
                    bytes: &target_bytes,
                    manifest_attestation: br#"{"attestations":[{"bundle":"fixture"}]}"#,
                },
                TEST_INTEL,
                "v1.5.0",
                "herdr-mcp-1.5.0-aarch64-apple-darwin",
                &sha256_bytes(B),
                Some(B.len() as u64),
                |_, _, _, _| Ok(()),
            ),
            Err(Refusal::ReleaseTrust)
        ));

        // Even a signed Intel bridge declaration must be refused when x86_64-apple-darwin lacks qualification.
        let mut target_with_intel_bridge = target_arm_only.clone();
        target_with_intel_bridge["legacy_compatible_pairs"] = json!([
            {
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_asset": qualification_asset_name("1.5.0", TEST_ARM64),
                "qualification_sha256": sha256_bytes(&arm_q_bytes)
            },
            {
                "platform": TEST_INTEL,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(INTEL_A),
                "target_sha256": sha256_bytes(INTEL_B),
                "qualification_asset": qualification_asset_name("1.5.0", TEST_INTEL),
                "qualification_sha256": sha256_bytes(&intel_q_bytes)
            }
        ]);
        let intel_bridge_bytes = serde_json::to_vec(&target_with_intel_bridge).unwrap();
        let intel_bridge_verified = verified_target_manifest_after_sigstore_for_platform_for_test(
            &intel_bridge_bytes,
            TEST_INTEL,
            "v1.5.0",
            &sha256_bytes(INTEL_B),
        )
        .unwrap();
        assert_eq!(
            inspect_target_declaration(
                &intel_bridge_verified,
                TEST_INTEL,
                Some(&sha256_bytes(INTEL_A)),
            ),
            TargetBridgeDeclaration::DeclaredInvalid(Refusal::Qualification)
        );
        assert!(matches!(
            qualify(
                &Claims::fixture_verified(&source_multi, TEST_INTEL),
                &Claims::fixture_verified(&target_with_intel_bridge, TEST_INTEL),
                &intel_q_bytes,
                "1.5.0",
            ),
            Err(Refusal::Qualification)
        ));
        // Borrowing ARM64 qualification evidence for Intel must also be rejected.
        assert!(matches!(
            qualify(
                &Claims::fixture_verified(&source_multi, TEST_INTEL),
                &Claims::fixture_verified(&target_with_intel_bridge, TEST_INTEL),
                &arm_q_bytes,
                "1.5.0",
            ),
            Err(Refusal::Qualification)
        ));
    }

    #[test]
    fn legacy_pair_malformed_declaration_row_refused_not_filtered_to_not_declared() {
        let base_q = qualification_json(TEST_ARM64, A, B);
        let q_bytes = serde_json::to_vec(&base_q).unwrap();
        let q_sha = sha256_bytes(&q_bytes);
        let valid_arm_row = json!({
            "platform": TEST_ARM64,
            "source_commit": STOCK,
            "source_sha256": sha256_bytes(A),
            "target_sha256": sha256_bytes(B),
            "qualification_asset": qualification_asset_name("1.5.0", TEST_ARM64),
            "qualification_sha256": q_sha
        });

        let malformed_cases = [
            // Missing platform must fail array validation rather than being filtered out.
            json!([{
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_sha256": q_sha
            }]),
            // Invalid hex in source_sha256 must fail rather than mismatching local source.
            json!([{
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": "not-a-sha256",
                "target_sha256": sha256_bytes(B),
                "qualification_sha256": q_sha
            }]),
            // Extra unknown field on a row must be rejected.
            json!([{
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_sha256": q_sha,
                "unexpected": true
            }]),
            // Explicit null or mismatched qualification_asset must be rejected.
            json!([{
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_asset": Value::Null,
                "qualification_sha256": q_sha
            }]),
            json!([{
                "platform": TEST_ARM64,
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(A),
                "target_sha256": sha256_bytes(B),
                "qualification_asset": "wrong-qualification-asset.json",
                "qualification_sha256": q_sha
            }]),
            // A malformed row for another platform must still reject the array as a whole.
            json!([
                valid_arm_row,
                {
                    "platform": TEST_INTEL,
                    "source_sha256": sha256_bytes(INTEL_A),
                    "target_sha256": sha256_bytes(INTEL_B),
                    "qualification_sha256": q_sha
                }
            ]),
        ];

        for (idx, pairs) in malformed_cases.into_iter().enumerate() {
            let mut t = manifest("1.5.0", &"b".repeat(40), B);
            t["legacy_compatible_pairs"] = pairs;
            let bytes = serde_json::to_vec(&t).unwrap();
            let verified = verified_target_manifest_after_sigstore_for_platform_for_test(
                &bytes,
                TEST_ARM64,
                "v1.5.0",
                &sha256_bytes(B),
            )
            .unwrap();
            assert_eq!(
                inspect_target_declaration(&verified, TEST_ARM64, Some(&sha256_bytes(b"ordinary"))),
                TargetBridgeDeclaration::DeclaredInvalid(Refusal::MissingPair),
                "malformed case {idx} must not collapse into NotDeclared"
            );
        }

        // Valid ARM64 bridge declaration with unknown local source must refuse LocalIdentity, not NotDeclared.
        let valid_claims = Claims::new();
        let valid_bytes = serde_json::to_vec(&valid_claims.t).unwrap();
        let valid_verified = verified_target_manifest_after_sigstore_for_platform_for_test(
            &valid_bytes,
            TEST_ARM64,
            "v1.5.0",
            &sha256_bytes(B),
        )
        .unwrap();
        assert_eq!(
            inspect_target_declaration(&valid_verified, TEST_ARM64, None),
            TargetBridgeDeclaration::DeclaredInvalid(Refusal::LocalIdentity)
        );

        // Full qualify also refuses an extra malformed row alongside a valid matching row.
        let mut t_mixed = valid_claims.t.clone();
        t_mixed["legacy_compatible_pairs"] = json!([
            valid_arm_row,
            {
                "source_commit": STOCK,
                "source_sha256": sha256_bytes(INTEL_A),
                "target_sha256": sha256_bytes(INTEL_B),
                "qualification_sha256": q_sha
            }
        ]);
        assert!(matches!(
            qualify(
                &Claims::fixture_verified(&valid_claims.s, TEST_ARM64),
                &Claims::fixture_verified(&t_mixed, TEST_ARM64),
                &q_bytes,
                "1.5.0",
            ),
            Err(Refusal::MissingPair)
        ));
    }

    #[test]
    fn legacy_pair_cached_manifest_classifies_offline_without_binary_attestation() {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "herdr-legacy-pair-cache-{}-{}",
            std::process::id(),
            super::super::now_ms_i64()
        ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Root(root.clone());

        let arm_q = qualification_json(TEST_ARM64, A, B);
        let arm_q_bytes = serde_json::to_vec(&arm_q).unwrap();
        let mut target_manifest = manifest_for_platforms(
            "1.5.0",
            &"b".repeat(40),
            &[(TEST_ARM64, B), (TEST_INTEL, INTEL_B)],
        );
        target_manifest["legacy_compatible_pairs"] = json!([{
            "platform": TEST_ARM64,
            "source_commit": STOCK,
            "source_sha256": sha256_bytes(A),
            "target_sha256": sha256_bytes(B),
            "qualification_asset": qualification_asset_name("1.5.0", TEST_ARM64),
            "qualification_sha256": sha256_bytes(&arm_q_bytes)
        }]);
        let manifest_bytes = serde_json::to_vec(&target_manifest).unwrap();
        let manifest_sha = sha256_bytes(&manifest_bytes);
        let expected_identity =
            release_trust::parse_manifest_identity(&target_manifest, "v1.5.0").unwrap();
        let fake_attestation = br#"{"attestations":[{"bundle":"cached-manifest-fixture"}]}"#;
        let fetched_at = 1_760_000_000;
        let now = fetched_at + 300;

        super::super::release_plan::save_verified_manifest_cache(
            &root,
            crate::config::UpdateChannel::Stable,
            MANIFEST,
            "v1.5.0",
            &manifest_bytes,
            fake_attestation,
            fetched_at,
        )
        .unwrap();

        for (platform, asset_bytes) in [(TEST_ARM64, B), (TEST_INTEL, INTEL_B)] {
            let asset_name = format!("herdr-mcp-1.5.0-{platform}");
            let asset_sha = sha256_bytes(asset_bytes);
            let verified_calls = std::cell::Cell::new(0usize);
            let verified = load_cached_target_manifest_for_classification_with(
                &root,
                platform,
                "v1.5.0",
                &asset_name,
                &asset_sha,
                Some(asset_bytes.len() as u64),
                now,
                |attestation, name, sha, identity| {
                    verified_calls.set(verified_calls.get() + 1);
                    assert_eq!(attestation, fake_attestation);
                    assert_eq!(name, MANIFEST);
                    assert_eq!(sha, manifest_sha);
                    assert_eq!(identity, &expected_identity);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(verified_calls.get(), 1);
            assert_eq!(verified.plan.asset.target, platform);
            assert_eq!(verified.plan.asset.name, asset_name);
            assert_eq!(verified.plan.asset.sha256, asset_sha);
            assert_eq!(
                inspect_target_declaration(
                    &verified,
                    platform,
                    Some(&sha256_bytes(b"ordinary-1.4.2")),
                ),
                TargetBridgeDeclaration::NotDeclared
            );
        }

        // Stale cache, mismatched target digest/size/name, and missing tag fail closed.
        assert!(matches!(
            load_cached_target_manifest_for_classification_with(
                &root,
                TEST_ARM64,
                "v1.5.0",
                "herdr-mcp-1.5.0-aarch64-apple-darwin",
                &sha256_bytes(B),
                Some(B.len() as u64),
                fetched_at + super::super::release_plan::MANIFEST_CACHE_MAX_AGE_SECS + 1,
                |_, _, _, _| Ok(()),
            ),
            Err(Refusal::ReleaseTrust)
        ));
        assert!(matches!(
            load_cached_target_manifest_for_classification_with(
                &root,
                TEST_ARM64,
                "v1.5.0",
                "herdr-mcp-1.5.0-aarch64-apple-darwin",
                &sha256_bytes(A),
                Some(B.len() as u64),
                now,
                |_, _, _, _| Ok(()),
            ),
            Err(Refusal::ReleaseTrust)
        ));
        assert!(matches!(
            load_cached_target_manifest_for_classification_with(
                &root,
                TEST_ARM64,
                "v1.5.0",
                "herdr-mcp-1.5.0-aarch64-apple-darwin",
                &sha256_bytes(B),
                Some(B.len() as u64 + 1),
                now,
                |_, _, _, _| Ok(()),
            ),
            Err(Refusal::ReleaseTrust)
        ));
        assert!(matches!(
            load_cached_target_manifest_for_classification_with(
                &root,
                TEST_ARM64,
                "v1.5.1",
                "herdr-mcp-1.5.1-aarch64-apple-darwin",
                &sha256_bytes(B),
                Some(B.len() as u64),
                now,
                |_, _, _, _| Ok(()),
            ),
            Err(Refusal::ReleaseTrust)
        ));

        // Real release_trust::verify_github_attestations refuses a mismatched Sigstore bundle in cache.
        let wrong_bundle = include_bytes!("../../testdata/github-attestation-alpha3.json");
        super::super::release_plan::save_verified_manifest_cache(
            &root,
            crate::config::UpdateChannel::Stable,
            MANIFEST,
            "v1.5.0",
            &manifest_bytes,
            wrong_bundle,
            fetched_at,
        )
        .unwrap();
        assert!(matches!(
            load_cached_target_manifest_for_classification(
                &root,
                TEST_ARM64,
                "v1.5.0",
                "herdr-mcp-1.5.0-aarch64-apple-darwin",
                &sha256_bytes(B),
                Some(B.len() as u64),
                now,
            ),
            Err(Refusal::ReleaseTrust)
        ));
    }

    #[test]
    fn legacy_pair_target_version_grammar_and_binding() {
        for accepted in [
            "1.5.0",
            "1.5.1",
            "1.5.12",
            "1.5.0-rc.1",
            "1.5.0+build.1",
            "1.5.1-rc.1+build.2",
            "1.5.0+build-1",
            "1.6.0",
            "1.6.1",
            "1.6.12",
            "1.6.0-rc.1",
            "1.6.0+build.1",
            "1.6.1-rc.1+build.2",
            "1.6.0+build-1",
            "1.6.0-0",
            "1.6.0-rc.0",
            "1.6.0-01a",
            "1.6.0+001",
        ] {
            assert!(
                is_legacy_bridge_target_version(accepted),
                "expected {accepted} to be admitted"
            );
            assert_eq!(admitted_bridge_target_version(accepted), Some(accepted));
        }
        for rejected in [
            "1.4.1",
            "1.7.0",
            "1.5",
            "1.5.",
            "1.6",
            "1.6.",
            "1.56.0",
            "1.5.0-",
            "1.5.0+",
            "1.5.0.0",
            "1.5.00",
            "1.6.00",
            "1.6.01",
            "1.6.0-01",
            "1.6.0-rc.01",
            "1.6.0-00",
            "1.6.0-rc..1",
            "1.6.0-.",
            "1.6.0-.rc",
            "1.6.0-rc.",
            "1.6.0+.",
            "1.6.0+a..b",
            "1.6.0+a.",
            "1.6.0+.a",
            "v1.5.0",
            "v1.6.0",
            "1.5.0+a+b",
            "",
        ] {
            assert!(
                !is_legacy_bridge_target_version(rejected),
                "expected {rejected} to be rejected"
            );
            assert_eq!(admitted_bridge_target_version(rejected), None);
        }

        // Single source of truth is runtime_version(); admission depends only on the
        // grammar, so this holds for whatever version this crate is compiled at.
        assert_eq!(
            compiled_bridge_target_version(),
            crate::runtime_meta::runtime_version()
        );
        // A test owner without a pinned version falls back to that same source.
        assert_eq!(
            crate::updater::legacy_worker::owner_expected_target_version(None),
            compiled_bridge_target_version()
        );

        // 1.5.1 and 1.6.0 qualify cleanly when expected_target_version matches.
        let c151 = Claims::for_version("1.5.1");
        let qualified_151 = c151.pair().unwrap();
        assert_eq!(qualified_151.target_version, "1.5.1");
        assert_eq!(
            qualified_151.asset_name,
            "herdr-mcp-1.5.1-aarch64-apple-darwin"
        );
        let c160 = Claims::for_version("1.6.0");
        let qualified_160 = c160.pair().unwrap();
        assert_eq!(qualified_160.target_version, "1.6.0");
        assert_eq!(
            qualified_160.asset_name,
            "herdr-mcp-1.6.0-aarch64-apple-darwin"
        );

        // 1.4.x / 1.7.0 / mismatched expected_target_version fail with Incompatible.
        assert!(matches!(
            Claims::for_version("1.4.2").pair(),
            Err(Refusal::Incompatible)
        ));
        assert!(matches!(
            Claims::for_version("1.7.0").pair(),
            Err(Refusal::Incompatible)
        ));
        assert!(matches!(
            qualify(
                &Claims::fixture_verified(&c151.s, TEST_ARM64),
                &Claims::fixture_verified(&c151.t, TEST_ARM64),
                &serde_json::to_vec(&c151.q).unwrap(),
                "1.5.0",
            ),
            Err(Refusal::Incompatible)
        ));

        // bind() rejects a 1.5.0 job when bound to a 1.5.1 QualifiedPair.
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "herdr-legacy-pair-ver-{}-{}",
            std::process::id(),
            super::super::now_ms_i64()
        ));
        fs::create_dir(&base).unwrap();
        let _cleanup = Root(base.clone());
        let generation = format!("rust-{}", &sha256_bytes(A)[..16]);
        let id = "upd-lab-151-mismatch";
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
        fs::write(base.join("state.db"), b"sentinel").unwrap();
        let cfg = File::open(&base).unwrap();
        let store = File::open(base.join("state.db")).unwrap();
        let a = File::open(&old).unwrap();
        let b = File::open(&stage).unwrap();
        let split = crate::service_manager::ServiceLayout::SplitCandidateV1;
        let disk = OnDisk {
            instance: "prod-test",
            config_path: &base,
            config: &cfg,
            business_store: &store,
            installed: &a,
            staged: &b,
            layout: split,
            generation: &generation,
        };
        let live = LiveAttempt {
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
        let active = ActiveAttempt {
            job_id: id.into(),
            install: live.install,
            epoch: 12,
        };
        let mut job = UpdateJobRecord {
            job_id: id.into(),
            version: "1.5.0".into(),
            target: TEST_ARM64.into(),
            asset_name: qualified_151.asset_name.clone(),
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
        assert!(matches!(
            bind(
                c151.pair().unwrap(),
                Some(&live),
                Some(&active),
                &disk,
                &job
            ),
            Err(Refusal::Attempt)
        ));
        job.version = "1.5.1".into();
        let bound = bind(
            c151.pair().unwrap(),
            Some(&live),
            Some(&active),
            &disk,
            &job,
        )
        .unwrap();
        assert_eq!(bound.pair.target_version, "1.5.1");
    }

    fn manifest_for_contract(
        version: &str,
        commit: &str,
        bytes: &[u8],
        contract: &crate::contract::ContractIdentity,
    ) -> Value {
        let mut value = manifest(version, commit, bytes);
        value["contract"] = json!({
            "epoch": contract.epoch,
            "hash": contract.hash,
            "tool_count": contract.tool_count,
        });
        value
    }

    #[test]
    fn legacy_pair_accepts_generator_produced_qualification_fixture() {
        let fixture_bytes = include_bytes!(
            "../../testdata/legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json"
        );
        let fixture_sha = sha256_bytes(fixture_bytes);
        let stock_source_sha = "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c";
        let previous = crate::contract::previous_identity().unwrap();

        let mut s = manifest_for_contract("1.4.1", STOCK, A, &previous);
        s["assets"][0]["sha256"] = json!(stock_source_sha);

        let mut t = manifest_for_contract("1.5.0", &"b".repeat(40), B, &previous);
        t["legacy_compatible_pairs"] = json!([{
            "platform": TEST_ARM64,
            "source_commit": STOCK,
            "source_sha256": stock_source_sha,
            "target_sha256": sha256_bytes(B),
            "qualification_asset": qualification_asset_name("1.5.0", TEST_ARM64),
            "qualification_sha256": fixture_sha
        }]);

        let s_verified = Claims::fixture_verified_for_contract(&s, TEST_ARM64, &previous);
        let t_verified = Claims::fixture_verified_for_contract(&t, TEST_ARM64, &previous);

        // Production qualify() runs against the current epoch-7 identity and
        // must fail closed on an epoch-6 stock v1.4.1 -> v1.5.0 pair.
        assert!(matches!(
            qualify(&s_verified, &t_verified, fixture_bytes, "1.5.0"),
            Err(Refusal::Incompatible)
        ));

        let qualified =
            qualify_for_contract(&s_verified, &t_verified, fixture_bytes, "1.5.0", &previous)
                .unwrap();
        assert_eq!(qualified.platform, TEST_ARM64);
        assert_eq!(qualified.source, stock_source_sha);
        assert_eq!(qualified.target, sha256_bytes(B));
        assert_eq!(qualified.qualifier, fixture_sha);
        assert_eq!(qualified.schema, crate::state_store::SCHEMA_VERSION);

        // Tampering the generator fixture even with an updated digest must fail closed.
        let mut tampered_value: Value = serde_json::from_slice(fixture_bytes).unwrap();
        tampered_value["extra"] = json!("unexpected");
        let tampered_bytes = serde_json::to_vec(&tampered_value).unwrap();
        t["legacy_compatible_pairs"][0]["qualification_sha256"] =
            json!(sha256_bytes(&tampered_bytes));
        let t_tampered = Claims::fixture_verified_for_contract(&t, TEST_ARM64, &previous);
        assert!(matches!(
            qualify_for_contract(
                &s_verified,
                &t_tampered,
                &tampered_bytes,
                "1.5.0",
                &previous,
            ),
            Err(Refusal::Qualification)
        ));
    }

    #[test]
    fn stock_legacy_source_sha256_matches_pinned_arm64_only() {
        assert!(is_stock_legacy_source_sha256(
            "aarch64-apple-darwin",
            Some(STOCK_1_4_1_ARM64_SHA256)
        ));
        assert!(!is_stock_legacy_source_sha256(
            "x86_64-apple-darwin",
            Some(STOCK_1_4_1_ARM64_SHA256)
        ));
        assert!(!is_stock_legacy_source_sha256(
            "aarch64-apple-darwin",
            Some(&"0".repeat(64))
        ));
        assert!(!is_stock_legacy_source_sha256("aarch64-apple-darwin", None));
    }
}
