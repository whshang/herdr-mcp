//! Release discovery and manifest trust planning for the native updater.
//!
//! This module owns one boundary: turning "which release should this workstation
//! run, and what exactly does the publisher claim about it" into a validated
//! [`ReleasePlan`]. That covers the release index, the tag allowed by the local
//! update channel, and the release manifest contract (schema, product,
//! rollback-compatible state schema, contract identity, repository/tag/asset URL
//! trust) before any artifact is fetched.
//!
//! It deliberately does not own activation. The shared update transport and URL
//! policy, artifact attestation, staging and download, the detached update
//! worker, service lifecycle, major migration, status, and rollback stay in the
//! parent `updater` module; this module consumes those primitives through
//! `super::` instead of duplicating them.
//!
//! Discovery selects the highest channel release when this runtime can admit
//! it. Otherwise it selects the first attested hop on a path to that release
//! and reports the remaining hops as exact commands. It never applies more
//! than one hop.

use super::{
    ATTESTATION_MAX_BYTES, BINARY_MAX_BYTES, current_target, fetch_bounded,
    is_github_rate_limit_error, now_unix_seconds, parse_update_url, sha256_bytes, update_client,
    valid_asset_name, valid_sha256, verify_artifact_attestation,
};
use crate::config::UpdateChannel;
use crate::contract;
use crate::release_trust::{self, ReleaseIdentity};
use crate::state_store::SCHEMA_VERSION;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::blocking::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use url::Url;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/whshang/herdr-mcp/releases?per_page=20";
const RUNTIME_MANIFEST_NAME: &str = "runtime-manifest.json";
const LEGACY_MANIFEST_NAME: &str = "release-manifest.json";
const RELEASES_MAX_BYTES: usize = 1024 * 1024;
const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const MANIFEST_CACHE_SCHEMA_VERSION: u64 = 1;
const MANIFEST_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MANIFEST_CACHE_MAX_AGE_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReleaseAsset {
    pub(super) target: String,
    pub(super) name: String,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) url: Url,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StateSchemaMigration {
    pub(super) from: i64,
    pub(super) to: i64,
    pub(super) reversible: bool,
}

impl StateSchemaMigration {
    pub(super) fn warning(&self) -> String {
        format!(
            concat!(
                "⚠️ This update migrates local state schema {} → {} and cannot be downgraded; ",
                "older versions will refuse the migrated database. ",
                "A state backup is taken before migration; rolling back requires restoring that backup."
            ),
            self.from, self.to
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReleasePlan {
    pub(super) version: Version,
    pub(super) tag: String,
    pub(super) identity: ReleaseIdentity,
    pub(super) contract: contract::ContractIdentity,
    pub(super) state_schema_migration: Option<StateSchemaMigration>,
    pub(super) asset: ReleaseAsset,
}

/// A discovered release that is older than this build on contract identity or
/// state schema. It is classified from the raw manifest because the contract
/// admission below refuses a lower epoch or schema by design.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OlderRelease {
    pub(super) version: Version,
    pub(super) tag: String,
    pub(super) detail: &'static str,
    pub(super) contract_epoch: u32,
    pub(super) state_schema: i64,
}

/// What an older discovered release means to the caller. An operator-requested
/// update keeps refusing it; only the scheduled/automatic path may ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OlderReleasePolicy {
    /// `update apply` / `update check`: an older release is a refusal.
    Refuse,
    /// `update auto`: an older release is a no-op skip (#829).
    SkipInScheduled,
}

/// Result of release discovery: either a plan that passed the contract
/// admission, or an older release the scheduled path may skip.
pub(super) enum ReleaseDiscovery {
    /// Boxed so the large validated plan does not inflate every `Result`.
    Ready(Box<ReleasePlan>),
    Older(OlderRelease),
    /// The highest release is not admissible. `plan` is the one hop to install.
    Bridge {
        plan: Box<ReleasePlan>,
        ladder: UpgradeLadder,
    },
    /// No attested hop leads from this runtime to the highest release.
    Unreachable(UpgradeRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ManifestSource {
    Live,
    Cached { age_secs: i64, fetched_at_secs: i64 },
}

pub(super) struct DiscoveredRelease {
    pub(super) discovery: ReleaseDiscovery,
    pub(super) source: ManifestSource,
}

#[derive(Debug, Clone)]
pub(super) struct VerifiedCachedManifest {
    #[allow(dead_code)]
    pub(super) manifest_name: &'static str,
    pub(super) tag: String,
    pub(super) fetched_at_secs: i64,
    pub(super) age_secs: i64,
    pub(super) value: Value,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(super) manifest_sha256: String,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(super) identity: ReleaseIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedManifestRecord {
    schema_version: u64,
    channel: String,
    manifest_name: String,
    tag: String,
    fetched_at_secs: i64,
    manifest_b64: String,
    attestation_b64: String,
}

pub(super) fn fetch_release_plan(
    manifest_override: Option<&str>,
    channel: UpdateChannel,
    older_release: OlderReleasePolicy,
    cache_config_dir: Option<&Path>,
) -> Result<DiscoveredRelease, String> {
    let client = update_client()?;
    match manifest_override
        .map(str::to_owned)
        .or_else(|| env::var("HERDR_MCP_UPDATE_MANIFEST_URL").ok())
    {
        Some(raw) => {
            let url = parse_update_url(&raw)?;
            let name = release_manifest_name(&url)?;
            let discovery = load_pinned_manifest(&client, url, name, channel, older_release)?;
            Ok(DiscoveredRelease {
                discovery,
                source: ManifestSource::Live,
            })
        }
        None => discover_channel_release_with_cache_fallback(
            cache_config_dir,
            channel,
            older_release,
            now_unix_seconds(),
            || discover_channel_release(&client, channel, older_release, cache_config_dir),
            release_trust::verify_github_attestations,
        ),
    }
}

fn discover_channel_release_with_cache_fallback<Live, Verify>(
    cache_config_dir: Option<&Path>,
    channel: UpdateChannel,
    older_release: OlderReleasePolicy,
    now_secs: i64,
    live_discover: Live,
    verify_attestation: Verify,
) -> Result<DiscoveredRelease, String>
where
    Live: FnOnce() -> Result<ReleaseDiscovery, String>,
    Verify: Fn(&[u8], &str, &str, &ReleaseIdentity) -> Result<(), String>,
{
    match live_discover() {
        Ok(discovery) => Ok(DiscoveredRelease {
            discovery,
            source: ManifestSource::Live,
        }),
        Err(error) if is_github_rate_limit_error(&error) => {
            let Some(config_dir) = cache_config_dir else {
                return Err(error);
            };
            match load_verified_cached_manifest_with(
                config_dir,
                channel,
                older_release,
                now_secs,
                verify_attestation,
            ) {
                Ok(cached) => Ok(cached),
                Err(cache_error) => Err(format!(
                    "{error}; verified local manifest cache unavailable: {cache_error}"
                )),
            }
        }
        Err(error) => Err(error),
    }
}

fn load_pinned_manifest(
    client: &Client,
    manifest_url: Url,
    manifest_name: &'static str,
    channel: UpdateChannel,
    older_release: OlderReleasePolicy,
) -> Result<ReleaseDiscovery, String> {
    let (bytes, value) = fetch_manifest_bytes(client, manifest_url)?;
    if older_release == OlderReleasePolicy::SkipInScheduled
        && let Some(older) = older_release_for_scheduled(&value, channel, false)?
    {
        // Nothing is staged or activated, so the manifest attestation is not
        // verified: there is no artifact to trust yet.
        return Ok(ReleaseDiscovery::Older(older));
    }
    finish_admitted_manifest(client, &bytes, &value, manifest_name, channel, false)
}

/// Classify a discovered release as older than this build before contract
/// admission runs (#829). `update auto` must treat an older Stable release as a
/// no-op: the contract-identity admission refuses a lower epoch or state schema,
/// which is the correct answer for an operator-requested upgrade but must never
/// fail a scheduled run that has nothing to install.
///
/// Only a strictly older identity is classified, and only when neither the
/// epoch nor the schema points forward, so a forward mismatch (a target this
/// build cannot admit) still fails closed in [`parse_release_plan`]. A manifest
/// whose contract or schema is missing or malformed is left to that admission as
/// well, so its canonical error is unchanged.
fn older_release_for_scheduled(
    value: &Value,
    channel: UpdateChannel,
    discovering: bool,
) -> Result<Option<OlderRelease>, String> {
    let (Some(version_text), Some(tag)) = (
        value.get("version").and_then(Value::as_str),
        value.get("tag").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let Ok(version) = Version::parse(version_text) else {
        return Ok(None);
    };
    if tag != format!("v{version}") {
        return Ok(None);
    }
    if discovering && !channel.accepts_version(&version) {
        return Err(format!(
            "discovered release {version} is outside update channel {}",
            channel.as_str()
        ));
    }
    let Some(target) = value.get("contract").and_then(parse_contract_identity) else {
        return Ok(None);
    };
    let Some(target_schema) = value.get("state_schema").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let local = local_contract_identity()?;
    let epoch_older = target.epoch < local.epoch;
    let schema_older = target_schema < SCHEMA_VERSION;
    if !epoch_older && !schema_older {
        return Ok(None);
    }
    if target.epoch > local.epoch || target_schema > SCHEMA_VERSION {
        // Inconsistent identity (older in one dimension, ahead in the other):
        // let the admission reject it instead of silently skipping.
        return Ok(None);
    }
    let detail = match (epoch_older, schema_older) {
        (true, true) => "older_contract_epoch_and_state_schema",
        (true, false) => "older_contract_epoch",
        (false, true) => "older_state_schema",
        (false, false) => unreachable!("classification returned early above"),
    };
    Ok(Some(OlderRelease {
        version,
        tag: tag.to_owned(),
        detail,
        contract_epoch: target.epoch,
        state_schema: target_schema,
    }))
}

fn local_contract_identity() -> Result<contract::ContractIdentity, String> {
    let local = contract::identity()?;
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    let local = super::scheduled_tests::local_contract().unwrap_or(local);
    Ok(local)
}

fn release_manifest_name(url: &Url) -> Result<&'static str, String> {
    match url.path_segments().and_then(Iterator::last) {
        Some(RUNTIME_MANIFEST_NAME) => Ok(RUNTIME_MANIFEST_NAME),
        Some(LEGACY_MANIFEST_NAME) => Ok(LEGACY_MANIFEST_NAME),
        _ => Err(format!(
            "release manifest URL must end in {RUNTIME_MANIFEST_NAME} or {LEGACY_MANIFEST_NAME}"
        )),
    }
}

struct FetchedManifest {
    bytes: Vec<u8>,
    value: Value,
}

fn fetch_manifest_bytes(client: &Client, manifest_url: Url) -> Result<(Vec<u8>, Value), String> {
    let bytes = fetch_bounded(client, manifest_url, MANIFEST_MAX_BYTES, "release manifest")?;
    let value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("release manifest is invalid JSON: {error}"))?;
    Ok((bytes, value))
}

fn manifest_download_url(tag: &str, manifest_name: &str) -> Result<Url, String> {
    parse_update_url(&format!(
        "https://github.com/{}/releases/download/{tag}/{manifest_name}",
        release_trust::RELEASE_REPOSITORY
    ))
}

fn fetch_tagged_manifest(
    client: &Client,
    tag: &str,
    manifest_name: &str,
) -> Result<FetchedManifest, String> {
    let (bytes, value) = fetch_manifest_bytes(client, manifest_download_url(tag, manifest_name)?)?;
    Ok(FetchedManifest { bytes, value })
}

fn attest_fetched_manifest(
    client: &Client,
    fetched: &FetchedManifest,
    tag: &str,
    manifest_name: &str,
) -> Result<Vec<u8>, String> {
    let identity = release_trust::parse_manifest_identity(&fetched.value, tag)?;
    let manifest_sha256 = sha256_bytes(&fetched.bytes);
    verify_artifact_attestation(client, manifest_name, &manifest_sha256, &identity)
}

fn parsed_plan(
    value: &Value,
    channel: UpdateChannel,
    discovering: bool,
) -> Result<ReleasePlan, String> {
    let plan = parse_release_plan(value, current_target()?)?;
    if discovering && !channel.accepts_version(&plan.version) {
        return Err(format!(
            "discovered release {} is outside update channel {}",
            plan.version,
            channel.as_str()
        ));
    }
    Ok(plan)
}

fn finish_admitted_manifest(
    client: &Client,
    bytes: &[u8],
    value: &Value,
    manifest_name: &'static str,
    channel: UpdateChannel,
    discovering: bool,
) -> Result<ReleaseDiscovery, String> {
    let plan = parsed_plan(value, channel, discovering)?;
    let manifest_sha256 = sha256_bytes(bytes);
    let _ = verify_artifact_attestation(client, manifest_name, &manifest_sha256, &plan.identity)?;
    Ok(ReleaseDiscovery::Ready(Box::new(plan)))
}

fn discover_channel_release(
    client: &Client,
    channel: UpdateChannel,
    older_release: OlderReleasePolicy,
    cache_config_dir: Option<&Path>,
) -> Result<ReleaseDiscovery, String> {
    let releases_url = Url::parse(DEFAULT_RELEASES_API_URL)
        .map_err(|_| "default GitHub releases API URL is invalid".to_owned())?;
    let index_bytes = fetch_bounded(
        client,
        releases_url,
        RELEASES_MAX_BYTES,
        "GitHub releases index",
    )?;
    let index: Value = serde_json::from_slice(&index_bytes)
        .map_err(|error| format!("GitHub releases index is invalid JSON: {error}"))?;
    let mut manifest_name = None;
    let mut tagged = Vec::new();
    for name in [RUNTIME_MANIFEST_NAME, LEGACY_MANIFEST_NAME] {
        let found = matching_channel_releases(&index, channel, name)?;
        if !found.is_empty() {
            manifest_name = Some(name);
            tagged = found;
            break;
        }
    }
    let manifest_name = manifest_name.ok_or_else(|| {
        format!(
            "GitHub releases index contains no non-draft semver release with {RUNTIME_MANIFEST_NAME} or {LEGACY_MANIFEST_NAME} for update channel {}",
            channel.as_str()
        )
    })?;
    let mut best_at = 0;
    for (index, (version, _)) in tagged.iter().enumerate().skip(1) {
        if version > &tagged[best_at].0 {
            best_at = index;
        }
    }
    let (highest_version, highest_tag) = tagged[best_at].clone();
    let highest = fetch_tagged_manifest(client, &highest_tag, manifest_name)?;
    if older_release == OlderReleasePolicy::SkipInScheduled
        && let Some(older) = older_release_for_scheduled(&highest.value, channel, true)?
    {
        // Scheduled runs still skip an older highest release before attestation.
        return Ok(ReleaseDiscovery::Older(older));
    }
    // Bridge selection trusts contract claims, so the bytes must be attested
    // before those claims can redirect discovery away from this release.
    let highest_attestation =
        attest_fetched_manifest(client, &highest, &highest_tag, manifest_name)?;
    let local = local_contract_identity()?;
    if admit_release_contract(&highest.value, &local, SCHEMA_VERSION).is_ok()
        || manifest_node(&highest.value).is_none()
    {
        let plan = parsed_plan(&highest.value, channel, true)?;
        if let Some(config_dir) = cache_config_dir
            && !highest_attestation.is_empty()
        {
            let _ = save_verified_manifest_cache(
                config_dir,
                channel,
                manifest_name,
                &highest_tag,
                &highest.bytes,
                &highest_attestation,
                now_unix_seconds(),
            );
        }
        return Ok(ReleaseDiscovery::Ready(Box::new(plan)));
    }

    let mut loaded = vec![IndexedRelease {
        version: highest_version,
        tag: highest_tag,
        manifest_name,
        manifest: highest.value,
    }];
    for (index, (version, tag)) in tagged.iter().enumerate() {
        if index == best_at {
            continue;
        }
        let fetched = fetch_tagged_manifest(client, tag, manifest_name)?;
        let _ = attest_fetched_manifest(client, &fetched, tag, manifest_name)?;
        loaded.push(IndexedRelease {
            version: version.clone(),
            tag: tag.clone(),
            manifest_name,
            manifest: fetched.value,
        });
    }
    let local_version = super::current_version()?;
    match select_reachable_release(&local, SCHEMA_VERSION, &local_version, &loaded)? {
        ReachableChoice::Direct(index) => Ok(ReleaseDiscovery::Ready(Box::new(parsed_plan(
            &loaded[index].manifest,
            channel,
            true,
        )?))),
        ReachableChoice::Bridge { index, ladder } => Ok(ReleaseDiscovery::Bridge {
            plan: Box::new(parsed_plan(&loaded[index].manifest, channel, true)?),
            ladder,
        }),
        ReachableChoice::Unreachable(refusal) => Ok(ReleaseDiscovery::Unreachable(refusal)),
    }
}

fn manifest_cache_path(config_dir: &Path, channel: UpdateChannel) -> PathBuf {
    config_dir
        .join("update")
        .join(format!("manifest-cache-{}.json", channel.as_str()))
}

fn ensure_cache_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("manifest cache directory is not a real directory".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|error| format!("cannot create manifest cache directory: {error}"))?;
        }
        Err(error) => return Err(format!("cannot inspect manifest cache directory: {error}")),
    }
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure manifest cache directory: {error}"))?;
    Ok(())
}

pub(super) fn save_verified_manifest_cache(
    config_dir: &Path,
    channel: UpdateChannel,
    manifest_name: &str,
    tag: &str,
    manifest_bytes: &[u8],
    attestation_bytes: &[u8],
    fetched_at_secs: i64,
) -> Result<PathBuf, String> {
    if manifest_bytes.is_empty()
        || manifest_bytes.len() > MANIFEST_MAX_BYTES
        || attestation_bytes.is_empty()
        || attestation_bytes.len() > ATTESTATION_MAX_BYTES
        || fetched_at_secs <= 0
    {
        return Err("manifest cache record is invalid".to_owned());
    }
    ensure_cache_dir(config_dir)?;
    let update_dir = config_dir.join("update");
    ensure_cache_dir(&update_dir)?;
    let target = manifest_cache_path(config_dir, channel);
    if let Ok(metadata) = fs::symlink_metadata(&target)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err("manifest cache target is not a regular file".to_owned());
    }

    let record = CachedManifestRecord {
        schema_version: MANIFEST_CACHE_SCHEMA_VERSION,
        channel: channel.as_str().to_owned(),
        manifest_name: manifest_name.to_owned(),
        tag: tag.to_owned(),
        fetched_at_secs,
        manifest_b64: STANDARD.encode(manifest_bytes),
        attestation_b64: STANDARD.encode(attestation_bytes),
    };
    let encoded = serde_json::to_vec(&record)
        .map_err(|error| format!("cannot encode manifest cache record: {error}"))?;
    if encoded.len() > MANIFEST_CACHE_MAX_BYTES {
        return Err("manifest cache record exceeds maximum size".to_owned());
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp = update_dir.join(format!(
        ".manifest-cache-{}.tmp-{}-{stamp}",
        channel.as_str(),
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut file = options
        .open(&temp)
        .map_err(|error| format!("cannot create manifest cache temp file: {error}"))?;
    if let Err(error) = file.write_all(&encoded).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write manifest cache temp file: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot commit manifest cache file: {error}"));
    }
    Ok(target)
}

fn read_verified_cached_manifest_for_channel_with<Verify>(
    config_dir: &Path,
    channel: UpdateChannel,
    expected_tag: Option<&str>,
    now_secs: i64,
    verify_attestation: Verify,
) -> Result<VerifiedCachedManifest, String>
where
    Verify: Fn(&[u8], &str, &str, &ReleaseIdentity) -> Result<(), String>,
{
    let update_dir = config_dir.join("update");
    for dir in [config_dir, update_dir.as_path()] {
        let meta = fs::symlink_metadata(dir)
            .map_err(|error| format!("manifest cache directory unavailable: {error}"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("manifest cache directory is not a real directory".to_owned());
        }
    }
    let path = manifest_cache_path(config_dir, channel);
    let meta = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "no cached manifest present".to_owned()
        } else {
            format!("cannot inspect cached manifest: {error}")
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("cached manifest is not a regular file".to_owned());
    }
    if meta.len() > MANIFEST_CACHE_MAX_BYTES as u64 {
        return Err("cached manifest exceeds maximum size".to_owned());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let file = options
        .open(&path)
        .map_err(|error| format!("cannot open cached manifest: {error}"))?;
    let mut raw = Vec::new();
    file.take(MANIFEST_CACHE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|error| format!("cannot read cached manifest: {error}"))?;
    if raw.len() > MANIFEST_CACHE_MAX_BYTES {
        return Err("cached manifest exceeds maximum size".to_owned());
    }

    let record: CachedManifestRecord = serde_json::from_slice(&raw)
        .map_err(|error| format!("cached manifest is invalid JSON: {error}"))?;
    if record.schema_version != MANIFEST_CACHE_SCHEMA_VERSION {
        return Err("unsupported cached manifest schema".to_owned());
    }
    if record.channel != channel.as_str() {
        return Err(format!(
            "cached manifest channel {} does not match requested channel {}",
            record.channel,
            channel.as_str()
        ));
    }
    let manifest_name = match record.manifest_name.as_str() {
        RUNTIME_MANIFEST_NAME => RUNTIME_MANIFEST_NAME,
        LEGACY_MANIFEST_NAME => LEGACY_MANIFEST_NAME,
        _ => return Err("cached manifest name is invalid".to_owned()),
    };
    if record.fetched_at_secs <= 0 || now_secs < record.fetched_at_secs {
        return Err("cached manifest timestamp is invalid or in the future".to_owned());
    }
    let age_secs = now_secs - record.fetched_at_secs;
    if age_secs > MANIFEST_CACHE_MAX_AGE_SECS {
        return Err(format!(
            "cached manifest is stale (age {age_secs}s exceeds max {MANIFEST_CACHE_MAX_AGE_SECS}s)"
        ));
    }
    if let Some(expected) = expected_tag
        && record.tag != expected
    {
        return Err("cached manifest tag does not match requested tag".to_owned());
    }

    let manifest_bytes = STANDARD
        .decode(record.manifest_b64.as_bytes())
        .map_err(|_| "cached manifest payload is invalid base64".to_owned())?;
    if manifest_bytes.is_empty() || manifest_bytes.len() > MANIFEST_MAX_BYTES {
        return Err("cached manifest payload size is invalid".to_owned());
    }
    let attestation_bytes = STANDARD
        .decode(record.attestation_b64.as_bytes())
        .map_err(|_| "cached manifest attestation is invalid base64".to_owned())?;
    if attestation_bytes.is_empty() || attestation_bytes.len() > ATTESTATION_MAX_BYTES {
        return Err("cached manifest is missing a verified attestation bundle".to_owned());
    }

    let value: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("cached release manifest is invalid JSON: {error}"))?;
    let identity = release_trust::parse_manifest_identity(&value, &record.tag)?;
    let manifest_sha256 = sha256_bytes(&manifest_bytes);
    verify_attestation(
        &attestation_bytes,
        manifest_name,
        &manifest_sha256,
        &identity,
    )?;

    Ok(VerifiedCachedManifest {
        manifest_name,
        tag: record.tag,
        fetched_at_secs: record.fetched_at_secs,
        age_secs,
        value,
        manifest_sha256,
        identity,
    })
}

fn load_verified_cached_manifest_with<Verify>(
    config_dir: &Path,
    channel: UpdateChannel,
    older_release: OlderReleasePolicy,
    now_secs: i64,
    verify_attestation: Verify,
) -> Result<DiscoveredRelease, String>
where
    Verify: Fn(&[u8], &str, &str, &ReleaseIdentity) -> Result<(), String>,
{
    let cached = read_verified_cached_manifest_for_channel_with(
        config_dir,
        channel,
        None,
        now_secs,
        verify_attestation,
    )?;

    let source = ManifestSource::Cached {
        age_secs: cached.age_secs,
        fetched_at_secs: cached.fetched_at_secs,
    };
    if older_release == OlderReleasePolicy::SkipInScheduled
        && let Some(older) = older_release_for_scheduled(&cached.value, channel, true)?
    {
        return Ok(DiscoveredRelease {
            discovery: ReleaseDiscovery::Older(older),
            source,
        });
    }
    let plan = parsed_plan(&cached.value, channel, true)?;
    if plan.tag != cached.tag {
        return Err("cached manifest tag mismatch".to_owned());
    }
    Ok(DiscoveredRelease {
        discovery: ReleaseDiscovery::Ready(Box::new(plan)),
        source,
    })
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn load_verified_cached_manifest_for_tag_with<Verify>(
    config_dir: &Path,
    expected_tag: &str,
    now_secs: i64,
    verify_attestation: Verify,
) -> Result<VerifiedCachedManifest, String>
where
    Verify: Fn(&[u8], &str, &str, &ReleaseIdentity) -> Result<(), String>,
{
    let mut last_error = "no verified cached manifest for requested tag".to_owned();
    for channel in [UpdateChannel::Stable, UpdateChannel::Preview] {
        match read_verified_cached_manifest_for_channel_with(
            config_dir,
            channel,
            Some(expected_tag),
            now_secs,
            &verify_attestation,
        ) {
            Ok(cached) => return Ok(cached),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
pub(super) fn load_verified_cached_manifest_for_tag(
    config_dir: &Path,
    expected_tag: &str,
    now_secs: i64,
) -> Result<VerifiedCachedManifest, String> {
    load_verified_cached_manifest_for_tag_with(
        config_dir,
        expected_tag,
        now_secs,
        release_trust::verify_github_attestations,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpgradeStep {
    pub(super) version: String,
    pub(super) tag: String,
    pub(super) command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpgradeLadder {
    pub(super) target_version: String,
    pub(super) target_tag: String,
    pub(super) steps: Vec<UpgradeStep>,
}

impl UpgradeLadder {
    pub(super) fn next_command(&self) -> Option<&str> {
        self.steps.first().map(|step| step.command.as_str())
    }

    pub(super) fn json(&self) -> Value {
        Value::Array(
            self.steps
                .iter()
                .map(|step| {
                    json!({
                        "version": step.version,
                        "tag": step.tag,
                        "command": step.command,
                    })
                })
                .collect(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpgradeRefusal {
    pub(super) target_version: String,
    pub(super) target_tag: String,
    pub(super) local_epoch: u32,
    pub(super) local_schema: i64,
    pub(super) message: String,
    pub(super) next_action: String,
}

/// One release whose manifest bytes were already loaded. `manifest_name` is
/// the asset name used to build an exact `update apply --manifest` command.
struct IndexedRelease {
    version: Version,
    tag: String,
    manifest_name: &'static str,
    manifest: Value,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct NodeKey {
    epoch: u32,
    hash: String,
    tool_count: u32,
    schema: i64,
}

#[derive(Clone)]
struct PathRecord {
    hops: usize,
    last_version: Version,
    path: Vec<usize>,
}

enum ReachableChoice {
    Direct(usize),
    Bridge { index: usize, ladder: UpgradeLadder },
    Unreachable(UpgradeRefusal),
}

fn manifest_node(value: &Value) -> Option<NodeKey> {
    let contract = value.get("contract").and_then(parse_contract_identity)?;
    let schema = value.get("state_schema").and_then(Value::as_i64)?;
    Some(NodeKey {
        epoch: contract.epoch,
        hash: contract.hash,
        tool_count: contract.tool_count,
        schema,
    })
}

fn node_contract(node: &NodeKey) -> contract::ContractIdentity {
    contract::ContractIdentity {
        epoch: node.epoch,
        hash: node.hash.clone(),
        tool_count: node.tool_count,
    }
}

fn hop_command(tag: &str, manifest_name: &str) -> String {
    format!(
        "herdr-mcp update apply --manifest https://github.com/{}/releases/download/{tag}/{manifest_name}",
        release_trust::RELEASE_REPOSITORY
    )
}

fn ladder_for(
    path: &[usize],
    releases: &[IndexedRelease],
    target: &IndexedRelease,
) -> UpgradeLadder {
    UpgradeLadder {
        target_version: target.version.to_string(),
        target_tag: target.tag.clone(),
        steps: path
            .iter()
            .map(|&index| {
                let release = &releases[index];
                UpgradeStep {
                    version: release.version.to_string(),
                    tag: release.tag.clone(),
                    command: hop_command(&release.tag, release.manifest_name),
                }
            })
            .collect(),
    }
}

fn unreachable_refusal(
    local: &contract::ContractIdentity,
    local_schema: i64,
    target: &IndexedRelease,
    target_node: &NodeKey,
) -> UpgradeRefusal {
    let message = format!(
        "no published release admits contract epoch {} state schema {} through to {} (epoch {} state schema {}); refusing to apply",
        local.epoch, local_schema, target.tag, target_node.epoch, target_node.schema
    );
    UpgradeRefusal {
        target_version: target.version.to_string(),
        target_tag: target.tag.clone(),
        local_epoch: local.epoch,
        local_schema,
        message: message.clone(),
        next_action: message,
    }
}

fn path_is_better(
    candidate: &PathRecord,
    current: &PathRecord,
    releases: &[IndexedRelease],
) -> bool {
    if candidate.hops != current.hops {
        return candidate.hops < current.hops;
    }
    let candidate_versions = candidate.path.iter().map(|&index| &releases[index].version);
    let current_versions = current.path.iter().map(|&index| &releases[index].version);
    candidate_versions.cmp(current_versions) == std::cmp::Ordering::Greater
}

/// Choose the release this runtime can install next.
///
/// The highest release is kept when it is admissible. Otherwise the result is
/// the first hop of the shortest attested path to that release. A release that
/// does not change contract identity or state schema is not a hop. When no
/// path exists, nothing is selected.
fn select_reachable_release(
    local: &contract::ContractIdentity,
    local_schema: i64,
    local_version: &Version,
    releases: &[IndexedRelease],
) -> Result<ReachableChoice, String> {
    let target_index = releases
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| left.version.cmp(&right.version))
        .map(|(index, _)| index)
        .ok_or_else(|| "release index has no candidates".to_owned())?;
    let target = &releases[target_index];
    let Some(target_node) = manifest_node(&target.manifest) else {
        return Err("highest release manifest is missing contract or state_schema".to_owned());
    };
    if admit_release_contract(&target.manifest, local, local_schema).is_ok() {
        return Ok(ReachableChoice::Direct(target_index));
    }

    let start = NodeKey {
        epoch: local.epoch,
        hash: local.hash.clone(),
        tool_count: local.tool_count,
        schema: local_schema,
    };
    let mut best = std::collections::HashMap::from([(
        start,
        PathRecord {
            hops: 0,
            last_version: local_version.clone(),
            path: Vec::new(),
        },
    )]);
    for _ in 0..=releases.len() {
        let snapshot = best
            .iter()
            .map(|(node, record)| (node.clone(), record.clone()))
            .collect::<Vec<_>>();
        let mut changed = false;
        for (node, record) in snapshot {
            for (index, release) in releases.iter().enumerate() {
                if release.version <= record.last_version {
                    continue;
                }
                if admit_release_contract(&release.manifest, &node_contract(&node), node.schema)
                    .is_err()
                {
                    continue;
                }
                let Some(next) = manifest_node(&release.manifest) else {
                    continue;
                };
                // Same identity and schema does not move toward a newer contract.
                if next == node {
                    continue;
                }
                let mut path = record.path.clone();
                path.push(index);
                let candidate = PathRecord {
                    hops: record.hops + 1,
                    last_version: release.version.clone(),
                    path,
                };
                let replace = match best.get(&next) {
                    None => true,
                    Some(current) => path_is_better(&candidate, current, releases),
                };
                if replace {
                    best.insert(next, candidate);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut winner: Option<PathRecord> = None;
    for (node, record) in &best {
        let candidate = if record.path.last() == Some(&target_index) {
            record.clone()
        } else if target.version > record.last_version
            && admit_release_contract(&target.manifest, &node_contract(node), node.schema).is_ok()
        {
            let mut path = record.path.clone();
            path.push(target_index);
            PathRecord {
                hops: record.hops + 1,
                last_version: target.version.clone(),
                path,
            }
        } else {
            continue;
        };
        let replace = match &winner {
            None => true,
            Some(current) => path_is_better(&candidate, current, releases),
        };
        if replace {
            winner = Some(candidate);
        }
    }

    match winner {
        Some(record) if record.path.len() == 1 && record.path[0] == target_index => {
            Ok(ReachableChoice::Direct(target_index))
        }
        Some(record) => Ok(ReachableChoice::Bridge {
            index: record.path[0],
            ladder: ladder_for(&record.path, releases, target),
        }),
        None => Ok(ReachableChoice::Unreachable(unreachable_refusal(
            local,
            local_schema,
            target,
            &target_node,
        ))),
    }
}

fn matching_channel_releases(
    value: &Value,
    channel: UpdateChannel,
    manifest_name: &str,
) -> Result<Vec<(Version, String)>, String> {
    let releases = value
        .as_array()
        .ok_or_else(|| "GitHub releases index must be a JSON array".to_owned())?;
    let mut matched = Vec::new();
    for release in releases {
        let Some(object) = release.as_object() else {
            continue;
        };
        if object.get("draft").and_then(Value::as_bool) != Some(false) {
            continue;
        }
        let Some(tag) = object.get("tag_name").and_then(Value::as_str) else {
            continue;
        };
        let Some(version_text) = tag.strip_prefix('v') else {
            continue;
        };
        let Ok(version) = Version::parse(version_text) else {
            continue;
        };
        if tag != format!("v{version}") {
            continue;
        }
        if !channel.accepts_version(&version) {
            continue;
        }
        let has_manifest = object
            .get("assets")
            .and_then(Value::as_array)
            .is_some_and(|assets| {
                assets
                    .iter()
                    .any(|asset| asset.get("name").and_then(Value::as_str) == Some(manifest_name))
            });
        if has_manifest {
            matched.push((version, tag.to_owned()));
        }
    }
    Ok(matched)
}

#[cfg(test)]
fn select_release_tag(
    value: &Value,
    channel: UpdateChannel,
    manifest_name: &str,
) -> Result<Option<String>, String> {
    let mut best: Option<(Version, String)> = None;
    for (version, tag) in matching_channel_releases(value, channel, manifest_name)? {
        if best
            .as_ref()
            .is_none_or(|(best_version, _)| version > *best_version)
        {
            best = Some((version, tag));
        }
    }
    Ok(best.map(|(_, tag)| tag))
}

pub(super) fn parse_release_plan(value: &Value, target: &str) -> Result<ReleasePlan, String> {
    if value.get("schema_version").and_then(Value::as_u64)
        != Some(release_trust::MANIFEST_SCHEMA_VERSION)
    {
        return Err("unsupported release manifest schema".to_owned());
    }
    if value.get("product").and_then(Value::as_str) != Some("herdr-mcp") {
        return Err("release manifest product mismatch".to_owned());
    }
    let local = local_contract_identity()?;
    let (target_contract, state_schema_migration) =
        admit_release_contract(value, &local, SCHEMA_VERSION)?;
    let version_text = value
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| "release manifest is missing version".to_owned())?;
    let version = Version::parse(version_text)
        .map_err(|_| "release manifest version is not semver".to_owned())?;
    let tag = value
        .get("tag")
        .and_then(Value::as_str)
        .filter(|tag| *tag == format!("v{version}"))
        .ok_or_else(|| "release manifest tag/version mismatch".to_owned())?
        .to_owned();
    let identity = release_trust::parse_manifest_identity(value, &tag)?;

    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "release manifest is missing assets".to_owned())?;
    let matches = assets
        .iter()
        .filter(|asset| asset.get("target").and_then(Value::as_str) == Some(target))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(format!(
            "release manifest must contain exactly one asset for target {target}"
        ));
    }
    let asset = matches[0];
    let name = asset
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| valid_asset_name(name))
        .ok_or_else(|| "release asset name is invalid".to_owned())?
        .to_owned();
    let size = asset
        .get("size")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0 && *size <= BINARY_MAX_BYTES)
        .ok_or_else(|| "release asset size is invalid or too large".to_owned())?;
    let sha256 = asset
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|hash| valid_sha256(hash))
        .ok_or_else(|| "release asset sha256 is invalid".to_owned())?
        .to_owned();
    let asset_url = asset
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "release asset URL is missing".to_owned())?;
    let url = parse_update_url(asset_url)?;
    let expected_url = Url::parse(&format!(
        "https://github.com/{}/releases/download/{}/{}",
        identity.repository, tag, name
    ))
    .map_err(|_| "cannot construct expected release asset URL".to_owned())?;
    if url != expected_url {
        return Err("release asset URL does not match trusted repository/tag/name".to_owned());
    }
    Ok(ReleasePlan {
        version,
        tag,
        identity,
        contract: target_contract,
        state_schema_migration,
        asset: ReleaseAsset {
            target: target.to_owned(),
            name,
            size,
            sha256,
            url,
        },
    })
}

fn parse_contract_identity(value: &Value) -> Option<contract::ContractIdentity> {
    let hash = value.get("hash")?.as_str()?;
    if !valid_sha256(hash.strip_prefix("sha256:")?) {
        return None;
    }
    Some(contract::ContractIdentity {
        epoch: u32::try_from(value.get("epoch")?.as_u64()?).ok()?,
        hash: hash.to_owned(),
        tool_count: u32::try_from(value.get("tool_count")?.as_u64()?)
            .ok()
            .filter(|count| *count > 0)?,
    })
}

// Shared by explicit and scheduled updates before any candidate is staged.
fn admit_release_contract(
    value: &Value,
    local: &contract::ContractIdentity,
    state_schema: i64,
) -> Result<(contract::ContractIdentity, Option<StateSchemaMigration>), String> {
    let target_epoch = value
        .get("contract")
        .and_then(|contract| contract.get("epoch"))
        .map_or_else(|| "missing".to_owned(), Value::to_string);
    let refuse = |reason: &str| {
        format!(
            "release manifest contract identity mismatch: local epoch {}, target epoch {target_epoch}: {reason}; update to the intermediate bridge via herdr-mcp update apply --manifest <url>",
            local.epoch
        )
    };
    let target = value
        .get("contract")
        .and_then(parse_contract_identity)
        .ok_or_else(|| refuse("missing or malformed target contract"))?;
    let state_schema_migration = admit_state_schema_migration(value, state_schema, &refuse)?;
    if target == *local {
        return Ok((target, state_schema_migration));
    }
    if local.epoch.checked_add(1) != Some(target.epoch) {
        return Err(refuse("only an adjacent forward epoch is admissible"));
    }
    let migration = value
        .get("contract_migration")
        .and_then(Value::as_object)
        .filter(|object| {
            object.len() == 2
                && object.contains_key("from")
                && object.contains_key("state_schema_from")
        })
        .ok_or_else(|| refuse("missing or malformed contract_migration"))?;
    let from = migration
        .get("from")
        .filter(|from| from.as_object().is_some_and(|object| object.len() == 3))
        .and_then(parse_contract_identity)
        .ok_or_else(|| refuse("malformed contract_migration.from"))?;
    if from != *local {
        return Err(refuse(
            "contract_migration.from does not match the local contract",
        ));
    }
    if migration.get("state_schema_from").and_then(Value::as_i64) != Some(state_schema) {
        return Err(refuse(
            "migration state schema is not rollback-compatible with the local schema",
        ));
    }
    Ok((target, state_schema_migration))
}

fn admit_state_schema_migration(
    value: &Value,
    local_schema: i64,
    refuse: &impl Fn(&str) -> String,
) -> Result<Option<StateSchemaMigration>, String> {
    let target_schema = value
        .get("state_schema")
        .and_then(Value::as_i64)
        .ok_or_else(|| refuse("missing or malformed state_schema"))?;
    if target_schema == local_schema {
        return Ok(None);
    }
    if target_schema < local_schema {
        return Err(refuse(&format!(
            concat!(
                "release state schema {} is older than local schema {}; ",
                "refusing downgrade"
            ),
            target_schema, local_schema
        )));
    }
    if target_schema > local_schema.saturating_add(1) {
        return Err(refuse(&format!(
            concat!(
                "release state schema {} is more than one step ahead of local schema ",
                "{}"
            ),
            target_schema, local_schema
        )));
    }

    let declaration = value
        .get("state_schema_migration")
        .and_then(Value::as_object)
        .filter(|object| object.len() == 3)
        .ok_or_else(|| {
            refuse(&format!(
                concat!(
                    "release state schema is not rollback-compatible with local schema {}: ",
                    "missing or malformed state_schema_migration declaration"
                ),
                local_schema
            ))
        })?;
    let from = declaration
        .get("from")
        .and_then(Value::as_i64)
        .ok_or_else(|| refuse("state_schema_migration.from must be an integer"))?;
    let to = declaration
        .get("to")
        .and_then(Value::as_i64)
        .ok_or_else(|| refuse("state_schema_migration.to must be an integer"))?;
    let reversible = declaration
        .get("reversible")
        .and_then(Value::as_bool)
        .ok_or_else(|| refuse("state_schema_migration.reversible must be a boolean"))?;
    if from != local_schema {
        return Err(refuse(&format!(
            "state_schema_migration.from {from} does not match local schema {local_schema}"
        )));
    }
    if to != target_schema {
        return Err(refuse(&format!(
            "state_schema_migration.to {to} does not match target schema {target_schema}"
        )));
    }
    if reversible {
        return Err(refuse(
            "state_schema_migration.reversible must be false for the forward migration",
        ));
    }
    Ok(Some(StateSchemaMigration {
        from,
        to,
        reversible,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest_for(target: &str, version: &str) -> Value {
        let identity = contract::identity().unwrap();
        let name = format!("herdr-mcp-{version}-{target}");
        let tag = format!("v{version}");
        json!({
            "schema_version": release_trust::MANIFEST_SCHEMA_VERSION,
            "product": "herdr-mcp",
            "state_schema": SCHEMA_VERSION,
            "version": version,
            "tag": tag,
            "release_identity": {
                "tag": tag,
                "source_commit": "b".repeat(40),
                "source_ref": format!("refs/tags/v{version}"),
            },
            "repository_identity": {
                "repository": release_trust::RELEASE_REPOSITORY,
                "repository_id": release_trust::RELEASE_REPOSITORY_ID,
            },
            "provenance": {
                "predicate_type": release_trust::SLSA_PROVENANCE_V1,
                "attestation": release_trust::GITHUB_ARTIFACT_ATTESTATION,
                "bundle_media_type": release_trust::SIGSTORE_BUNDLE_V03,
                "workflow": release_trust::RELEASE_WORKFLOW,
                "workflow_name": release_trust::RELEASE_WORKFLOW_NAME,
                "issuer": release_trust::RELEASE_ISSUER,
                "runner_environment": release_trust::RELEASE_RUNNER_ENVIRONMENT,
            },
            "contract": {
                "epoch": identity.epoch,
                "hash": identity.hash,
                "tool_count": identity.tool_count,
            },
            "assets": [{
                "target": target,
                "name": name,
                "size": 1234,
                "sha256": "a".repeat(64),
                "url": format!("https://github.com/whshang/herdr-mcp/releases/download/v{version}/herdr-mcp-{version}-{target}")
            }]
        })
    }

    #[test]
    fn manifest_validation_pins_contract_target_and_semver() {
        let target = current_target().unwrap();
        let plan = parse_release_plan(&manifest_for(target, "9.9.9"), target).unwrap();
        assert_eq!(plan.version, Version::parse("9.9.9").unwrap());
        assert_eq!(plan.asset.target, target);

        let mut bad = manifest_for(target, "9.9.9");
        bad["contract"]["hash"] = json!("sha256:wrong");
        assert!(
            parse_release_plan(&bad, target)
                .unwrap_err()
                .contains("contract")
        );
        let mut future_schema = manifest_for(target, "9.9.9");
        future_schema["state_schema"] = json!(SCHEMA_VERSION + 1);
        assert!(
            parse_release_plan(&future_schema, target)
                .unwrap_err()
                .contains("state_schema_migration")
        );
        let mut wrong_repo = manifest_for(target, "9.9.9");
        wrong_repo["repository_identity"]["repository"] = json!("attacker/fork");
        assert!(
            parse_release_plan(&wrong_repo, target)
                .unwrap_err()
                .contains("repository")
        );
        let mut wrong_url = manifest_for(target, "9.9.9");
        wrong_url["assets"][0]["url"] = json!("https://example.com/herdr-mcp");
        assert!(
            parse_release_plan(&wrong_url, target)
                .unwrap_err()
                .contains("trusted repository")
        );
        assert!(parse_release_plan(&manifest_for(target, "9.9.9"), "other-target").is_err());
    }

    fn adjacent_manifest(local: &contract::ContractIdentity) -> Value {
        let mut value = manifest_for(current_target().unwrap(), "9.9.9");
        value["contract"] = json!({
            "epoch": local.epoch + 1,
            "hash": format!("sha256:{}", "c".repeat(64)),
            "tool_count": local.tool_count,
        });
        value["contract_migration"] = json!({
            "from": {"epoch": local.epoch, "hash": local.hash, "tool_count": local.tool_count},
            "state_schema_from": SCHEMA_VERSION,
        });
        value
    }

    #[test]
    fn adjacent_contract_updates_require_exact_declaration_and_unchanged_schema() {
        // Exercise both the frozen bridge and a future epoch without a v5 special case.
        for local in [
            contract::previous_identity().unwrap(),
            contract::identity().unwrap(),
        ] {
            let valid = adjacent_manifest(&local);
            let (admitted, migration) =
                admit_release_contract(&valid, &local, SCHEMA_VERSION).unwrap();
            assert_eq!(admitted.epoch, local.epoch + 1);
            assert_eq!(admitted.hash, format!("sha256:{}", "c".repeat(64)));
            assert_eq!(migration, None);

            let mut cases = Vec::new();
            let mut missing = valid.clone();
            missing
                .as_object_mut()
                .unwrap()
                .remove("contract_migration");
            cases.push(missing);
            for malformed in [Value::Null, json!([]), json!({}), json!("migration")] {
                let mut bad = valid.clone();
                bad["contract_migration"] = malformed;
                cases.push(bad);
            }
            for (pointer, replacement) in [
                ("/contract_migration/extra", json!(true)),
                ("/contract_migration/from/extra", json!(true)),
                ("/contract_migration/from/epoch", json!(local.epoch - 1)),
                (
                    "/contract_migration/from/hash",
                    json!(format!("sha256:{}", "d".repeat(64))),
                ),
                (
                    "/contract_migration/from/tool_count",
                    json!(local.tool_count + 1),
                ),
                ("/contract_migration/from/hash", json!("sha256:malformed")),
                ("/contract_migration/from", json!(null)),
                (
                    "/contract_migration/state_schema_from",
                    json!(SCHEMA_VERSION + 1),
                ),
                ("/contract_migration/state_schema_from", json!("15")),
                ("/state_schema", json!(SCHEMA_VERSION + 1)),
                ("/contract/epoch", json!(local.epoch + 2)),
                ("/contract/epoch", json!(local.epoch - 1)),
                ("/contract/epoch", json!(local.epoch)),
                ("/contract/hash", json!("sha256:malformed")),
                ("/contract/tool_count", json!(0)),
            ] {
                let mut bad = valid.clone();
                if let Some(slot) = bad.pointer_mut(pointer) {
                    *slot = replacement;
                } else if pointer.ends_with("/extra") {
                    let parent = pointer.strip_suffix("/extra").unwrap();
                    bad.pointer_mut(parent).unwrap()["extra"] = replacement;
                }
                cases.push(bad);
            }
            for bad in cases {
                let error = admit_release_contract(&bad, &local, SCHEMA_VERSION).unwrap_err();
                assert!(
                    error.contains(&format!("local epoch {}", local.epoch)),
                    "{error}"
                );
                assert!(error.contains("target epoch"), "{error}");
                assert!(
                    error.contains("herdr-mcp update apply --manifest <url>"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn one_forward_state_schema_migration_is_admitted_on_both_contract_paths() {
        let local = contract::previous_identity().unwrap();
        let mut adjacent = adjacent_manifest(&local);
        adjacent["state_schema"] = json!(15 + 1);
        adjacent["contract_migration"]["state_schema_from"] = json!(15);
        adjacent["state_schema_migration"] = json!({
            "from": 15,
            "to": 16,
            "reversible": false,
        });
        let (target, migration) = admit_release_contract(&adjacent, &local, 15).unwrap();
        assert_eq!(target.epoch, local.epoch + 1);
        assert_eq!(
            migration,
            Some(StateSchemaMigration {
                from: 15,
                to: 16,
                reversible: false,
            })
        );

        let same = {
            let mut value = manifest_for(current_target().unwrap(), "9.9.9");
            value["state_schema"] = json!(16);
            value["state_schema_migration"] = json!({
                "from": 15,
                "to": 16,
                "reversible": false,
            });
            value
        };
        let local_same = contract::identity().unwrap();
        let (target, migration) = admit_release_contract(&same, &local_same, 15).unwrap();
        assert_eq!(target, local_same);
        let expected = StateSchemaMigration {
            from: 15,
            to: 16,
            reversible: false,
        };
        assert_eq!(migration.unwrap().warning(), expected.warning());
    }

    #[test]
    fn state_schema_migration_rejects_every_non_exact_declaration() {
        let local = contract::identity().unwrap();
        let base = {
            let mut value = manifest_for(current_target().unwrap(), "9.9.9");
            value["state_schema"] = json!(SCHEMA_VERSION + 1);
            value["state_schema_migration"] = json!({
                "from": SCHEMA_VERSION,
                "to": SCHEMA_VERSION + 1,
                "reversible": false,
            });
            value
        };
        let mut cases = Vec::new();
        cases.push(("downgrade", {
            let mut value = base.clone();
            value["state_schema"] = json!(SCHEMA_VERSION - 1);
            value
        }));
        cases.push(("jump", {
            let mut value = base.clone();
            value["state_schema"] = json!(SCHEMA_VERSION + 2);
            value
        }));
        cases.push(("missing", {
            let mut value = base.clone();
            value
                .as_object_mut()
                .unwrap()
                .remove("state_schema_migration");
            value
        }));
        cases.push(("extra", {
            let mut value = base.clone();
            value["state_schema_migration"]["extra"] = json!(true);
            value
        }));
        cases.push(("reversible", {
            let mut value = base.clone();
            value["state_schema_migration"]["reversible"] = json!(true);
            value
        }));
        cases.push(("from", {
            let mut value = base.clone();
            value["state_schema_migration"]["from"] = json!(SCHEMA_VERSION - 1);
            value
        }));
        cases.push(("to", {
            let mut value = base.clone();
            value["state_schema_migration"]["to"] = json!(SCHEMA_VERSION + 2);
            value
        }));
        cases.push(("malformed", {
            let mut value = base.clone();
            value["state_schema_migration"] = json!({
                "from": "15",
                "to": 16,
                "reversible": false,
            });
            value
        }));
        for (name, value) in cases {
            let error = admit_release_contract(&value, &local, SCHEMA_VERSION).unwrap_err();
            assert!(
                error.contains("state schema") || error.contains("state_schema_migration"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn release_plan_surfaces_the_forward_migration_warning() {
        let target = current_target().unwrap();
        let mut value = manifest_for(target, "9.9.9");
        value["state_schema"] = json!(SCHEMA_VERSION + 1);
        value["state_schema_migration"] = json!({
            "from": SCHEMA_VERSION,
            "to": SCHEMA_VERSION + 1,
            "reversible": false,
        });
        let plan = parse_release_plan(&value, target).unwrap();
        let migration = plan.state_schema_migration.unwrap();
        assert!(migration.warning().contains("cannot be downgraded"));
        assert!(
            migration
                .warning()
                .contains("state backup is taken before migration")
        );
    }

    #[test]
    fn same_contract_remains_admissible_without_a_migration_declaration() {
        let local = contract::identity().unwrap();
        let mut value = manifest_for(current_target().unwrap(), "9.9.9");
        assert_eq!(
            admit_release_contract(&value, &local, SCHEMA_VERSION).unwrap(),
            (local.clone(), None)
        );
        value["contract_migration"] = json!({"ignored_on_same_contract": true});
        assert_eq!(
            admit_release_contract(&value, &local, SCHEMA_VERSION).unwrap(),
            (local, None)
        );
    }

    #[test]
    fn release_plan_carries_the_admitted_target_contract_for_candidate_verification() {
        let local = contract::identity().unwrap();
        let plan =
            parse_release_plan(&adjacent_manifest(&local), current_target().unwrap()).unwrap();
        assert_eq!(plan.contract.epoch, local.epoch + 1);
        assert_ne!(plan.contract, local);
        assert_eq!(plan.state_schema_migration, None);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "scripts/build-rust-release-manifest.mjs fails lstat on Windows path handling (follow-up: fix Windows paths in build-rust-release-manifest.mjs)"
    )]
    fn generated_release_manifest_is_admitted_by_previous_released_runtime() {
        struct ScratchDir(std::path::PathBuf);
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let previous_local = contract::previous_identity().unwrap();
        let previous_schema = contract::previous_state_schema().unwrap();
        let current_local = contract::identity().unwrap();
        let current_schema = contract::state_schema().unwrap();
        assert_eq!(previous_local.epoch, 5);
        assert_eq!(current_local.epoch, 6);
        assert_eq!(previous_schema, SCHEMA_VERSION);
        assert_eq!(current_schema, SCHEMA_VERSION);

        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let tag = format!("v{version}");
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = ScratchDir(std::env::temp_dir().join(format!(
            "herdr-release-manifest-gate-{}-{unique}",
            std::process::id()
        )));
        let assets_dir = scratch.0.join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        for target in [
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        ] {
            let suffix = if target.contains("windows") {
                ".exe"
            } else {
                ""
            };
            std::fs::write(
                assets_dir.join(format!("herdr-mcp-{version}-{target}{suffix}")),
                format!("binary-{target}"),
            )
            .unwrap();
        }
        std::fs::write(
            assets_dir.join(format!("herdr-edge-{version}.mjs")),
            "export default {};\n",
        )
        .unwrap();
        let manifest_path = scratch.0.join("runtime-manifest.json");
        let output = std::process::Command::new("node")
            .env_remove("GITHUB_WORKFLOW")
            .env_remove("GITHUB_REPOSITORY")
            .env_remove("GITHUB_REPOSITORY_ID")
            .env_remove("GITHUB_SHA")
            .env_remove("GITHUB_REF")
            .env_remove("GITHUB_REF_NAME")
            .arg(repo_root.join("scripts/build-rust-release-manifest.mjs"))
            .arg("--root")
            .arg(&repo_root)
            .arg("--assets-dir")
            .arg(&assets_dir)
            .arg("--output")
            .arg(&manifest_path)
            .arg("--repo")
            .arg(release_trust::RELEASE_REPOSITORY)
            .arg("--tag")
            .arg(&tag)
            .arg("--repository-id")
            .arg(release_trust::RELEASE_REPOSITORY_ID.to_string())
            .arg("--source-commit")
            .arg("a".repeat(40))
            .arg("--source-ref")
            .arg(format!("refs/tags/{tag}"))
            .arg("--workflow-name")
            .arg(release_trust::RELEASE_WORKFLOW_NAME)
            .output()
            .expect("node must be available to build the release manifest");
        assert!(
            output.status.success(),
            "build-rust-release-manifest failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["state_schema"], json!(SCHEMA_VERSION));
        assert_eq!(
            manifest["contract_migration"]["state_schema_from"],
            json!(previous_schema)
        );
        assert!(manifest.get("state_schema_migration").is_none());

        // Simulate a v1.1.1 host (epoch 5, SCHEMA_VERSION = 16) admitting the
        // generated manifest across the epoch 5 -> 6 transition.
        let (admitted_target, migration) =
            admit_release_contract(&manifest, &previous_local, SCHEMA_VERSION).unwrap();
        assert_eq!(admitted_target, current_local);
        assert_eq!(migration, None);

        // Also verify full release-plan admission on the current contract baseline.
        let plan = parse_release_plan(&manifest, current_target().unwrap()).unwrap();
        assert_eq!(plan.contract, current_local);
        assert_eq!(plan.state_schema_migration, None);

        // Regression guard for the v1.2.0 failure mode: a stale state_schema_from=15
        // must fail closed against an epoch-5 / schema-16 host.
        let mut stale = manifest;
        stale["contract_migration"]["state_schema_from"] = json!(SCHEMA_VERSION - 1);
        let error = admit_release_contract(&stale, &previous_local, SCHEMA_VERSION).unwrap_err();
        assert!(
            error.contains(
                "migration state schema is not rollback-compatible with the local schema"
            ),
            "{error}"
        );
    }

    #[test]
    fn release_discovery_respects_update_channel() {
        let releases = json!([
            {
                "draft": false,
                "prerelease": true,
                "tag_name": "v0.4.0-alpha.5",
                "assets": [{"name": "release-manifest.json"}]
            },
            {
                "draft": false,
                "prerelease": true,
                "tag_name": "v0.4.0-alpha.6",
                "assets": [{"name": "release-manifest.json"}]
            },
            {
                "draft": true,
                "prerelease": true,
                "tag_name": "v9.0.0-alpha.1",
                "assets": [{"name": "release-manifest.json"}]
            },
            {
                "draft": false,
                "prerelease": false,
                "tag_name": "v0.3.0",
                "assets": [{"name": "release-manifest.json"}]
            },
            {
                "draft": false,
                "prerelease": false,
                "tag_name": "v8.0.0",
                "assets": [{"name": "other.bin"}]
            },
            {
                "draft": false,
                "prerelease": true,
                "tag_name": "not-semver",
                "assets": [{"name": "release-manifest.json"}]
            }
        ]);
        assert_eq!(
            select_release_tag(&releases, UpdateChannel::Preview, LEGACY_MANIFEST_NAME).unwrap(),
            Some("v0.4.0-alpha.6".to_owned())
        );
        assert_eq!(
            select_release_tag(&releases, UpdateChannel::Stable, LEGACY_MANIFEST_NAME).unwrap(),
            Some("v0.3.0".to_owned())
        );

        assert!(
            select_release_tag(
                &json!({"tag_name": "v1.0.0"}),
                UpdateChannel::Preview,
                RUNTIME_MANIFEST_NAME
            )
            .is_err()
        );
        assert_eq!(
            select_release_tag(
                &json!([{
                    "draft": false,
                    "tag_name": "v1.0.0-alpha.1",
                    "assets": [{"name": "release-manifest.json"}]
                }]),
                UpdateChannel::Stable,
                LEGACY_MANIFEST_NAME
            )
            .unwrap(),
            None
        );
        assert_eq!(
            select_release_tag(
                &json!([{
                    "draft": false,
                    "tag_name": "v1.0.0",
                    "assets": []
                }]),
                UpdateChannel::Preview,
                RUNTIME_MANIFEST_NAME
            )
            .unwrap(),
            None
        );
        let runtime_release = json!([{
            "draft": false,
            "tag_name": "v1.0.0",
            "assets": [{"name": "runtime-manifest.json"}]
        }]);
        assert_eq!(
            select_release_tag(
                &runtime_release,
                UpdateChannel::Stable,
                RUNTIME_MANIFEST_NAME
            )
            .unwrap(),
            Some("v1.0.0".to_owned())
        );
    }

    #[test]
    fn older_release_classification_only_covers_releases_that_point_backwards() {
        let target = current_target().unwrap();
        let local = local_contract_identity().unwrap();
        assert_eq!(local.epoch, crate::contract::identity().unwrap().epoch);
        let mut older = manifest_for(target, "1.0.5");
        older["contract"] = json!({
            "epoch": local.epoch - 1,
            "hash": local.hash,
            "tool_count": local.tool_count,
        });
        older["state_schema"] = json!(SCHEMA_VERSION - 1);
        let classified = older_release_for_scheduled(&older, UpdateChannel::Stable, false)
            .unwrap()
            .unwrap();
        assert_eq!(classified.version, Version::parse("1.0.5").unwrap());
        assert_eq!(classified.tag, "v1.0.5");
        assert_eq!(classified.detail, "older_contract_epoch_and_state_schema");
        assert_eq!(classified.contract_epoch, local.epoch - 1);
        assert_eq!(classified.state_schema, SCHEMA_VERSION - 1);

        // Only one dimension older is still an older release.
        let mut older_epoch_only = older.clone();
        older_epoch_only["state_schema"] = json!(SCHEMA_VERSION);
        assert_eq!(
            older_release_for_scheduled(&older_epoch_only, UpdateChannel::Stable, false)
                .unwrap()
                .unwrap()
                .detail,
            "older_contract_epoch"
        );
        let mut older_schema_only = older.clone();
        older_schema_only["contract"] = json!({
            "epoch": local.epoch,
            "hash": local.hash,
            "tool_count": local.tool_count,
        });
        assert_eq!(
            older_release_for_scheduled(&older_schema_only, UpdateChannel::Stable, false)
                .unwrap()
                .unwrap()
                .detail,
            "older_state_schema"
        );

        // Forward epoch / forward schema is never classified as older, so the
        // admission still fails closed for a target this build cannot admit.
        let mut forward_epoch = older.clone();
        forward_epoch["contract"]["epoch"] = json!(local.epoch + 2);
        forward_epoch["state_schema"] = json!(SCHEMA_VERSION);
        assert!(
            older_release_for_scheduled(&forward_epoch, UpdateChannel::Stable, false)
                .unwrap()
                .is_none()
        );
        let mut forward_schema = older.clone();
        forward_schema["contract"]["epoch"] = json!(local.epoch);
        forward_schema["state_schema"] = json!(SCHEMA_VERSION + 1);
        assert!(
            older_release_for_scheduled(&forward_schema, UpdateChannel::Stable, false)
                .unwrap()
                .is_none()
        );

        // A current identity is not older.
        assert!(
            older_release_for_scheduled(
                &manifest_for(target, "9.9.9"),
                UpdateChannel::Stable,
                false
            )
            .unwrap()
            .is_none()
        );
    }

    fn identity_of(epoch: u32, hash_byte: char) -> contract::ContractIdentity {
        contract::ContractIdentity {
            epoch,
            hash: format!("sha256:{}", hash_byte.to_string().repeat(64)),
            tool_count: 18,
        }
    }

    fn contract_json(epoch: u32, hash_byte: char) -> Value {
        json!({
            "epoch": epoch,
            "hash": format!("sha256:{}", hash_byte.to_string().repeat(64)),
            "tool_count": 18,
        })
    }

    fn release_fixture(
        version: &str,
        contract_value: Value,
        schema: i64,
        migration: Option<Value>,
        schema_migration: Option<Value>,
    ) -> IndexedRelease {
        let mut value = manifest_for(current_target().unwrap(), version);
        value["contract"] = contract_value;
        value["state_schema"] = json!(schema);
        match migration {
            Some(migration) => value["contract_migration"] = migration,
            None => {
                value.as_object_mut().unwrap().remove("contract_migration");
            }
        }
        if let Some(schema_migration) = schema_migration {
            value["state_schema_migration"] = schema_migration;
        }
        IndexedRelease {
            version: Version::parse(version).unwrap(),
            tag: format!("v{version}"),
            manifest_name: RUNTIME_MANIFEST_NAME,
            manifest: value,
        }
    }

    fn bridge_fixture() -> Vec<IndexedRelease> {
        let local = identity_of(4, 'a');
        vec![
            release_fixture("1.0.5", contract_json(4, 'a'), 15, None, None),
            release_fixture(
                "1.1.1",
                contract_json(5, 'b'),
                16,
                Some(json!({
                    "from": {
                        "epoch": local.epoch,
                        "hash": local.hash,
                        "tool_count": local.tool_count,
                    },
                    "state_schema_from": 15,
                })),
                Some(json!({"from": 15, "to": 16, "reversible": false})),
            ),
            release_fixture(
                "1.4.0",
                contract_json(6, 'c'),
                16,
                Some(json!({
                    "from": {
                        "epoch": 5,
                        "hash": format!("sha256:{}", "b".repeat(64)),
                        "tool_count": 18,
                    },
                    "state_schema_from": 16,
                })),
                None,
            ),
        ]
    }

    #[test]
    fn reachable_bridge_is_selected_and_the_ladder_lists_one_command_per_hop() {
        let releases = bridge_fixture();
        let local = identity_of(4, 'a');
        let choice =
            select_reachable_release(&local, 15, &Version::parse("1.0.3").unwrap(), &releases)
                .unwrap();
        let ReachableChoice::Bridge { index, ladder } = choice else {
            panic!("highest stable was selected instead of the reachable bridge");
        };
        assert_eq!(releases[index].tag, "v1.1.1");
        assert_eq!(
            ladder
                .steps
                .iter()
                .map(|step| step.tag.as_str())
                .collect::<Vec<_>>(),
            vec!["v1.1.1", "v1.4.0"]
        );
        assert_eq!(
            ladder.steps[0].command,
            "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.1.1/runtime-manifest.json"
        );
        assert_eq!(
            ladder.steps[1].command,
            "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.4.0/runtime-manifest.json"
        );
        assert_eq!(
            ladder.next_command(),
            Some(ladder.steps[0].command.as_str())
        );

        let direct = select_reachable_release(
            &identity_of(5, 'b'),
            16,
            &Version::parse("1.1.1").unwrap(),
            &releases,
        )
        .unwrap();
        let ReachableChoice::Direct(index) = direct else {
            panic!("directly reachable highest release was replaced");
        };
        assert_eq!(releases[index].tag, "v1.4.0");
    }

    #[test]
    fn unreachable_release_refuses_without_a_command_or_partial_hop() {
        let releases = bridge_fixture();
        let choice = select_reachable_release(
            &identity_of(2, 'd'),
            5,
            &Version::parse("0.4.8").unwrap(),
            &releases,
        )
        .unwrap();
        let ReachableChoice::Unreachable(refusal) = choice else {
            panic!("unreachable local state selected a release");
        };
        assert!(refusal.message.contains("epoch 2"), "{}", refusal.message);
        assert!(
            refusal.message.contains("state schema 5"),
            "{}",
            refusal.message
        );
        assert!(refusal.message.contains("v1.4.0"), "{}", refusal.message);
        assert!(
            refusal.message.contains("refusing to apply"),
            "{}",
            refusal.message
        );
        assert_eq!(refusal.next_action, refusal.message);
        assert!(!refusal.next_action.contains("--manifest"));
        assert!(refusal.target_tag == "v1.4.0");
    }

    #[test]
    fn rate_limit_falls_back_to_verified_fresh_cached_manifest_with_source_marker() {
        let root = env::temp_dir().join(format!(
            "herdr-manifest-cache-ok-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let target = current_target().unwrap();
        let manifest = manifest_for(target, "9.9.9");
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let expected_sha = sha256_bytes(&manifest_bytes);
        let expected_identity =
            release_trust::parse_manifest_identity(&manifest, "v9.9.9").unwrap();
        let fake_attestation = br#"{"attestations":[{"bundle":"verified-fixture"}]}"#;
        let fetched_at = 1_760_000_000;
        let now = fetched_at + 120;

        let saved = save_verified_manifest_cache(
            &root,
            UpdateChannel::Stable,
            RUNTIME_MANIFEST_NAME,
            "v9.9.9",
            &manifest_bytes,
            fake_attestation,
            fetched_at,
        )
        .unwrap();
        assert!(saved.is_file());

        let verified_calls = std::cell::Cell::new(0usize);
        let discovered = discover_channel_release_with_cache_fallback(
            Some(&root),
            UpdateChannel::Stable,
            OlderReleasePolicy::Refuse,
            now,
            || Err("github_rate_limited: GitHub API rate limit exhausted (HTTP 403)".to_owned()),
            |attestation, name, sha, identity| {
                verified_calls.set(verified_calls.get() + 1);
                assert_eq!(attestation, fake_attestation);
                assert_eq!(name, RUNTIME_MANIFEST_NAME);
                assert_eq!(sha, expected_sha);
                assert_eq!(identity, &expected_identity);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(verified_calls.get(), 1);
        assert_eq!(
            discovered.source,
            ManifestSource::Cached {
                age_secs: 120,
                fetched_at_secs: fetched_at,
            }
        );
        let ReleaseDiscovery::Ready(plan) = discovered.discovery else {
            panic!("expected cached Ready plan");
        };
        assert_eq!(plan.tag, "v9.9.9");

        let mut payload = json!({"ok": true, "code": "update_check"});
        crate::updater::attach_manifest_source(&mut payload, discovered.source);
        assert_eq!(payload["source"], "cached_manifest");
        assert_eq!(payload["cache_age_seconds"], 120);
        assert!(payload["cached_at"].as_str().is_some());

        // Non-rate-limit errors must never silently fall back to cache.
        let non_rate_limit = discover_channel_release_with_cache_fallback(
            Some(&root),
            UpdateChannel::Stable,
            OlderReleasePolicy::Refuse,
            now,
            || Err("release download returned HTTP 500".to_owned()),
            |_, _, _, _| Ok(()),
        );
        assert!(
            non_rate_limit
                .err()
                .unwrap()
                .contains("release download returned HTTP 500")
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rate_limit_refuses_unverified_and_stale_cached_manifest() {
        let root = env::temp_dir().join(format!(
            "herdr-manifest-cache-fail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        let target = current_target().unwrap();
        let manifest = manifest_for(target, "9.9.9");
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let fetched_at = 1_760_000_000;
        let real_bundle_wrong_subject =
            include_bytes!("../../testdata/github-attestation-alpha3.json");

        save_verified_manifest_cache(
            &root,
            UpdateChannel::Stable,
            RUNTIME_MANIFEST_NAME,
            "v9.9.9",
            &manifest_bytes,
            real_bundle_wrong_subject,
            fetched_at,
        )
        .unwrap();

        // 1. Real Sigstore/release_trust check refuses an unverified/mismatched cache.
        let unverified = discover_channel_release_with_cache_fallback(
            Some(&root),
            UpdateChannel::Stable,
            OlderReleasePolicy::Refuse,
            fetched_at + 60,
            || Err("github_rate_limited: GitHub API rate limit exhausted (HTTP 429)".to_owned()),
            release_trust::verify_github_attestations,
        );
        let unverified_err = unverified.err().unwrap();
        assert!(
            unverified_err.contains("github_rate_limited"),
            "{unverified_err}"
        );
        assert!(
            unverified_err.contains("attestation"),
            "expected real release_trust failure, got: {unverified_err}"
        );

        // 2. Stale-beyond-bound cache is refused even when attestation would pass.
        let stale = discover_channel_release_with_cache_fallback(
            Some(&root),
            UpdateChannel::Stable,
            OlderReleasePolicy::Refuse,
            fetched_at + MANIFEST_CACHE_MAX_AGE_SECS + 1,
            || Err("github_rate_limited: GitHub API rate limit exhausted (HTTP 403)".to_owned()),
            |_, _, _, _| Ok(()),
        );
        assert!(stale.err().unwrap().contains("stale"));

        // 3. Future-timestamped cache is refused.
        let future = discover_channel_release_with_cache_fallback(
            Some(&root),
            UpdateChannel::Stable,
            OlderReleasePolicy::Refuse,
            fetched_at - 10,
            || Err("github_rate_limited: GitHub API rate limit exhausted (HTTP 403)".to_owned()),
            |_, _, _, _| Ok(()),
        );
        assert!(future.err().unwrap().contains("future"));

        // 4. Symlinked cache file is refused.
        #[cfg(unix)]
        {
            let cache_path = manifest_cache_path(&root, UpdateChannel::Stable);
            let outside = root.join("outside.json");
            fs::rename(&cache_path, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &cache_path).unwrap();
            let symlinked = discover_channel_release_with_cache_fallback(
                Some(&root),
                UpdateChannel::Stable,
                OlderReleasePolicy::Refuse,
                fetched_at + 60,
                || {
                    Err(
                        "github_rate_limited: GitHub API rate limit exhausted (HTTP 403)"
                            .to_owned(),
                    )
                },
                |_, _, _, _| Ok(()),
            );
            assert!(symlinked.err().unwrap().contains("not a regular file"));
        }

        let _ = fs::remove_dir_all(root);
    }
}
