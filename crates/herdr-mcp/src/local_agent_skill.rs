use crate::cli::AgentSkillCommand;
use crate::config::{AgentSkillConfig, AgentSkillTarget};
use crate::instance::InstanceId;
use crate::paths::RuntimePaths;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const SKILL_NAME: &str = "herdr-mcp";
const HERDR_SKILL_NAME: &str = "herdr";
const MANAGED_BY: &str = "herdr-mcp";
const SOURCE_ROOT: &str = "assets/local-agent-skill/herdr-mcp";
const SOURCE_MANIFEST: &str = "assets/local-agent-skill/herdr-mcp/manifest.json";
const HERDR_SOURCE_ROOT: &str = "assets/local-agent-skill/herdr";
const HERDR_SOURCE_MANIFEST: &str = "assets/local-agent-skill/herdr/manifest.json";
const INSTALLED_MARKER: &str = ".herdr-mcp-managed.json";
const INSTALLED_MANIFEST: &str = ".herdr-mcp-source-manifest.json";
const MANIFEST_SCHEMA_VERSION: u64 = 1;
const MARKER_SCHEMA_VERSION: u64 = 1;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SKILL_FILE_BYTES: usize = 512 * 1024;
const MAX_SKILL_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 16;
const MAX_TREE_DEPTH: usize = 8;
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
const MAX_SKILL_SKIP_REASON_BYTES: usize = 120;
const SKILL_HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const SKILL_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SKILL_FETCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SKILL_SYNC_OVERALL_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_AGENT_SKILL_LINK_DIRS: [&str; 3] =
    [".claude/skills", ".pi/agent/skills", ".codex/skills"];

static NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkillSpec {
    name: &'static str,
    target: AgentSkillTarget,
    source_root: &'static str,
    source_manifest: &'static str,
}

const HERDR_MCP_SPEC: SkillSpec = SkillSpec {
    name: SKILL_NAME,
    target: AgentSkillTarget::HerdrMcp,
    source_root: SOURCE_ROOT,
    source_manifest: SOURCE_MANIFEST,
};

const HERDR_SPEC: SkillSpec = SkillSpec {
    name: HERDR_SKILL_NAME,
    target: AgentSkillTarget::Herdr,
    source_root: HERDR_SOURCE_ROOT,
    source_manifest: HERDR_SOURCE_MANIFEST,
};

const MANAGED_SPECS: [SkillSpec; 2] = [HERDR_MCP_SPEC, HERDR_SPEC];

/// The selection this runtime is allowed to own. `herdr-mcp` is the single
/// consolidated bundle; `herdr` is retired and automatically pruned when
/// previously managed, and an empty selection disables Skill installation
/// entirely.
fn selected_specs(config: &AgentSkillConfig) -> Vec<SkillSpec> {
    if config.selects(AgentSkillTarget::HerdrMcp) {
        vec![HERDR_MCP_SPEC]
    } else {
        Vec::new()
    }
}

fn selection_mode(config: &AgentSkillConfig) -> &'static str {
    if config.is_enabled() {
        "herdr-mcp"
    } else {
        "none"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceIdentity {
    runtime_version: String,
    runtime_channel: String,
    source_commit: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct SkillManifest {
    schema_version: u64,
    skill: String,
    files: Vec<SkillManifestFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct SkillManifestFile {
    path: String,
    sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct InstalledMarker {
    schema_version: u64,
    managed_by: String,
    runtime_version: String,
    runtime_channel: String,
    source_commit: String,
    manifest_sha256: String,
    installed_at_ms: i64,
    /// Historical record from a release that still adopted an unmanaged Skill
    /// directory. Current releases never take a directory over, so the field is
    /// read back for status/reporting and never written with a new backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_unmanaged_backup: Option<String>,
}

#[derive(Debug)]
struct SkillBundle {
    manifest_bytes: Vec<u8>,
    manifest_sha256: String,
    manifest: SkillManifest,
    files: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SymlinkOutcome {
    skill: String,
    link_path: PathBuf,
    target_path: PathBuf,
    action: &'static str,
}

pub(crate) fn run(command: AgentSkillCommand) -> Result<ExitCode, String> {
    let paths = RuntimePaths::discover()?;
    match command {
        AgentSkillCommand::Status => {
            let status = status_json()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&status)
                    .map_err(|error| format!("cannot encode agent skill status: {error}"))?
            );
            Ok(
                if status.get("current").and_then(Value::as_bool) == Some(true) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                },
            )
        }
        AgentSkillCommand::Sync => {
            if paths.instance.is_named() {
                return Err(
                    "agent-skill is user-global; sync it from the default Herdr-MCP instance"
                        .to_owned(),
                );
            }
            let result = sync_from_runtime()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result)
                    .map_err(|error| format!("cannot encode agent skill sync result: {error}"))?
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillSyncOutcome {
    SkippedNamedInstance,
    Synced,
    SkippedError,
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillSyncSummary {
    pub(crate) outcome: SkillSyncOutcome,
    pub(crate) removed_skills: Vec<String>,
    pub(crate) skip_reason: Option<String>,
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
impl SkillSyncSummary {
    pub(crate) fn from_sync_result(result: Result<Value, String>) -> Self {
        match result {
            Ok(value) => {
                let mut removed_skills = value
                    .get("skills")
                    .and_then(Value::as_object)
                    .map(|skills| {
                        skills
                            .iter()
                            .filter(|(_, entry)| {
                                entry.get("action").and_then(Value::as_str) == Some("removed")
                            })
                            .map(|(name, _)| name.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                removed_skills.sort();
                Self {
                    outcome: SkillSyncOutcome::Synced,
                    removed_skills,
                    skip_reason: None,
                }
            }
            Err(error) => Self {
                outcome: SkillSyncOutcome::SkippedError,
                removed_skills: Vec::new(),
                skip_reason: Some(truncate_utf8_with_ellipsis(
                    &one_line(&error),
                    MAX_SKILL_SKIP_REASON_BYTES,
                )),
            },
        }
    }

    pub(crate) fn detail_clause(&self) -> Option<String> {
        match self.outcome {
            SkillSyncOutcome::SkippedNamedInstance => None,
            SkillSyncOutcome::Synced => {
                if self.removed_skills.is_empty() {
                    None
                } else {
                    let quoted = self
                        .removed_skills
                        .iter()
                        .map(|skill| format!("'{skill}'"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(format!(
                        "removed local agent Skill {quoted}; to keep it, add it to agent_skill.targets in config.json (herdr-mcp config path)"
                    ))
                }
            }
            SkillSyncOutcome::SkippedError => self
                .skip_reason
                .as_deref()
                .map(|reason| format!("local agent Skill refresh skipped: {reason}")),
        }
    }
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
fn truncate_utf8_with_ellipsis(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        return value[..end].to_owned();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}

/// Refresh the user-global local-agent Skills after a successful default-instance
/// service install. Skill delivery is an additive developer surface, not part of
/// the runtime transaction: a network/source/ownership failure must never roll
/// back an otherwise healthy service upgrade. Every prior Skill that this
/// runtime may not prove it owns stays exactly as it was.
pub(crate) fn sync_after_install_best_effort() -> SkillSyncSummary {
    let paths = match RuntimePaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("herdr-mcp: local agent Skill refresh skipped: {error}");
            return SkillSyncSummary::from_sync_result(Err(error));
        }
    };
    if paths.instance.is_named() {
        return SkillSyncSummary {
            outcome: SkillSyncOutcome::SkippedNamedInstance,
            removed_skills: Vec::new(),
            skip_reason: None,
        };
    }
    let result = sync_from_runtime();
    match &result {
        Ok(value) => {
            if let Some(skills) = value.get("skills").and_then(Value::as_object) {
                for (name, entry) in skills {
                    if entry.get("action").and_then(Value::as_str) == Some("removed") {
                        eprintln!("{}", removal_notice(name));
                    }
                }
            }
        }
        Err(error) => eprintln!("herdr-mcp: local agent Skill refresh skipped: {error}"),
    }
    SkillSyncSummary::from_sync_result(result)
}

fn removal_notice(skill: &str) -> String {
    format!(
        "herdr-mcp: removed local agent Skill '{skill}' during refresh; to keep it, add it to agent_skill.targets in config.json (herdr-mcp config path)"
    )
}

pub(crate) fn status_line() -> String {
    status_summary().1
}

pub(crate) fn status_summary() -> (bool, String) {
    match status_json() {
        Ok(value) => {
            let current = value.get("current").and_then(Value::as_bool) == Some(true);
            let state = value
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let commit = value
                .get("installed_source_commit")
                .and_then(Value::as_str)
                .map(|value| &value[..value.len().min(12)])
                .unwrap_or("-");
            (current, format!("{state} source={commit}"))
        }
        Err(error) => (false, format!("unknown reason={}", one_line(&error))),
    }
}

pub(crate) fn status_json() -> Result<Value, String> {
    let paths = RuntimePaths::discover()?;
    let home = user_home_dir()?;
    // A corrupt or unknown selection must fail closed before reporting a state
    // that would invite a sync the runtime cannot honour.
    let full_config = read_config_for_skill(&paths.config_file, &paths.instance)?;
    let config = full_config.agent_skill.clone();
    // `none` never needs the runtime identity: nothing is installed or verified.
    let expected = if config.is_enabled() {
        current_source_identity(&full_config)
    } else {
        Err("agent Skill installation is disabled by agent_skill.targets".to_owned())
    };
    Ok(status_json_for_home(&home, &config, &expected))
}

fn status_json_for_home(
    home: &Path,
    config: &AgentSkillConfig,
    expected: &Result<SourceIdentity, String>,
) -> Value {
    let managed_root = home.join(".agents/skills");
    let mut skills = serde_json::Map::new();
    let mut backups = Vec::new();
    let mut selected_current = true;
    let mut remove_pending = false;
    let mut install_link_names: Vec<&str> = Vec::new();
    let mut removal_link_names: Vec<&str> = Vec::new();

    for spec in MANAGED_SPECS {
        let (entry, owned_intact) =
            skill_status_json(&managed_root.join(spec.name), spec, config, expected);
        let entry_current = entry.get("current").and_then(Value::as_bool) == Some(true);
        if spec.target == AgentSkillTarget::HerdrMcp && config.selects(spec.target) {
            if !entry_current {
                selected_current = false;
            }
            // Match the set sync installs: only an owned, intact directory can
            // receive a visibility link.
            if owned_intact {
                install_link_names.push(spec.name);
            }
        } else if entry.get("state").and_then(Value::as_str) == Some("remove_pending") {
            remove_pending = true;
            removal_link_names.push(spec.name);
        }
        if let Some(backup) = entry.get("backup_path").and_then(Value::as_str) {
            backups.push(backup.to_owned());
        }
        skills.insert(spec.name.to_owned(), entry);
    }

    let (mut symlinks, preserved_symlinks) = inspect_skill_symlinks(
        home,
        &managed_root,
        &install_link_names,
        &DEFAULT_AGENT_SKILL_LINK_DIRS,
    );
    if !removal_link_names.is_empty() {
        let (mut pending, _) = inspect_skill_symlinks(
            home,
            &managed_root,
            &removal_link_names,
            &DEFAULT_AGENT_SKILL_LINK_DIRS,
        );
        for entry in &mut pending {
            entry["remove_pending"] = json!(true);
        }
        symlinks.append(&mut pending);
    }

    let primary = skills
        .get(HERDR_MCP_SPEC.name)
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut combined = primary;
    if let Some(object) = combined.as_object_mut() {
        object.insert(
            "current".to_owned(),
            json!(selected_current && !remove_pending),
        );
        object.insert("enabled".to_owned(), json!(config.is_enabled()));
        object.insert("mode".to_owned(), json!(selection_mode(config)));
        object.insert("targets".to_owned(), json!(config.targets));
        if remove_pending {
            // A deselected Skill still owned and intact is a real pending
            // mutation, even when `targets` is empty; doctor must advise sync.
            object.insert("state".to_owned(), json!("remove_pending"));
        } else if !config.is_enabled() {
            // Report the disabled selection under one explicit state so status
            // summaries and doctor output never imply a missing installation.
            object.insert("state".to_owned(), json!("disabled"));
        }
        object.insert("skills".to_owned(), Value::Object(skills));
        object.insert("symlinks".to_owned(), json!(symlinks));
        if !preserved_symlinks.is_empty() {
            object.insert("preserved_symlinks".to_owned(), json!(preserved_symlinks));
        }
        if !backups.is_empty() {
            object.insert("backups".to_owned(), json!(backups));
        }
    }
    combined
}

fn skill_status_json(
    target: &Path,
    spec: SkillSpec,
    config: &AgentSkillConfig,
    expected: &Result<SourceIdentity, String>,
) -> (Value, bool) {
    let selected = spec.target == AgentSkillTarget::HerdrMcp && config.selects(spec.target);
    let mut entry = json!({
        "ok": true,
        "skill": spec.name,
        "selected": selected,
        "path": target,
    });
    let inspection = inspect_managed_tree(target, spec);
    let owned_intact = matches!(&inspection, TreeInspection::OwnedIntact(_));
    if !selected {
        let (state, current, reason) = match inspection {
            TreeInspection::Absent => ("not_selected", true, None),
            TreeInspection::OwnedIntact(marker) => {
                entry["installed_source_commit"] = json!(marker.source_commit);
                entry["installed_runtime_version"] = json!(marker.runtime_version);
                if let Some(backup) = marker.previous_unmanaged_backup.as_deref() {
                    entry["backup_path"] = json!(backup);
                }
                // Owned and unmodified, but deselected: the next sync removes it.
                ("remove_pending", false, None)
            }
            TreeInspection::OwnedModified { marker, reason } => {
                entry["installed_source_commit"] = json!(marker.source_commit);
                ("preserved_modified", true, Some(reason))
            }
            TreeInspection::Unmanaged => ("preserved_unmanaged", true, None),
        };
        entry["state"] = json!(state);
        entry["current"] = json!(current);
        if let Some(reason) = reason {
            entry["reason"] = json!(one_line(&reason));
        }
        return (entry, owned_intact);
    }

    let (state, current, reason, marker) = match inspection {
        TreeInspection::Absent => {
            entry["state"] = json!("missing");
            entry["current"] = json!(false);
            entry["expected_source_commit"] = json!(
                expected
                    .as_ref()
                    .ok()
                    .map(|source| source.source_commit.as_str())
            );
            entry["expected_runtime_version"] = json!(
                expected
                    .as_ref()
                    .ok()
                    .map(|source| source.runtime_version.as_str())
            );
            entry["runtime_identity_error"] =
                json!(expected.as_ref().err().map(|error| one_line(error)));
            return (entry, owned_intact);
        }
        TreeInspection::Unmanaged => (
            "unmanaged_or_corrupt",
            false,
            Some(format!(
                "refusing to replace existing {} because it is not marked as Herdr-MCP managed",
                target.display()
            )),
            None,
        ),
        TreeInspection::OwnedModified { marker, reason } => {
            ("modified", false, Some(reason), Some(marker))
        }
        TreeInspection::OwnedIntact(marker) => {
            let source_matches = expected.as_ref().ok().is_some_and(|source| {
                source.source_commit == marker.source_commit
                    && source.runtime_version == marker.runtime_version
                    && source.runtime_channel == marker.runtime_channel
            });
            let (state, current) = classify_intact_skill(expected.is_ok(), source_matches);
            let reason = expected.as_ref().err().cloned();
            (state, current, reason, Some(marker))
        }
    };

    entry["state"] = json!(state);
    entry["current"] = json!(current);
    if let Some(reason) = reason {
        entry["reason"] = json!(one_line(&reason));
    }
    entry["runtime_identity_available"] = json!(expected.is_ok());
    entry["expected_source_commit"] = json!(
        expected
            .as_ref()
            .ok()
            .map(|source| source.source_commit.as_str())
    );
    entry["expected_runtime_version"] = json!(
        expected
            .as_ref()
            .ok()
            .map(|source| source.runtime_version.as_str())
    );
    entry["expected_runtime_channel"] = json!(
        expected
            .as_ref()
            .ok()
            .map(|source| source.runtime_channel.as_str())
    );
    if let Some(marker) = marker {
        entry["installed_runtime_version"] = json!(marker.runtime_version);
        entry["installed_runtime_channel"] = json!(marker.runtime_channel);
        entry["installed_source_commit"] = json!(marker.source_commit);
        entry["manifest_sha256"] = json!(marker.manifest_sha256);
        if let Some(backup) = marker.previous_unmanaged_backup.as_deref() {
            entry["backup_path"] = json!(backup);
        }
    }
    (entry, owned_intact)
}

/// Classify a provably owned, unmodified Skill without conflating content
/// integrity with the runtime source comparison. Ownership is a precondition, so
/// only the source verdict can move the state here.
fn classify_intact_skill(
    runtime_identity_available: bool,
    source_matches: bool,
) -> (&'static str, bool) {
    if !runtime_identity_available {
        ("runtime_unavailable", false)
    } else if source_matches {
        ("current", true)
    } else {
        ("drift", false)
    }
}

fn read_config_for_skill(
    config_file: &Path,
    instance: &InstanceId,
) -> Result<crate::config::Config, String> {
    // Read-only: a status or sync must never migrate `config.toml` or rewrite
    // the user's configuration file. Validation inside the parser rejects a
    // corrupt or unsupported selection before anything is fetched or mutated.
    Ok(crate::config::Config::read_only_for_instance(config_file, instance)?.0)
}

#[cfg(test)]
fn configured_agent_skill(
    config_file: &Path,
    instance: &InstanceId,
) -> Result<AgentSkillConfig, String> {
    Ok(read_config_for_skill(config_file, instance)?.agent_skill)
}

fn sync_from_runtime() -> Result<Value, String> {
    let paths = RuntimePaths::discover()?;
    let full_config = read_config_for_skill(&paths.config_file, &paths.instance)?;
    let config = full_config.agent_skill.clone();
    let home = user_home_dir()?;
    if !config.is_enabled() {
        // `none` reconciles locally: no runtime identity probe, no bundle fetch.
        return sync_disabled_with(&home);
    }
    let source = current_source_identity(&full_config)?;
    let source_commit = source.source_commit.clone();
    let local_dev_repo = if source.runtime_channel == "dev" {
        crate::dev::local_agent_skill_source_repo(&source_commit)?
    } else {
        None
    };

    if let Some(repo) = local_dev_repo.as_ref() {
        sync_all_with(
            &home,
            &config,
            &source,
            "local_dev_git_object",
            |repo_path, max_bytes| fetch_local_git_file(repo, &source_commit, repo_path, max_bytes),
        )
    } else {
        let client = crate::link::proxy::apply_blocking_outbound_proxy(
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(SKILL_FETCH_CONNECT_TIMEOUT)
                .timeout(SKILL_FETCH_REQUEST_TIMEOUT)
                .user_agent(format!("herdr-mcp/{}", source.runtime_version)),
        )
        .build()
        .map_err(|error| format!("cannot create agent Skill fetch client: {error}"))?;
        let deadline = Instant::now() + SKILL_SYNC_OVERALL_TIMEOUT;
        sync_all_with(
            &home,
            &config,
            &source,
            "release_repository",
            |repo_path, max_bytes| {
                fetch_repo_file(&client, &source_commit, repo_path, max_bytes, deadline)
            },
        )
    }
}

/// Merge the installed Skill set with the configured selection. Install and
/// remove run from one verified ownership model: a directory is only replaced or
/// deleted when this runtime's marker plus its installed manifest prove every
/// file is ours and unmodified. Anything else is preserved and reported.
fn sync_all_with<F>(
    home: &Path,
    config: &AgentSkillConfig,
    source: &SourceIdentity,
    source_origin: &str,
    mut fetch: F,
) -> Result<Value, String>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    let selected = selected_specs(config);
    if selected.is_empty() {
        return Err("agent Skill installation is disabled by agent_skill.targets".to_owned());
    }

    // Fetch and verify every selected bundle before mutating any installed
    // Skill or symlink, so a fetch/digest failure leaves prior state untouched.
    let mut fetched = Vec::with_capacity(selected.len());
    for spec in selected {
        let bundle = fetch_bundle_for(spec, source, &mut fetch)?;
        fetched.push((spec, bundle));
    }

    let managed_root = home.join(".agents/skills");
    let mut warnings = Vec::new();
    let mut backups = Vec::new();
    let mut skills = serde_json::Map::new();
    let mut installed = Vec::new();
    let mut primary: Option<(PathBuf, InstallOutcome, String, usize)> = None;

    for (spec, bundle) in &fetched {
        let target = managed_root.join(spec.name);
        let outcome = install_bundle_for(&target, *spec, source, bundle)?;
        warnings.extend(outcome.warnings.iter().cloned());
        if let Some(backup) = outcome.backup_path.as_ref() {
            backups.push(backup.display().to_string());
        }
        if matches!(outcome.action, "updated" | "unchanged") {
            installed.push(spec.name);
        }
        let mut entry = json!({
            "action": outcome.action,
            "path": target,
        });
        if matches!(outcome.action, "updated" | "unchanged") {
            entry["manifest_sha256"] = json!(bundle.manifest_sha256);
            entry["file_count"] = json!(bundle.manifest.files.len());
        }
        if let Some(backup) = outcome.backup_path.as_ref() {
            entry["backup_path"] = json!(backup);
        }
        skills.insert(spec.name.to_owned(), entry);
        if spec.name == HERDR_MCP_SPEC.name {
            primary = Some((
                target,
                outcome,
                bundle.manifest_sha256.clone(),
                bundle.manifest.files.len(),
            ));
        }
    }

    if config.selects(AgentSkillTarget::Herdr) {
        warnings.push(
            "agent_skill.targets includes retired 'herdr'; it has been consolidated into 'herdr-mcp' and any managed 'herdr' bundle will be pruned"
                .to_owned(),
        );
    }

    for spec in MANAGED_SPECS {
        if spec.target == AgentSkillTarget::HerdrMcp && config.selects(spec.target) {
            continue;
        }
        let pruned = prune_unselected_skill(home, &managed_root, spec)?;
        warnings.extend(pruned.warnings.iter().cloned());
        let mut entry = json!({
            "action": pruned.action,
            "path": managed_root.join(spec.name),
            "removed_links": pruned.removed_links,
        });
        if let Some(backup) = pruned.backup_path.as_deref() {
            entry["backup_path"] = json!(backup);
        }
        skills.insert(spec.name.to_owned(), entry);
    }

    let symlink_outcomes = reconcile_skill_symlinks(
        home,
        &managed_root,
        &installed,
        &DEFAULT_AGENT_SKILL_LINK_DIRS,
    )?;
    let mut symlinks_json = Vec::with_capacity(symlink_outcomes.len());
    for item in symlink_outcomes {
        symlinks_json.push(json!({
            "skill": item.skill,
            "link_path": item.link_path,
            "target_path": item.target_path,
            "action": item.action,
        }));
    }

    let (primary_target, primary_outcome, primary_sha, primary_files) =
        primary.ok_or_else(|| "primary herdr-mcp skill missing from sync plan".to_owned())?;

    let mut result = json!({
        "ok": true,
        "action": primary_outcome.action,
        "path": primary_target,
        "mode": selection_mode(config),
        "runtime_version": source.runtime_version,
        "runtime_channel": source.runtime_channel,
        "source_commit": source.source_commit,
        "source_origin": source_origin,
        "manifest_sha256": primary_sha,
        "file_count": primary_files,
        "skills": Value::Object(skills),
        "symlinks": symlinks_json,
    });
    if !backups.is_empty() {
        result["backups"] = json!(backups);
    }
    if !warnings.is_empty() {
        // Every merged action already succeeded or was deliberately preserved;
        // a preserved foreign path is a non-fatal warning, never a failed sync.
        result["warnings"] = json!(warnings);
    }
    Ok(result)
}

/// `agent_skill.targets: []`: no bundle is installed or fetched. Previously
/// installed bundles are removed only when ownership and integrity still verify.
fn sync_disabled_with(home: &Path) -> Result<Value, String> {
    let managed_root = home.join(".agents/skills");
    let mut warnings = Vec::new();
    let mut skills = serde_json::Map::new();
    let mut removed_links = Vec::new();
    for spec in MANAGED_SPECS {
        let pruned = prune_unselected_skill(home, &managed_root, spec)?;
        warnings.extend(pruned.warnings.iter().cloned());
        removed_links.extend(pruned.removed_links.iter().cloned());
        let mut entry = json!({
            "action": pruned.action,
            "path": managed_root.join(spec.name),
            "removed_links": pruned.removed_links,
        });
        if let Some(backup) = pruned.backup_path.as_deref() {
            entry["backup_path"] = json!(backup);
        }
        skills.insert(spec.name.to_owned(), entry);
    }
    let mut result = json!({
        "ok": true,
        "action": "disabled",
        "mode": "none",
        "path": managed_root.join(HERDR_MCP_SPEC.name),
        "skills": Value::Object(skills),
        "removed_links": removed_links,
        "symlinks": [],
    });
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings);
    }
    Ok(result)
}

fn current_source_identity(config: &crate::config::Config) -> Result<SourceIdentity, String> {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(SKILL_HEALTH_TIMEOUT)
        .timeout(SKILL_HEALTH_TIMEOUT)
        .build()
        .map_err(|error| format!("cannot create local runtime identity client: {error}"))?;
    let response = client
        .get(format!("http://127.0.0.1:{}/health", config.runtime_port))
        .send()
        .map_err(|error| format!("cannot read active runtime identity: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "active runtime identity returned HTTP {}",
            response.status().as_u16()
        ));
    }
    if response
        .content_length()
        .is_some_and(|content_length| content_length > MAX_MANIFEST_BYTES as u64)
    {
        return Err("active runtime identity exceeds the size limit".to_owned());
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("cannot read active runtime identity body: {error}"))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err("active runtime identity exceeds the size limit".to_owned());
    }
    let health: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("active runtime identity is invalid JSON: {error}"))?;
    if health.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("active runtime health is not ready".to_owned());
    }
    let build = health
        .get("build")
        .and_then(Value::as_object)
        .ok_or_else(|| "active runtime health is missing build identity".to_owned())?;
    if build.get("source_dirty").and_then(Value::as_bool) == Some(true) {
        return Err(
            "active runtime source is dirty; refusing to label repository Skill content as an exact runtime version"
                .to_owned(),
        );
    }
    let source_commit = build
        .get("source_commit")
        .and_then(Value::as_str)
        .or_else(|| build.get("commit").and_then(Value::as_str))
        .filter(|value| valid_commit(value))
        .ok_or_else(|| {
            "active runtime has no exact repository source commit; cannot version the local agent Skill"
                .to_owned()
        })?;
    let runtime_version = health
        .get("version")
        .and_then(Value::as_str)
        .or_else(|| build.get("server_version").and_then(Value::as_str))
        .filter(|value| valid_identity_text(value, 128))
        .ok_or_else(|| "active runtime version identity is invalid".to_owned())?;
    let runtime_channel = health
        .get("channel")
        .and_then(Value::as_str)
        .or_else(|| build.get("channel").and_then(Value::as_str))
        .filter(|value| valid_identity_text(value, 32))
        .ok_or_else(|| "active runtime channel identity is invalid".to_owned())?;
    Ok(SourceIdentity {
        runtime_version: runtime_version.to_owned(),
        runtime_channel: runtime_channel.to_owned(),
        source_commit: source_commit.to_owned(),
    })
}

#[cfg(test)]
fn fetch_bundle<F>(source: &SourceIdentity, fetch: F) -> Result<SkillBundle, String>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    fetch_bundle_for(HERDR_MCP_SPEC, source, fetch)
}

fn fetch_bundle_for<F>(
    spec: SkillSpec,
    source: &SourceIdentity,
    mut fetch: F,
) -> Result<SkillBundle, String>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    if !valid_commit(&source.source_commit) {
        return Err("agent Skill source commit is invalid".to_owned());
    }
    let manifest_bytes = fetch(spec.source_manifest, MAX_MANIFEST_BYTES)?;
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err("agent Skill manifest exceeds the size limit".to_owned());
    }
    let manifest_sha256 = sha256_bytes(&manifest_bytes);
    let manifest: SkillManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("agent Skill manifest is invalid JSON: {error}"))?;
    validate_manifest_for(&manifest, spec.name)?;
    let mut total = 0usize;
    let mut files = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        let repo_path = format!("{}/{}", spec.source_root, entry.path);
        let bytes = fetch(&repo_path, MAX_SKILL_FILE_BYTES)?;
        if bytes.len() > MAX_SKILL_FILE_BYTES {
            return Err(format!(
                "agent Skill file {} exceeds the size limit",
                entry.path
            ));
        }
        total = total.saturating_add(bytes.len());
        if total > MAX_SKILL_TOTAL_BYTES {
            return Err("agent Skill bundle exceeds the total size limit".to_owned());
        }
        let observed = sha256_bytes(&bytes);
        if observed != entry.sha256 {
            return Err(format!(
                "agent Skill file digest mismatch for {}: expected {}, observed {}",
                entry.path, entry.sha256, observed
            ));
        }
        files.push((entry.path.clone(), bytes));
    }
    let entrypoint = files
        .iter()
        .find(|(path, _)| path == "SKILL.md")
        .map(|(_, bytes)| bytes.as_slice())
        .ok_or_else(|| "agent Skill bundle is missing SKILL.md".to_owned())?;
    validate_skill_entrypoint_for(entrypoint, spec.name)?;
    Ok(SkillBundle {
        manifest_bytes,
        manifest_sha256,
        manifest,
        files,
    })
}

#[cfg(test)]
fn validate_skill_entrypoint(bytes: &[u8]) -> Result<(), String> {
    validate_skill_entrypoint_for(bytes, SKILL_NAME)
}

fn validate_skill_entrypoint_for(bytes: &[u8], expected_name: &str) -> Result<(), String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "agent Skill SKILL.md is not valid UTF-8".to_owned())?;
    let body = text
        .strip_prefix("---\n")
        .ok_or_else(|| "agent Skill SKILL.md is missing YAML frontmatter".to_owned())?;
    let (frontmatter, _) = body
        .split_once("\n---\n")
        .ok_or_else(|| "agent Skill SKILL.md has unterminated YAML frontmatter".to_owned())?;
    let mut name = None;
    let mut description = None;
    for line in frontmatter.lines() {
        if let Some(value) = line.strip_prefix("name: ") {
            name = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("description: ") {
            let parsed: String = serde_json::from_str(value).map_err(|_| {
                "agent Skill description must be a JSON-compatible quoted YAML scalar".to_owned()
            })?;
            description = Some(parsed);
        }
    }
    if name != Some(expected_name) {
        return Err("agent Skill SKILL.md frontmatter name mismatch".to_owned());
    }
    let description = description
        .ok_or_else(|| "agent Skill SKILL.md frontmatter is missing description".to_owned())?;
    if !valid_identity_text(&description, 2048) {
        return Err("agent Skill SKILL.md frontmatter description is invalid".to_owned());
    }
    Ok(())
}

fn fetch_local_git_file(
    repo: &Path,
    source_commit: &str,
    repo_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if !valid_commit(source_commit) || !valid_repo_path(repo_path) {
        return Err("invalid local DEV agent Skill repository source identity".to_owned());
    }
    let object = format!("{source_commit}:{repo_path}");
    let size_output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-s", object.as_str()])
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()
        .map_err(|error| {
            format!(
                "cannot inspect exact DEV agent Skill source {repo_path} in {}: {error}",
                repo.display()
            )
        })?;
    if !size_output.status.success() {
        return Err(format!(
            "exact DEV agent Skill source {repo_path} is unavailable at {source_commit} in {}",
            repo.display()
        ));
    }
    let size_text = String::from_utf8(size_output.stdout)
        .map_err(|_| format!("invalid Git size for DEV agent Skill source {repo_path}"))?;
    let size = size_text
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid Git size for DEV agent Skill source {repo_path}"))?;
    if size > max_bytes {
        return Err(format!(
            "DEV agent Skill source {repo_path} exceeds the size limit"
        ));
    }

    let content_output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "blob", object.as_str()])
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()
        .map_err(|error| {
            format!(
                "cannot read exact DEV agent Skill source {repo_path} in {}: {error}",
                repo.display()
            )
        })?;
    if !content_output.status.success() {
        return Err(format!(
            "cannot read exact DEV agent Skill source {repo_path} at {source_commit} in {}",
            repo.display()
        ));
    }
    if content_output.stdout.len() != size || content_output.stdout.len() > max_bytes {
        return Err(format!(
            "DEV agent Skill source {repo_path} changed or exceeded the size limit while reading"
        ));
    }
    Ok(content_output.stdout)
}

fn remaining_fetch_timeout(deadline: Instant, now: Instant) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Err("agent Skill refresh timed out".to_owned());
    }
    Ok(remaining.min(SKILL_FETCH_REQUEST_TIMEOUT))
}

fn build_raw_repo_request(
    client: &Client,
    url: &Url,
    timeout: Duration,
) -> reqwest::blocking::RequestBuilder {
    client.get(url.clone()).timeout(timeout)
}

fn fetch_repo_file(
    client: &Client,
    source_commit: &str,
    repo_path: &str,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let timeout = remaining_fetch_timeout(deadline, Instant::now())?;
    let url = raw_repo_url(source_commit, repo_path)?;
    let response = build_raw_repo_request(client, &url, timeout)
        .send()
        .map_err(|error| format!("cannot fetch agent Skill source {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "agent Skill source fetch returned HTTP {} for {repo_path}",
            response.status().as_u16()
        ));
    }
    if response
        .content_length()
        .is_some_and(|content_length| content_length > max_bytes as u64)
    {
        return Err(format!(
            "agent Skill source {repo_path} exceeds the size limit"
        ));
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("cannot read agent Skill source {repo_path}: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "agent Skill source {repo_path} exceeds the size limit"
        ));
    }
    Ok(bytes.to_vec())
}

fn raw_repo_url(source_commit: &str, repo_path: &str) -> Result<Url, String> {
    if !valid_commit(source_commit) || !valid_repo_path(repo_path) {
        return Err("invalid agent Skill repository source identity".to_owned());
    }
    Url::parse(&format!(
        "https://raw.githubusercontent.com/{}/{source_commit}/{repo_path}",
        crate::release_trust::RELEASE_REPOSITORY
    ))
    .map_err(|error| format!("cannot construct agent Skill source URL: {error}"))
}

#[cfg(test)]
fn validate_manifest(manifest: &SkillManifest) -> Result<(), String> {
    validate_manifest_for(manifest, SKILL_NAME)
}

fn validate_manifest_for(manifest: &SkillManifest, expected_skill: &str) -> Result<(), String> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION || manifest.skill != expected_skill {
        return Err("agent Skill manifest identity mismatch".to_owned());
    }
    if manifest.files.is_empty() || manifest.files.len() > MAX_SKILL_FILES {
        return Err("agent Skill manifest file count is invalid".to_owned());
    }
    let mut seen = BTreeSet::new();
    let mut has_entrypoint = false;
    for entry in &manifest.files {
        if !valid_skill_relative_path(&entry.path) || !valid_sha256(&entry.sha256) {
            return Err(format!(
                "agent Skill manifest entry is invalid: {}",
                entry.path
            ));
        }
        if !seen.insert(entry.path.as_str()) {
            return Err(format!(
                "agent Skill manifest contains duplicate path: {}",
                entry.path
            ));
        }
        has_entrypoint |= entry.path == "SKILL.md";
    }
    if !has_entrypoint {
        return Err("agent Skill manifest is missing SKILL.md".to_owned());
    }
    Ok(())
}

/// Outcome of refreshing one installed Skill. Activation is reported as success
/// even when a post-activation cleanup step fails: the new content is already
/// live, so a leftover backup is a non-fatal warning rather than a failed sync.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallOutcome {
    action: &'static str,
    backup_path: Option<PathBuf>,
    warnings: Vec<String>,
}

/// Outcome of removing a Skill this runtime no longer selects.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PruneOutcome {
    action: &'static str,
    removed_links: Vec<String>,
    warnings: Vec<String>,
    backup_path: Option<String>,
}

#[cfg(test)]
fn install_bundle(
    target: &Path,
    source: &SourceIdentity,
    bundle: &SkillBundle,
) -> Result<InstallOutcome, String> {
    install_bundle_for(target, HERDR_MCP_SPEC, source, bundle)
}

fn install_bundle_for(
    target: &Path,
    spec: SkillSpec,
    source: &SourceIdentity,
    bundle: &SkillBundle,
) -> Result<InstallOutcome, String> {
    install_bundle_with_spec(target, spec, source, bundle, |backup: &Path| {
        if backup.is_dir() && !backup.is_symlink() {
            fs::remove_dir_all(backup)
        } else {
            fs::remove_file(backup)
        }
    })
}

#[cfg(test)]
fn install_bundle_with<F>(
    target: &Path,
    source: &SourceIdentity,
    bundle: &SkillBundle,
    remove_backup: F,
) -> Result<InstallOutcome, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    install_bundle_with_spec(target, HERDR_MCP_SPEC, source, bundle, remove_backup)
}

/// `install_bundle_for` with the post-activation temporary backup cleanup
/// injectable so a failing cleanup can be exercised deterministically in tests.
fn install_bundle_with_spec<F>(
    target: &Path,
    spec: SkillSpec,
    source: &SourceIdentity,
    bundle: &SkillBundle,
    remove_backup: F,
) -> Result<InstallOutcome, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let prior = inspect_managed_tree(target, spec);
    let prior_marker = match prior {
        TreeInspection::Absent => None,
        TreeInspection::OwnedIntact(marker) => Some(marker),
        TreeInspection::OwnedModified { marker, reason } => {
            let message = format!(
                "refusing to replace the {}-managed Skill at {} because its files were modified or added to: {reason}",
                MANAGED_BY,
                target.display()
            );
            if spec.target == AgentSkillTarget::HerdrMcp {
                return Err(message);
            }
            return Ok(InstallOutcome {
                action: "skipped_modified",
                backup_path: marker
                    .previous_unmanaged_backup
                    .as_deref()
                    .map(PathBuf::from),
                warnings: vec![format!("{message}; the existing Skill was preserved")],
            });
        }
        TreeInspection::Unmanaged => {
            let message = format!(
                "refusing to replace existing {} because it is not marked as Herdr-MCP managed",
                target.display()
            );
            if spec.target == AgentSkillTarget::HerdrMcp {
                return Err(message);
            }
            return Ok(InstallOutcome {
                action: "skipped_unmanaged",
                backup_path: None,
                warnings: vec![format!("{message}; the existing path was preserved")],
            });
        }
    };

    if let Some(marker) = prior_marker.as_ref()
        && marker.source_commit == source.source_commit
        && marker.runtime_version == source.runtime_version
        && marker.runtime_channel == source.runtime_channel
        && marker.manifest_sha256 == bundle.manifest_sha256
    {
        return Ok(InstallOutcome {
            action: "unchanged",
            backup_path: marker
                .previous_unmanaged_backup
                .as_deref()
                .map(PathBuf::from),
            warnings: Vec::new(),
        });
    }

    let parent = target
        .parent()
        .ok_or_else(|| "agent Skill target has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create agent Skill parent directory {}: {error}",
            parent.display()
        )
    })?;

    let inherited_backup = prior_marker.as_ref().and_then(|marker| {
        marker
            .previous_unmanaged_backup
            .as_deref()
            .map(PathBuf::from)
    });

    let nonce = next_nonce();
    let staging = parent.join(format!(".{}.staging-{nonce}", spec.name));
    let swap_backup = parent.join(format!(".{}.backup-{nonce}", spec.name));
    if staging.exists() || swap_backup.exists() {
        return Err("agent Skill staging path collision".to_owned());
    }
    let staged = stage_bundle(
        &staging,
        source,
        bundle,
        inherited_backup.as_deref().map(|p| p.display().to_string()),
    );
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    // Re-check ownership before swapping to avoid racing concurrent changes:
    // the tree must still be absent or the exact marker we verified.
    let state_changed = match (&prior_marker, inspect_managed_tree(target, spec)) {
        (None, TreeInspection::Absent) => false,
        (Some(prev), TreeInspection::OwnedIntact(now)) => prev != &now,
        _ => true,
    };
    if state_changed {
        let _ = fs::remove_dir_all(&staging);
        return Err(
            "agent Skill target changed while the refresh was staged; refusing to replace it"
                .to_owned(),
        );
    }

    if prior_marker.is_some() {
        fs::rename(target, &swap_backup).map_err(|error| {
            let _ = fs::remove_dir_all(&staging);
            format!("cannot preserve prior agent Skill before refresh: {error}")
        })?;
    }
    if let Err(error) = fs::rename(&staging, target) {
        if fs::symlink_metadata(&swap_backup).is_ok() {
            let _ = fs::rename(&swap_backup, target);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(format!(
            "cannot activate refreshed agent Skill; prior version restored when possible: {error}"
        ));
    }

    let mut warnings = Vec::new();
    if fs::symlink_metadata(&swap_backup).is_ok()
        && let Err(error) = remove_backup(&swap_backup)
    {
        let warning = format!(
            "agent Skill refresh succeeded but the previous version backup {} could not be removed: {error}",
            swap_backup.display()
        );
        eprintln!("herdr-mcp: {warning}");
        warnings.push(warning);
    }

    Ok(InstallOutcome {
        action: "updated",
        backup_path: inherited_backup,
        warnings,
    })
}

/// Remove a Skill directory this runtime no longer selects. Removal requires the
/// full ownership proof: a valid marker, the installed manifest matching that
/// marker, every listed file unmodified, and no extra file or symlink anywhere
/// in the tree. A directory that fails any of those checks is preserved verbatim.
fn prune_unselected_skill(
    home: &Path,
    managed_root: &Path,
    spec: SkillSpec,
) -> Result<PruneOutcome, String> {
    let target = managed_root.join(spec.name);
    match inspect_managed_tree(&target, spec) {
        TreeInspection::Absent => Ok(PruneOutcome {
            action: "not_installed",
            removed_links: Vec::new(),
            warnings: Vec::new(),
            backup_path: None,
        }),
        TreeInspection::Unmanaged => Ok(PruneOutcome {
            action: "preserved_unmanaged",
            removed_links: Vec::new(),
            warnings: vec![format!(
                "kept {} because it is not marked as Herdr-MCP managed",
                target.display()
            )],
            backup_path: None,
        }),
        TreeInspection::OwnedModified { marker, reason } => Ok(PruneOutcome {
            action: "preserved_modified",
            removed_links: Vec::new(),
            warnings: vec![format!(
                "kept {} because it was modified or extended after install: {reason}",
                target.display()
            )],
            backup_path: marker.previous_unmanaged_backup,
        }),
        TreeInspection::OwnedIntact(marker) => {
            // Collect the visibility links first, while the managed directory
            // still exists so a link can be proven to resolve to it.
            let owned_links = owned_skill_links(home, managed_root, spec.name);
            // Re-prove ownership immediately before deletion, then stage the
            // directory so no partially removed tree is ever left in place.
            let rechecked = inspect_managed_tree(&target, spec);
            if !matches!(&rechecked, TreeInspection::OwnedIntact(now) if now == &marker) {
                let (action, warning) = match rechecked {
                    TreeInspection::OwnedModified { reason, .. } => (
                        "preserved_modified",
                        format!(
                            "kept {} because ownership could not be re-verified before removal: {reason}",
                            target.display()
                        ),
                    ),
                    _ => (
                        "preserved_unmanaged",
                        format!(
                            "kept {} because ownership could not be re-verified before removal",
                            target.display()
                        ),
                    ),
                };
                return Ok(PruneOutcome {
                    action,
                    removed_links: Vec::new(),
                    warnings: vec![warning],
                    backup_path: marker.previous_unmanaged_backup,
                });
            }
            let parent = target
                .parent()
                .ok_or_else(|| "agent Skill target has no parent directory".to_owned())?;
            let staging = parent.join(format!(".{}.prune-{}", spec.name, next_nonce()));
            if fs::symlink_metadata(&staging).is_ok() {
                return Err("agent Skill prune staging path collision".to_owned());
            }
            fs::rename(&target, &staging).map_err(|error| {
                format!(
                    "cannot stage deselected agent Skill {} for removal: {error}",
                    target.display()
                )
            })?;
            // The tree may have been swapped or edited between the recheck and
            // the rename; prove the staged tree is still the same owned,
            // unmodified install before deleting anything. A changed tree is
            // kept at the staging path: renaming it back could replace an
            // entry created at the original path in the meantime.
            let staged = inspect_managed_tree(&staging, spec);
            if !matches!(&staged, TreeInspection::OwnedIntact(now) if now == &marker) {
                return Ok(PruneOutcome {
                    action: "preserved_modified",
                    removed_links: Vec::new(),
                    warnings: vec![format!(
                        "kept {} at {} because it changed while being staged for removal",
                        target.display(),
                        staging.display()
                    )],
                    backup_path: marker.previous_unmanaged_backup,
                });
            }
            let mut warnings = Vec::new();
            let removal = read_marked_manifest(&staging, spec, &marker)
                .map_err(std::io::Error::other)
                .and_then(|manifest| remove_owned_entries(&staging, &manifest));
            match removal {
                Ok(true) => {}
                Ok(false) => warnings.push(format!(
                    "removed {} but kept files added during removal at {}",
                    target.display(),
                    staging.display()
                )),
                Err(error) => {
                    return Err(format!(
                        "cannot remove deselected agent Skill {} (remaining copy left at {}): {error}",
                        target.display(),
                        staging.display()
                    ));
                }
            }

            let mut removed_links = Vec::new();
            for (link, recorded) in owned_links {
                match prune_recorded_link(&link, &recorded) {
                    Ok(true) => removed_links.push(link.display().to_string()),
                    Ok(false) => warnings.push(format!(
                        "removed {} but its link {} changed and was not removed",
                        target.display(),
                        link.display()
                    )),
                    Err(error) => warnings.push(format!(
                        "removed {} but could not remove its link {}: {error}",
                        target.display(),
                        link.display()
                    )),
                }
            }
            Ok(PruneOutcome {
                action: "removed",
                removed_links,
                warnings,
                backup_path: marker.previous_unmanaged_backup,
            })
        }
    }
}

/// Atomically moves `link` to a private staging name, then deletes it only if
/// the staged entry is still a symlink with the recorded raw target. A changed
/// symlink is recreated at `link` with create-exclusive semantics, so nothing
/// created there meanwhile is replaced; anything else stays at the staging
/// path. Returns `Ok(false)` when the entry was kept.
fn prune_recorded_link(link: &Path, recorded: &Path) -> std::io::Result<bool> {
    let Some(parent) = link.parent() else {
        return Ok(false);
    };
    let name = link
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staging = parent.join(format!(".{name}.prune-{}", next_nonce()));
    if fs::symlink_metadata(&staging).is_ok() {
        return Ok(false);
    }
    match fs::rename(link, &staging) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let unchanged = fs::symlink_metadata(&staging).is_ok_and(|meta| meta.file_type().is_symlink())
        && fs::read_link(&staging).ok().as_deref() == Some(recorded);
    if unchanged {
        remove_symlink(&staging)?;
        return Ok(true);
    }
    if let Ok(current) = fs::read_link(&staging)
        && create_symlink(&current, link).is_ok()
    {
        remove_symlink(&staging)?;
    }
    Ok(false)
}

/// Returns each visibility link that resolves to the managed Skill together
/// with its raw recorded target, so removal can re-check it was not repointed.
fn owned_skill_links(home: &Path, managed_root: &Path, skill: &str) -> Vec<(PathBuf, PathBuf)> {
    let Some(canonical_target) = fs::canonicalize(managed_root.join(skill)).ok() else {
        return Vec::new();
    };
    let mut links = Vec::new();
    for link_dir in agent_link_dirs(home, managed_root, &DEFAULT_AGENT_SKILL_LINK_DIRS) {
        // A directory that resolves to the managed root already exposes the
        // Skill; it holds no per-skill link this runtime created.
        if link_dir.covers_managed_root {
            continue;
        }
        let link = link_dir.dir.join(skill);
        // Read the raw target once and prove that exact value resolves to the
        // managed Skill, so the recorded target is the one that was verified.
        let Ok(recorded) = fs::read_link(&link) else {
            continue;
        };
        let resolved = if recorded.is_absolute() {
            recorded.clone()
        } else {
            link_dir.dir.join(&recorded)
        };
        match fs::canonicalize(&resolved) {
            Ok(path) if path == canonical_target => links.push((link, recorded)),
            _ => {}
        }
    }
    links
}

#[derive(Debug, PartialEq, Eq)]
enum TreeInspection {
    Absent,
    /// The path exists but carries no valid Herdr-MCP marker, or is not a real
    /// directory. This runtime never claims or rewrites such a path.
    Unmanaged,
    /// Marker and installed manifest prove ownership, and the tree still holds
    /// exactly the listed files with the listed digests.
    OwnedIntact(InstalledMarker),
    /// The marker exists but the tree no longer matches it.
    OwnedModified {
        marker: InstalledMarker,
        reason: String,
    },
}

fn inspect_managed_tree(target: &Path, spec: SkillSpec) -> TreeInspection {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TreeInspection::Absent;
        }
        Err(_) => return TreeInspection::Unmanaged,
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return TreeInspection::Unmanaged;
    }
    let marker = match read_marker(target) {
        Ok(marker) => marker,
        Err(_) => return TreeInspection::Unmanaged,
    };
    match verify_owned_tree(target, spec, &marker) {
        Ok(()) => TreeInspection::OwnedIntact(marker),
        Err(reason) => TreeInspection::OwnedModified { marker, reason },
    }
}

fn verify_owned_tree(
    target: &Path,
    spec: SkillSpec,
    marker: &InstalledMarker,
) -> Result<(), String> {
    let manifest = read_marked_manifest(target, spec, marker)?;
    verify_installed_files(target, &manifest)?;
    verify_no_unlisted_entries(target, &manifest)
}

fn read_marked_manifest(
    target: &Path,
    spec: SkillSpec,
    marker: &InstalledMarker,
) -> Result<SkillManifest, String> {
    let manifest_bytes =
        read_bounded_regular_file(&target.join(INSTALLED_MANIFEST), MAX_MANIFEST_BYTES)
            .map_err(|error| format!("installed source manifest is unreadable: {error}"))?;
    if sha256_bytes(&manifest_bytes) != marker.manifest_sha256 {
        return Err("installed source manifest does not match the ownership marker".to_owned());
    }
    let manifest: SkillManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("installed source manifest is invalid JSON: {error}"))?;
    validate_manifest_for(&manifest, spec.name)?;
    Ok(manifest)
}

/// Files and directories (relative, `/`-separated) a managed install owns.
fn owned_entries(manifest: &SkillManifest) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut files: BTreeSet<String> = manifest
        .files
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    files.insert(INSTALLED_MARKER.to_owned());
    files.insert(INSTALLED_MANIFEST.to_owned());
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for path in &files {
        let mut remainder = path.as_str();
        while let Some((parent, _)) = remainder.rsplit_once('/') {
            dirs.insert(parent.to_owned());
            remainder = parent;
        }
    }
    (files, dirs)
}

/// Deletes only the entries the install owns, then removes directories
/// non-recursively, so anything written into the tree after verification
/// survives. Every entry is reached from a descriptor pinned on `root` without
/// following symlinks, so a directory swapped for a symlink after verification
/// can never redirect a deletion outside the tree. Returns `Ok(false)` when
/// unlisted or replaced entries kept `root` in place.
///
/// Accepted residual: POSIX has no compare-and-unlink, so a process that holds
/// a descriptor on the private staging directory and swaps a listed file for
/// its own between re-verification and `unlinkat` loses that file. Path-based
/// writers cannot reach the staging name.
#[cfg(unix)]
fn remove_owned_entries(root: &Path, manifest: &SkillManifest) -> std::io::Result<bool> {
    use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};
    use std::os::fd::OwnedFd;

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root_fd = openat(rustix::fs::CWD, root, dir_flags, Mode::empty())?;
    // Opens the parent of `rel` one component at a time; a component that is
    // no longer a real directory fails the walk and the entry is skipped.
    let open_parent = |rel: &str| -> Option<(OwnedFd, String)> {
        let (parents, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let mut fd = openat(&root_fd, ".", dir_flags, Mode::empty()).ok()?;
        for component in parents.split('/').filter(|part| !part.is_empty()) {
            fd = openat(&fd, component, dir_flags, Mode::empty()).ok()?;
        }
        Some((fd, name.to_owned()))
    };

    let (files, dirs) = owned_entries(manifest);
    for file in &files {
        let Some((parent, name)) = open_parent(file) else {
            continue;
        };
        match unlinkat(&parent, name.as_str(), AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut dirs: Vec<&String> = dirs.iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.matches('/').count()));
    for dir in dirs {
        if let Some((parent, name)) = open_parent(dir) {
            let _ = unlinkat(&parent, name.as_str(), AtFlags::REMOVEDIR);
        }
    }
    drop(root_fd);
    match fs::remove_dir(root) {
        Ok(()) => Ok(true),
        Err(_) if fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_some()) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Windows variant: refuses to delete through any path component that is not
/// a real directory. Unlike the Unix descriptor walk this is check-then-act;
/// creating the racing symlink needs symlink privilege on Windows.
#[cfg(not(unix))]
fn remove_owned_entries(root: &Path, manifest: &SkillManifest) -> std::io::Result<bool> {
    let real_dirs_only = |rel: &str| {
        let mut path = root.to_path_buf();
        let parents = rel.rsplit_once('/').map_or("", |(parents, _)| parents);
        std::iter::once("")
            .chain(parents.split('/').filter(|part| !part.is_empty()))
            .all(|component| {
                if !component.is_empty() {
                    path.push(component);
                }
                fs::symlink_metadata(&path)
                    .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            })
    };
    let (files, dirs) = owned_entries(manifest);
    for file in &files {
        if !real_dirs_only(file) {
            continue;
        }
        match fs::remove_file(root.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut dirs: Vec<&String> = dirs.iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.matches('/').count()));
    for dir in dirs {
        if real_dirs_only(dir) {
            let _ = fs::remove_dir(root.join(dir));
        }
    }
    match fs::remove_dir(root) {
        Ok(()) => Ok(true),
        Err(_) if fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_some()) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Walk the installed tree and reject anything the manifest does not list. Extra
/// files, extra directories, and symlinks mean the tree can no longer be proven
/// ours, so it is treated as modified rather than removable.
fn verify_no_unlisted_entries(target: &Path, manifest: &SkillManifest) -> Result<(), String> {
    let (allowed_files, allowed_dirs) = owned_entries(manifest);
    walk_installed_tree(target, "", 0, &allowed_files, &allowed_dirs)
}

fn walk_installed_tree(
    root: &Path,
    prefix: &str,
    depth: usize,
    allowed_files: &BTreeSet<String>,
    allowed_dirs: &BTreeSet<String>,
) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err("installed Skill tree is deeper than the supported layout".to_owned());
    }
    let dir = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let entries = fs::read_dir(&dir)
        .map_err(|error| format!("cannot inspect installed Skill {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!("cannot inspect installed Skill {}: {error}", dir.display())
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|error| format!("cannot inspect installed Skill entry {relative}: {error}"))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "installed Skill contains an unexpected symlink at {relative}"
            ));
        }
        if file_type.is_dir() {
            if !allowed_dirs.contains(&relative) {
                return Err(format!(
                    "installed Skill contains an unexpected directory at {relative}"
                ));
            }
            walk_installed_tree(root, &relative, depth + 1, allowed_files, allowed_dirs)?;
            continue;
        }
        if !file_type.is_file() || !allowed_files.contains(&relative) {
            return Err(format!(
                "installed Skill contains an unexpected file at {relative}"
            ));
        }
    }
    Ok(())
}

fn stage_bundle(
    staging: &Path,
    source: &SourceIdentity,
    bundle: &SkillBundle,
    previous_unmanaged_backup: Option<String>,
) -> Result<(), String> {
    fs::create_dir(staging).map_err(|error| {
        format!(
            "cannot create agent Skill staging directory {}: {error}",
            staging.display()
        )
    })?;
    for (relative, bytes) in &bundle.files {
        let destination = staging.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create agent Skill staging directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        fs::write(&destination, bytes).map_err(|error| {
            format!(
                "cannot write staged agent Skill file {}: {error}",
                destination.display()
            )
        })?;
    }
    fs::write(staging.join(INSTALLED_MANIFEST), &bundle.manifest_bytes)
        .map_err(|error| format!("cannot write staged agent Skill source manifest: {error}"))?;
    let marker = InstalledMarker {
        schema_version: MARKER_SCHEMA_VERSION,
        managed_by: MANAGED_BY.to_owned(),
        runtime_version: source.runtime_version.clone(),
        runtime_channel: source.runtime_channel.clone(),
        source_commit: source.source_commit.clone(),
        manifest_sha256: bundle.manifest_sha256.clone(),
        installed_at_ms: now_ms(),
        previous_unmanaged_backup,
    };
    let marker_bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|error| format!("cannot encode agent Skill ownership marker: {error}"))?;
    fs::write(staging.join(INSTALLED_MARKER), marker_bytes)
        .map_err(|error| format!("cannot write agent Skill ownership marker: {error}"))?;
    verify_installed_files(staging, &bundle.manifest)?;
    Ok(())
}

struct AgentLinkDir {
    dir: PathBuf,
    /// The directory itself resolves to the managed root, so it already holds
    /// every managed Skill and must never be mutated.
    covers_managed_root: bool,
}

fn agent_link_dirs(home: &Path, managed_root: &Path, link_dirs: &[&str]) -> Vec<AgentLinkDir> {
    let canonical_managed_root = fs::canonicalize(managed_root).ok();
    link_dirs
        .iter()
        .filter_map(|rel_dir| {
            let dir = home.join(rel_dir);
            if !fs::metadata(&dir).ok()?.is_dir() {
                return None;
            }
            let covers_managed_root = canonical_managed_root.is_some()
                && fs::canonicalize(&dir).ok() == canonical_managed_root;
            Some(AgentLinkDir {
                dir,
                covers_managed_root,
            })
        })
        .collect()
}

/// Create a visibility link only where no path exists yet, and leave every
/// existing path alone. A link that already resolves to the managed Skill needs
/// no change; a foreign link or a real directory stays untouched because a
/// matching destination proves visibility, never who created the path.
fn reconcile_skill_symlinks(
    home: &Path,
    managed_root: &Path,
    installed: &[&'static str],
    link_dirs: &[&str],
) -> Result<Vec<SymlinkOutcome>, String> {
    let mut outcomes = Vec::new();
    for link_dir in agent_link_dirs(home, managed_root, link_dirs) {
        let dir = link_dir.dir;
        // A dir symlink to managed_root already exposes every managed Skill.
        if link_dir.covers_managed_root {
            for &skill_name in installed {
                outcomes.push(SymlinkOutcome {
                    skill: skill_name.to_owned(),
                    link_path: dir.join(skill_name),
                    target_path: managed_root.join(skill_name),
                    action: "covered_by_dir_link",
                });
            }
            continue;
        }
        for &skill_name in installed {
            let link_path = dir.join(skill_name);
            let target_path = managed_root.join(skill_name);
            let canonical_target = fs::canonicalize(&target_path).ok();
            match fs::symlink_metadata(&link_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    create_symlink(&target_path, &link_path)?;
                    outcomes.push(SymlinkOutcome {
                        skill: skill_name.to_owned(),
                        link_path,
                        target_path,
                        action: "created",
                    });
                }
                Err(error) => {
                    return Err(format!(
                        "cannot inspect agent Skill symlink path {}: {error}",
                        link_path.display()
                    ));
                }
                Ok(meta) => {
                    let canonical_link = fs::canonicalize(&link_path).ok();
                    let resolves_to_target =
                        canonical_target.is_some() && canonical_link == canonical_target;
                    let exact_raw_match = meta.file_type().is_symlink()
                        && fs::read_link(&link_path).ok().as_deref() == Some(target_path.as_path());
                    let action = if resolves_to_target || exact_raw_match {
                        "unchanged"
                    } else {
                        "preserved_existing"
                    };
                    outcomes.push(SymlinkOutcome {
                        skill: skill_name.to_owned(),
                        link_path,
                        target_path,
                        action,
                    });
                }
            }
        }
    }
    Ok(outcomes)
}

/// Report managed link state separately from paths this runtime deliberately
/// leaves alone. `symlinks` only carries states a sync can act on, so a
/// preserved foreign path is never reported as actionable drift.
fn inspect_skill_symlinks(
    home: &Path,
    managed_root: &Path,
    skill_names: &[&str],
    link_dirs: &[&str],
) -> (Vec<Value>, Vec<Value>) {
    let mut managed = Vec::new();
    let mut preserved = Vec::new();
    for link_dir in agent_link_dirs(home, managed_root, link_dirs) {
        let dir = link_dir.dir;
        if link_dir.covers_managed_root {
            let dir_target = fs::read_link(&dir)
                .ok()
                .map(|path| path.display().to_string());
            for &skill_name in skill_names {
                managed.push(json!({
                    "skill": skill_name,
                    "link_path": dir.join(skill_name),
                    "expected_target": managed_root.join(skill_name),
                    "current_target": dir_target,
                    "state": "covered_by_dir_link",
                }));
            }
            continue;
        }
        for &skill_name in skill_names {
            let link_path = dir.join(skill_name);
            let target_path = managed_root.join(skill_name);
            let canonical_target = fs::canonicalize(&target_path).ok();
            match fs::symlink_metadata(&link_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    managed.push(json!({
                        "skill": skill_name,
                        "link_path": link_path,
                        "expected_target": target_path,
                        "current_target": null,
                        "state": "missing",
                    }));
                }
                Err(_) => {
                    preserved.push(json!({
                        "skill": skill_name,
                        "link_path": link_path,
                        "expected_target": target_path,
                        "current_target": null,
                        "state": "unreadable",
                    }));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    let observed = fs::read_link(&link_path)
                        .ok()
                        .map(|path| path.display().to_string());
                    let linked = observed == Some(target_path.display().to_string())
                        || (canonical_target.is_some()
                            && fs::canonicalize(&link_path).ok() == canonical_target);
                    if linked {
                        managed.push(json!({
                            "skill": skill_name,
                            "link_path": link_path,
                            "expected_target": target_path,
                            "current_target": observed,
                            "state": "linked",
                        }));
                    } else {
                        preserved.push(json!({
                            "skill": skill_name,
                            "link_path": link_path,
                            "expected_target": target_path,
                            "current_target": observed,
                            "state": "preserved_foreign_link",
                        }));
                    }
                }
                Ok(_) => {
                    preserved.push(json!({
                        "skill": skill_name,
                        "link_path": link_path,
                        "expected_target": target_path,
                        "current_target": null,
                        "state": "preserved_existing_path",
                    }));
                }
            }
        }
    }
    (managed, preserved)
}

fn create_symlink(target: &Path, link: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).map_err(|error| {
            format!(
                "cannot create symlink {} -> {}: {error}",
                link.display(),
                target.display()
            )
        })
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).map_err(|error| {
            format!(
                "cannot create symlink {} -> {}: {error}",
                link.display(),
                target.display()
            )
        })
    }
}

/// Read an ownership/metadata file only when it is a real, bounded regular file.
/// A symlink or an oversized path must fail closed before any bytes are read.
fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("{} is unreadable: {error}", path.display()))?;
    let file_type = meta.file_type();
    if !file_type.is_file() || file_type.is_symlink() || meta.len() > max_bytes as u64 {
        return Err(format!("{} is not a regular bounded file", path.display()));
    }
    let bytes =
        fs::read(path).map_err(|error| format!("{} is unreadable: {error}", path.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!("{} exceeds the size limit", path.display()));
    }
    Ok(bytes)
}

#[cfg(windows)]
fn remove_symlink(path: &Path) -> std::io::Result<()> {
    // `create_symlink` uses `symlink_dir`; RemoveFileW cannot unlink a directory
    // symlink, so Windows must use RemoveDirectoryW instead.
    fs::remove_dir(path)
}

#[cfg(unix)]
fn remove_symlink(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path)
}

fn read_marker(target: &Path) -> Result<InstalledMarker, String> {
    let path = target.join(INSTALLED_MARKER);
    let bytes = read_bounded_regular_file(&path, MAX_MANIFEST_BYTES).map_err(|_| {
        format!(
            "refusing to replace existing {} because it is not marked as Herdr-MCP managed",
            target.display()
        )
    })?;
    let marker: InstalledMarker = serde_json::from_slice(&bytes)
        .map_err(|_| "agent Skill ownership marker is invalid".to_owned())?;
    if marker.schema_version != MARKER_SCHEMA_VERSION || marker.managed_by != MANAGED_BY {
        return Err("agent Skill ownership marker does not belong to Herdr-MCP".to_owned());
    }
    if !valid_commit(&marker.source_commit) || !valid_sha256(&marker.manifest_sha256) {
        return Err("agent Skill ownership marker is corrupt".to_owned());
    }
    Ok(marker)
}

fn verify_installed_files(target: &Path, manifest: &SkillManifest) -> Result<(), String> {
    for entry in &manifest.files {
        let path = target.join(&entry.path);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("agent Skill file {} is unavailable: {error}", entry.path))?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(format!(
                "agent Skill file {} is not a regular file",
                entry.path
            ));
        }
        if metadata.len() > MAX_SKILL_FILE_BYTES as u64 {
            return Err(format!(
                "agent Skill file {} exceeds the size limit",
                entry.path
            ));
        }
        let bytes = fs::read(&path)
            .map_err(|error| format!("cannot read agent Skill file {}: {error}", entry.path))?;
        if sha256_bytes(&bytes) != entry.sha256 {
            return Err(format!(
                "agent Skill file {} failed integrity check",
                entry.path
            ));
        }
    }
    Ok(())
}

fn user_home_dir() -> Result<PathBuf, String> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "cannot determine user home directory for agent Skill".to_owned())
}

fn valid_skill_relative_path(value: &str) -> bool {
    if value == "SKILL.md" {
        return true;
    }
    if !value.starts_with("references/") || !value.ends_with(".md") {
        return false;
    }
    valid_repo_path(value)
}

fn valid_repo_path(value: &str) -> bool {
    if value.is_empty() || value.len() > 512 || value.contains('\\') {
        return false;
    }
    let path = Path::new(value);
    !path.is_absolute()
        && path.components().all(|component| match component {
            Component::Normal(part) => !part.is_empty(),
            _ => false,
        })
}

fn valid_identity_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value == value.trim()
        && !value.chars().any(char::is_control)
}

fn valid_commit(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn next_nonce() -> String {
    let seq = NONCE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{seq}", std::process::id(), now_ms())
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> SourceIdentity {
        SourceIdentity {
            runtime_version: "1.0.0-test".to_owned(),
            runtime_channel: "dev".to_owned(),
            source_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        }
    }

    fn default_config() -> AgentSkillConfig {
        AgentSkillConfig::default()
    }

    fn both_config() -> AgentSkillConfig {
        AgentSkillConfig {
            targets: vec![AgentSkillTarget::HerdrMcp, AgentSkillTarget::Herdr],
        }
    }

    fn none_config() -> AgentSkillConfig {
        AgentSkillConfig {
            targets: Vec::new(),
        }
    }

    fn test_dir(label: &str) -> PathBuf {
        let root = env::temp_dir().join(format!("herdr-mcp-agent-skill-{label}-{}", next_nonce()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn bundle_for(skill_name: &str, files: &[(&str, &[u8])]) -> SkillBundle {
        let manifest = SkillManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            skill: skill_name.to_owned(),
            files: files
                .iter()
                .map(|(path, bytes)| SkillManifestFile {
                    path: (*path).to_owned(),
                    sha256: sha256_bytes(bytes),
                })
                .collect(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        SkillBundle {
            manifest_sha256: sha256_bytes(&manifest_bytes),
            manifest_bytes,
            manifest: manifest.clone(),
            files: files
                .iter()
                .map(|(path, bytes)| ((*path).to_owned(), (*bytes).to_vec()))
                .collect(),
        }
    }

    fn bundle(files: &[(&str, &[u8])]) -> SkillBundle {
        bundle_for(SKILL_NAME, files)
    }

    fn repo_assets_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn repo_fetch(repo_root: &Path) -> impl FnMut(&str, usize) -> Result<Vec<u8>, String> + '_ {
        move |repo_path, _| fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
    }

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn skill_entrypoint_requires_a_quoted_description_scalar() {
        let valid =
            b"---\nname: herdr-mcp\ndescription: \"Recover history: safely\"\n---\n\n# Skill\n";
        validate_skill_entrypoint(valid).unwrap();

        let ambiguous =
            b"---\nname: herdr-mcp\ndescription: Recover history: safely\n---\n\n# Skill\n";
        assert!(
            validate_skill_entrypoint(ambiguous)
                .unwrap_err()
                .contains("quoted YAML scalar")
        );
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tests Unix exec bits and git worktrees skipped on Windows"
    )]
    fn local_dev_fetch_reads_exact_commit_objects_not_the_working_tree() {
        let root = test_dir("local-dev-git");
        let init = Command::new("git")
            .args(["init", "--quiet", "--object-format=sha1"])
            .arg(&root)
            .status()
            .unwrap();
        assert!(init.success());
        run_git(&root, &["config", "user.name", "Herdr Test"]);
        run_git(
            &root,
            &["config", "user.email", "herdr-test@example.invalid"],
        );

        let tracked = root.join(SOURCE_ROOT);
        fs::create_dir_all(&tracked).unwrap();
        let committed_skill =
            b"---\nname: herdr-mcp\ndescription: \"Committed skill\"\n---\n\n# Skill\n";
        let committed = bundle(&[("SKILL.md", committed_skill)]);
        fs::write(tracked.join("manifest.json"), &committed.manifest_bytes).unwrap();
        fs::write(tracked.join("SKILL.md"), committed_skill).unwrap();
        run_git(&root, &["add", "assets/local-agent-skill/herdr-mcp"]);
        run_git(&root, &["commit", "--quiet", "-m", "test skill"]);
        let commit = run_git(&root, &["rev-parse", "HEAD"]);
        assert!(valid_commit(&commit));

        fs::write(tracked.join("SKILL.md"), b"working-tree-skill").unwrap();
        let source = SourceIdentity {
            runtime_version: "1.0.0-test".to_owned(),
            runtime_channel: "dev".to_owned(),
            source_commit: commit.clone(),
        };
        let fetched = fetch_bundle(&source, |repo_path, max_bytes| {
            fetch_local_git_file(&root, &commit, repo_path, max_bytes)
        })
        .unwrap();
        assert_eq!(fetched.files[0].1, committed_skill);
        assert_ne!(
            fetched.files[0].1,
            fs::read(tracked.join("SKILL.md")).unwrap()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn install_bundle_is_atomic_from_the_callers_view_and_preserves_foreign_target() {
        let root = test_dir("atomic");
        let target = root.join(SKILL_NAME);
        let first = bundle(&[("SKILL.md", b"first"), ("references/memory.md", b"m1")]);
        assert_eq!(
            install_bundle(&target, &source(), &first).unwrap().action,
            "updated"
        );
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"first");

        let mut second_source = source();
        second_source.runtime_version = "1.0.1-test".to_owned();
        let second = bundle(&[("SKILL.md", b"second"), ("references/memory.md", b"m2")]);
        assert_eq!(
            install_bundle(&target, &second_source, &second)
                .unwrap()
                .action,
            "updated"
        );
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"second");
        assert!(verify_installed_files(&target, &second.manifest).is_ok());

        let foreign = root.join("foreign/herdr-mcp");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("SKILL.md"), b"user-owned").unwrap();
        let error = install_bundle(&foreign, &source(), &first).unwrap_err();
        assert!(error.contains("not marked as Herdr-MCP managed"));
        assert_eq!(fs::read(foreign.join("SKILL.md")).unwrap(), b"user-owned");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fetch_failure_and_digest_mismatch_do_not_touch_the_installed_skill() {
        let root = test_dir("fetch-failure");
        let target = root.join(SKILL_NAME);
        let current = bundle(&[("SKILL.md", b"current")]);
        install_bundle(&target, &source(), &current).unwrap();

        let manifest = SkillManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            skill: SKILL_NAME.to_owned(),
            files: vec![SkillManifestFile {
                path: "SKILL.md".to_owned(),
                sha256: sha256_bytes(b"expected"),
            }],
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let result = fetch_bundle(&source(), |path, _| {
            if path == SOURCE_MANIFEST {
                Ok(manifest_bytes.clone())
            } else {
                Ok(b"wrong".to_vec())
            }
        });
        assert!(result.unwrap_err().contains("digest mismatch"));
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"current");

        let tracked_root = repo_assets_root().join(SOURCE_ROOT);
        let tracked_manifest_bytes = fs::read(tracked_root.join("manifest.json")).unwrap();
        let tracked_manifest: SkillManifest =
            serde_json::from_slice(&tracked_manifest_bytes).unwrap();
        validate_manifest(&tracked_manifest).unwrap();
        verify_installed_files(&tracked_root, &tracked_manifest).unwrap();

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn install_bundle_reports_a_failed_backup_cleanup_as_a_non_fatal_warning() {
        let root = test_dir("cleanup-warning");
        let target = root.join(SKILL_NAME);
        let first = bundle(&[("SKILL.md", b"first")]);
        install_bundle(&target, &source(), &first).unwrap();

        let mut second_source = source();
        second_source.runtime_version = "1.0.1-test".to_owned();
        let second = bundle(&[("SKILL.md", b"second")]);
        let outcome = install_bundle_with(&target, &second_source, &second, |_| {
            Err(std::io::Error::other("simulated cleanup failure"))
        })
        .unwrap();

        assert_eq!(outcome.action, "updated");
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("could not be removed"));
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"second");
        assert!(verify_installed_files(&target, &second.manifest).is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn modified_or_extended_managed_skill_is_preserved_instead_of_replaced() {
        let root = test_dir("modified");
        let target = root.join(SKILL_NAME);
        let first = bundle(&[("SKILL.md", b"first")]);
        install_bundle(&target, &source(), &first).unwrap();

        // A user edit inside a listed file.
        fs::write(target.join("SKILL.md"), b"user edited").unwrap();
        let mut second_source = source();
        second_source.runtime_version = "1.0.1-test".to_owned();
        let second = bundle(&[("SKILL.md", b"second")]);
        let error = install_bundle(&target, &second_source, &second).unwrap_err();
        assert!(error.contains("modified or added to"));
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"user edited");

        // An extra file the manifest does not list, with the listed files intact.
        fs::write(target.join("SKILL.md"), b"first").unwrap();
        fs::write(target.join("notes.md"), b"user note").unwrap();
        let error = install_bundle(&target, &second_source, &second).unwrap_err();
        assert!(error.contains("unexpected file at notes.md"));
        assert_eq!(fs::read(target.join("notes.md")).unwrap(), b"user note");
        assert_eq!(fs::read(target.join("SKILL.md")).unwrap(), b"first");

        // The optional companion bundle is preserved without failing the sync.
        let herdr_target = root.join("herdr");
        let herdr_first = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"herdr-first")]);
        assert_eq!(
            install_bundle_for(&herdr_target, HERDR_SPEC, &source(), &herdr_first)
                .unwrap()
                .action,
            "updated"
        );
        fs::write(herdr_target.join("SKILL.md"), b"user herdr edit").unwrap();
        let outcome =
            install_bundle_for(&herdr_target, HERDR_SPEC, &second_source, &herdr_first).unwrap();
        assert_eq!(outcome.action, "skipped_modified");
        assert_eq!(outcome.warnings.len(), 1);
        assert_eq!(
            fs::read(herdr_target.join("SKILL.md")).unwrap(),
            b"user herdr edit"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tracked_skill_bundle_is_valid_and_retires_legacy_herdr() {
        let repo_root = repo_assets_root();
        assert!(
            !repo_root.join(HERDR_SOURCE_ROOT).exists(),
            "legacy assets/local-agent-skill/herdr directory should be retired"
        );

        let root = repo_root.join(HERDR_MCP_SPEC.source_root);
        let manifest_bytes = fs::read(root.join("manifest.json")).unwrap();
        let manifest: SkillManifest = serde_json::from_slice(&manifest_bytes).unwrap();
        validate_manifest_for(&manifest, HERDR_MCP_SPEC.name).unwrap();
        verify_installed_files(&root, &manifest).unwrap();
        let skill_bytes = fs::read(root.join("SKILL.md")).unwrap();
        validate_skill_entrypoint_for(&skill_bytes, HERDR_MCP_SPEC.name).unwrap();

        let runtime_ref = fs::read_to_string(
            repo_root
                .join(SOURCE_ROOT)
                .join("references/herdr-runtime.md"),
        )
        .unwrap();
        for required in [
            "HC_TERMINAL_ID",
            "HERDR_ENV=1",
            "HERDR_PANE_ID",
            "herdr-app ls",
            "hc get \"$HC_TERMINAL_ID\"",
            "hc --skill",
            "herdr-app --skill",
            "herdr --help",
            "/health",
            "herdr-mcp status",
            "loopback_open",
            "herdr-mcp device list",
            "herdr-mcp agent dispatch",
            "herdr-mcp agent dispatch / status / inbox",
            "herdr_mcp.core.status",
            "herdr_mcp.core.terminals.list",
            "herdr_mcp.core.terminals.get",
            "herdr_mcp.core.terminals.read",
            "herdr_mcp.core.terminals.send",
            "herdr_mcp.terminal.list",
            "herdr_mcp.terminal.read",
            "herdr_mcp.terminal.search",
            "hc keys <t> enter",
            "<hc from=",
            "<hc from=\"$HC_TERMINAL_ID\">",
            "bare shell",
        ] {
            assert!(
                runtime_ref.contains(required),
                "references/herdr-runtime.md missing required guidance: {required}"
            );
        }
        assert!(
            !runtime_ref.contains("Never wrap CLI-sent commands"),
            "references/herdr-runtime.md must not contain the old blanket <hc from> ban"
        );

        let main_skill = fs::read_to_string(repo_root.join(SOURCE_ROOT).join("SKILL.md")).unwrap();
        for required in [
            "agent_skill.targets",
            "references/herdr-runtime.md",
            "herdr-mcp agent-skill status",
            "herdr-mcp agent-skill sync",
        ] {
            assert!(
                main_skill.contains(required),
                "assets/local-agent-skill/herdr-mcp/SKILL.md missing required guidance: {required}"
            );
        }
    }

    #[test]
    fn sync_default_selection_installs_primary_only_and_preserves_unmanaged_paths() {
        let root = test_dir("default-selection");
        let home = root.join("home");
        let repo_root = repo_assets_root();

        // Another agent's Skill, a user file next to it, and a foreign `herdr`
        // directory all exist before the first sync.
        let rex = home.join(".agents/skills/rex");
        fs::create_dir_all(&rex).unwrap();
        fs::write(rex.join("SKILL.md"), b"user rex skill").unwrap();
        let user_herdr = home.join(".agents/skills/herdr");
        fs::create_dir_all(&user_herdr).unwrap();
        fs::write(user_herdr.join("SKILL.md"), b"user-custom-herdr-skill").unwrap();
        fs::write(user_herdr.join("custom-note.txt"), b"keep-in-place").unwrap();

        let src = source();
        let first = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();

        assert_eq!(first["mode"], json!("herdr-mcp"));
        assert_eq!(first["skills"]["herdr-mcp"]["action"], json!("updated"));
        assert!(
            first["skills"]
                .get("herdr")
                .is_some_and(|entry| entry["action"] == json!("preserved_unmanaged")),
            "a deselected Skill must be reported as preserved, never installed: {first}"
        );
        assert_eq!(first["symlinks"], json!([]));
        assert!(
            fs::read_to_string(home.join(".agents/skills/herdr-mcp/SKILL.md"))
                .unwrap()
                .contains("# Herdr-MCP local agent")
        );

        // Never take over an unmanaged Skill, and never touch unrelated skills.
        assert_eq!(
            fs::read(user_herdr.join("SKILL.md")).unwrap(),
            b"user-custom-herdr-skill"
        );
        assert_eq!(
            fs::read(user_herdr.join("custom-note.txt")).unwrap(),
            b"keep-in-place"
        );
        assert_eq!(fs::read(rex.join("SKILL.md")).unwrap(), b"user rex skill");
        assert!(
            !root.join("backups").exists(),
            "an untouched unmanaged path must not create a backup"
        );

        // Status reports the preserved unmanaged companion as non-blocking.
        let status = status_json_for_home(&home, &default_config(), &Ok(src.clone()));
        assert_eq!(status["current"], json!(true));
        assert_eq!(status["mode"], json!("herdr-mcp"));
        assert_eq!(status["skills"]["herdr-mcp"]["state"], json!("current"));
        assert_eq!(
            status["skills"]["herdr"]["state"],
            json!("preserved_unmanaged")
        );
        assert_eq!(status["skills"]["herdr"]["selected"], json!(false));

        // Repeated sync is idempotent and stays inside the managed tree.
        let second = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(second["skills"]["herdr-mcp"]["action"], json!("unchanged"));
        assert_eq!(
            fs::read(user_herdr.join("SKILL.md")).unwrap(),
            b"user-custom-herdr-skill"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_installs_optional_companion_only_when_selected_and_is_idempotent() {
        let root = test_dir("opt-in-herdr");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let src = source();

        let first =
            sync_all_with(&home, &both_config(), &src, "test", repo_fetch(&repo_root)).unwrap();
        assert_eq!(first["mode"], json!("herdr-mcp"));
        assert_eq!(first["skills"]["herdr-mcp"]["action"], json!("updated"));
        assert_eq!(first["skills"]["herdr"]["action"], json!("not_installed"));
        assert!(!home.join(".agents/skills/herdr").exists());

        let status = status_json_for_home(&home, &both_config(), &Ok(src.clone()));
        assert_eq!(status["current"], json!(true));
        assert_eq!(status["skills"]["herdr"]["state"], json!("not_selected"));

        let second =
            sync_all_with(&home, &both_config(), &src, "test", repo_fetch(&repo_root)).unwrap();
        assert_eq!(second["skills"]["herdr-mcp"]["action"], json!("unchanged"));
        assert_eq!(second["skills"]["herdr"]["action"], json!("not_installed"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_removes_deselected_owned_skill_and_preserves_modified_one() {
        let root = test_dir("deselect");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let src = source();
        let claude_skills = home.join(".claude/skills");
        fs::create_dir_all(&claude_skills).unwrap();

        sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();
        create_symlink(&managed_herdr, &claude_skills.join("herdr")).unwrap();
        assert!(claude_skills.join("herdr").is_symlink());

        // Sync removes the retired owned, unmodified copy and its link.
        let merged = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(merged["skills"]["herdr"]["action"], json!("removed"));
        assert_eq!(
            merged["skills"]["herdr"]["removed_links"],
            json!([claude_skills.join("herdr").display().to_string()])
        );
        assert!(!home.join(".agents/skills/herdr").exists());
        assert!(!claude_skills.join("herdr").exists());
        assert!(home.join(".agents/skills/herdr-mcp").exists());
        assert!(
            fs::symlink_metadata(claude_skills.join("herdr-mcp"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // A modified copy no longer proves ownership, so deselection keeps it.
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();
        create_symlink(&managed_herdr, &claude_skills.join("herdr")).unwrap();
        fs::write(
            home.join(".agents/skills/herdr/SKILL.md"),
            b"user edited herdr",
        )
        .unwrap();
        let preserved = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(
            preserved["skills"]["herdr"]["action"],
            json!("preserved_modified")
        );
        assert_eq!(
            fs::read(home.join(".agents/skills/herdr/SKILL.md")).unwrap(),
            b"user edited herdr"
        );
        assert!(claude_skills.join("herdr").is_symlink());

        let status = status_json_for_home(&home, &default_config(), &Ok(src.clone()));
        assert_eq!(
            status["skills"]["herdr"]["state"],
            json!("preserved_modified")
        );
        assert_eq!(status["skills"]["herdr"]["current"], json!(true));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_none_selection_removes_owned_skills_without_fetching_or_runtime_identity() {
        let root = test_dir("none-selection");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let src = source();

        sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();
        let rex = home.join(".agents/skills/rex");
        fs::create_dir_all(&rex).unwrap();
        fs::write(rex.join("SKILL.md"), b"user rex skill").unwrap();

        // `none` never fetches a bundle and never probes /health: the sync path
        // for a disabled selection only touches files this runtime owns.
        let result = sync_disabled_with(&home).unwrap();
        assert_eq!(result["mode"], json!("none"));
        assert_eq!(result["action"], json!("disabled"));
        assert_eq!(result["skills"]["herdr-mcp"]["action"], json!("removed"));
        assert_eq!(result["skills"]["herdr"]["action"], json!("removed"));
        assert!(!home.join(".agents/skills/herdr-mcp").exists());
        assert!(!home.join(".agents/skills/herdr").exists());
        assert_eq!(fs::read(rex.join("SKILL.md")).unwrap(), b"user rex skill");

        // Idempotent: nothing left to remove.
        let again = sync_disabled_with(&home).unwrap();
        assert_eq!(
            again["skills"]["herdr-mcp"]["action"],
            json!("not_installed")
        );
        assert_eq!(again["skills"]["herdr"]["action"], json!("not_installed"));

        // Disabled status never requires the runtime identity.
        let status = status_json_for_home(
            &home,
            &none_config(),
            &Err("runtime is unreachable in this test".to_owned()),
        );
        assert_eq!(status["current"], json!(true));
        assert_eq!(status["state"], json!("disabled"));
        assert_eq!(status["enabled"], json!(false));
        assert_eq!(status["targets"], json!([]));
        assert_eq!(
            status["skills"]["herdr-mcp"]["state"],
            json!("not_selected")
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tests Unix directory/relative symlinks skipped on Windows (follow-up: Windows junction/symlink coverage)"
    )]
    fn sync_creates_links_only_where_absent_and_preserves_foreign_paths() {
        let root = test_dir("symlinks");
        let home = root.join("home");
        let repo_root = repo_assets_root();

        // Create ~/.claude/skills and ~/.pi/agent/skills, but deliberately do NOT
        // create ~/.codex/skills so we prove missing dirs are never created.
        let claude_skills = home.join(".claude/skills");
        let pi_skills = home.join(".pi/agent/skills");
        let codex_skills = home.join(".codex/skills");
        fs::create_dir_all(&claude_skills).unwrap();
        fs::create_dir_all(&pi_skills).unwrap();

        // Pre-seed ~/.claude/skills/herdr-mcp as a symlink pointing elsewhere.
        let foreign_target = root.join("somewhere-else");
        fs::create_dir_all(&foreign_target).unwrap();
        create_symlink(&foreign_target, &claude_skills.join("herdr-mcp")).unwrap();

        // Pre-seed ~/.pi/agent/skills/herdr-mcp as a real directory.
        let pi_real_dir = pi_skills.join("herdr-mcp");
        fs::create_dir_all(&pi_real_dir).unwrap();
        fs::write(pi_real_dir.join("SKILL.md"), b"old-pi-real-dir").unwrap();

        let src = source();
        let result = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();

        assert!(
            !codex_skills.exists(),
            "missing ~/.codex/skills must not be created"
        );

        let symlinks = result["symlinks"].as_array().unwrap();
        assert_eq!(symlinks.len(), 2);
        for (dir, path) in [
            (&claude_skills, claude_skills.join("herdr-mcp")),
            (&pi_skills, pi_skills.join("herdr-mcp")),
        ] {
            let entry = symlinks
                .iter()
                .find(|item| item["link_path"] == json!(path))
                .unwrap_or_else(|| panic!("missing link entry for {} in {dir:?}", path.display()));
            assert_eq!(entry["action"], json!("preserved_existing"));
        }

        // Nothing foreign was repointed, replaced, moved, or backed up.
        assert_eq!(
            fs::read_link(claude_skills.join("herdr-mcp")).unwrap(),
            foreign_target
        );
        assert_eq!(
            fs::read(pi_real_dir.join("SKILL.md")).unwrap(),
            b"old-pi-real-dir"
        );
        assert!(!root.join("backups").exists());

        // The fresh agent dir gets a real link on the next run.
        fs::create_dir_all(&codex_skills).unwrap();
        let second = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        let codex = second["symlinks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["link_path"] == json!(codex_skills.join("herdr-mcp")))
            .unwrap();
        assert_eq!(codex["action"], json!("created"));
        assert_eq!(
            fs::read_link(codex_skills.join("herdr-mcp")).unwrap(),
            home.join(".agents/skills/herdr-mcp")
        );

        // Preserved paths are reported apart from actionable link drift.
        let status = status_json_for_home(&home, &default_config(), &Ok(src.clone()));
        let preserved = status["preserved_symlinks"].as_array().unwrap();
        assert!(
            preserved.iter().any(|entry| {
                entry["link_path"] == json!(claude_skills.join("herdr-mcp"))
                    && entry["state"] == json!("preserved_foreign_link")
            }),
            "foreign link must be reported as preserved: {preserved:?}"
        );
        assert!(preserved.iter().any(|entry| {
            entry["link_path"] == json!(pi_skills.join("herdr-mcp"))
                && entry["state"] == json!("preserved_existing_path")
        }));
        let actionable = status["symlinks"].as_array().unwrap();
        assert!(
            !actionable.iter().any(|entry| {
                entry["link_path"] == json!(claude_skills.join("herdr-mcp"))
                    || entry["link_path"] == json!(pi_skills.join("herdr-mcp"))
            }),
            "a preserved path must not be reported as actionable drift: {actionable:?}"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_fetch_failure_on_second_skill_leaves_existing_install_untouched() {
        let root = test_dir("partial-fetch-fail");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let first_src = source();

        // Install initial valid state.
        sync_all_with(
            &home,
            &both_config(),
            &first_src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();

        let prior_mcp_marker =
            fs::read(home.join(".agents/skills/herdr-mcp").join(INSTALLED_MARKER)).unwrap();
        // Also verify legacy `herdr` config target prunes a managed `herdr` bundle
        // with a non-fatal warning while leaving `herdr-mcp` intact.
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &first_src, &herdr_bundle).unwrap();
        let legacy_sync = sync_all_with(
            &home,
            &both_config(),
            &first_src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(legacy_sync["skills"]["herdr"]["action"], json!("removed"));
        assert!(!managed_herdr.exists());
        assert!(
            legacy_sync["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().is_some_and(|s| s.contains("retired 'herdr'")))
        );

        // Next sync fails when fetching `herdr-mcp`. Neither installed file nor
        // marker is modified.
        let mut next_src = first_src.clone();
        next_src.runtime_version = "1.0.2-test".to_owned();
        let err = sync_all_with(
            &home,
            &default_config(),
            &next_src,
            "test",
            |repo_path, _| {
                if repo_path.ends_with("SKILL.md") {
                    return Err("simulated network failure for herdr-mcp skill".to_owned());
                }
                fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
            },
        )
        .unwrap_err();
        assert!(err.contains("simulated network failure"));

        // Neither skill was modified.
        assert_eq!(
            fs::read(home.join(".agents/skills/herdr-mcp").join(INSTALLED_MARKER)).unwrap(),
            prior_mcp_marker
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tests Unix directory/relative symlinks skipped on Windows (follow-up: Windows junction/symlink coverage)"
    )]
    fn sync_skips_dir_symlinks_to_managed_root_and_preserves_relative_skill_symlinks() {
        let root = test_dir("dir-symlink-to-managed-root");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let managed_root = home.join(".agents/skills");
        fs::create_dir_all(&managed_root).unwrap();

        // 1. ~/.claude/skills -> absolute symlink to ~/.agents/skills (ai.sh layout).
        fs::create_dir_all(home.join(".claude")).unwrap();
        create_symlink(&managed_root, &home.join(".claude/skills")).unwrap();

        // 2. ~/.pi/agent/skills -> relative symlink to ~/.agents/skills.
        fs::create_dir_all(home.join(".pi/agent")).unwrap();
        create_symlink(
            Path::new("../../.agents/skills"),
            &home.join(".pi/agent/skills"),
        )
        .unwrap();

        // 3. ~/.codex/skills is a real dir with an existing relative symlink for herdr-mcp.
        let codex_skills = home.join(".codex/skills");
        fs::create_dir_all(&codex_skills).unwrap();
        let relative_mcp = PathBuf::from("../../.agents/skills/herdr-mcp");
        create_symlink(&relative_mcp, &codex_skills.join("herdr-mcp")).unwrap();

        let src = source();
        for pass in 1..=2 {
            let result = sync_all_with(
                &home,
                &default_config(),
                &src,
                "test",
                repo_fetch(&repo_root),
            )
            .unwrap();

            // Managed skill must stay a real directory with intact SKILL.md (never self-looped).
            let skill_dir = managed_root.join("herdr-mcp");
            let meta = fs::symlink_metadata(&skill_dir).unwrap();
            assert!(
                meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                "pass {pass}: herdr-mcp under managed_root must remain a real directory"
            );
            assert!(
                skill_dir.join("SKILL.md").is_file(),
                "pass {pass}: herdr-mcp/SKILL.md must remain intact"
            );

            let symlinks = result["symlinks"].as_array().unwrap();
            for covered_dir in [home.join(".claude/skills"), home.join(".pi/agent/skills")] {
                let entry = symlinks
                    .iter()
                    .find(|item| item["link_path"] == json!(covered_dir.join("herdr-mcp")))
                    .expect("covered dir symlink entry must be reported");
                assert_eq!(entry["action"], json!("covered_by_dir_link"));
            }

            // Existing relative symlink in ~/.codex/skills/herdr-mcp must stay untouched.
            let codex_mcp = symlinks
                .iter()
                .find(|item| item["link_path"] == json!(codex_skills.join("herdr-mcp")))
                .unwrap();
            assert_eq!(codex_mcp["action"], json!("unchanged"));
            assert_eq!(
                fs::read_link(codex_skills.join("herdr-mcp")).unwrap(),
                relative_mcp
            );

            // status must report covered_by_dir_link for both dir-symlinked agent dirs
            // and linked for the relative symlink in ~/.codex/skills/herdr-mcp.
            let status = status_json_for_home(&home, &default_config(), &Ok(src.clone()));
            assert_eq!(status["current"], json!(true));
            let status_links = status["symlinks"].as_array().unwrap();
            for covered_dir in [home.join(".claude/skills"), home.join(".pi/agent/skills")] {
                let entry = status_links
                    .iter()
                    .find(|item| item["link_path"] == json!(covered_dir.join("herdr-mcp")))
                    .unwrap();
                assert_eq!(entry["state"], json!("covered_by_dir_link"));
            }
            let status_codex_mcp = status_links
                .iter()
                .find(|item| item["link_path"] == json!(codex_skills.join("herdr-mcp")))
                .unwrap();
            assert_eq!(status_codex_mcp["state"], json!("linked"));
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_distinguishes_unavailable_runtime_identity_from_drift() {
        assert_eq!(
            classify_intact_skill(false, false),
            ("runtime_unavailable", false)
        );
        assert_eq!(classify_intact_skill(true, false), ("drift", false));
        assert_eq!(classify_intact_skill(true, true), ("current", true));
    }

    #[test]
    fn corrupt_agent_skill_config_is_rejected_before_any_mutation() {
        let root = test_dir("corrupt-config");
        let config_file = root.join("config.json");
        fs::write(&config_file, r#"{"agent_skill":{"targets":["herdr"]}}"#).unwrap();
        let error =
            configured_agent_skill(&config_file, &InstanceId::default_instance()).unwrap_err();
        assert!(error.contains("invalid_agent_skill_config"), "got: {error}");

        // An explicit empty selection is valid and reaches `none`, not the default.
        fs::write(&config_file, r#"{"agent_skill":{"targets":[]}}"#).unwrap();
        let disabled =
            configured_agent_skill(&config_file, &InstanceId::default_instance()).unwrap();
        assert!(!disabled.is_enabled());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn removal_notice_names_the_skill_and_its_config_escape_hatch() {
        let notice = removal_notice("herdr");
        assert!(notice.contains("'herdr'"));
        assert!(notice.contains("agent_skill.targets in config.json"));
    }

    #[test]
    fn remove_owned_entries_keeps_files_added_after_verification() {
        let root = test_dir("remove-owned-entries");
        let manifest = SkillManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            skill: "herdr".to_owned(),
            files: vec![SkillManifestFile {
                path: "references/a.md".to_owned(),
                sha256: String::new(),
            }],
        };
        fs::create_dir_all(root.join("references")).unwrap();
        for file in ["references/a.md", INSTALLED_MARKER, INSTALLED_MANIFEST] {
            fs::write(root.join(file), "x").unwrap();
        }
        fs::write(root.join("references/late.md"), "user").unwrap();

        assert!(!remove_owned_entries(&root, &manifest).unwrap());
        assert!(!root.join("references/a.md").exists());
        assert!(!root.join(INSTALLED_MARKER).exists());
        assert_eq!(
            fs::read_to_string(root.join("references/late.md")).unwrap(),
            "user"
        );

        fs::remove_file(root.join("references/late.md")).unwrap();
        assert!(remove_owned_entries(&root, &manifest).unwrap());
        assert!(!root.exists());
    }

    #[test]
    #[cfg(unix)]
    fn remove_owned_entries_never_follows_a_swapped_directory_symlink() {
        let root = test_dir("remove-owned-symlink");
        let outside = test_dir("remove-owned-outside");
        let manifest = SkillManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            skill: "herdr".to_owned(),
            files: vec![SkillManifestFile {
                path: "references/a.md".to_owned(),
                sha256: String::new(),
            }],
        };
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("a.md"), "user").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("references")).unwrap();

        assert!(!remove_owned_entries(&root, &manifest).unwrap());
        assert_eq!(fs::read_to_string(outside.join("a.md")).unwrap(), "user");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    #[cfg(unix)]
    fn prune_recorded_link_removes_only_the_recorded_target() {
        let root = test_dir("prune-recorded-link");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        let link = root.join("skill");
        std::os::unix::fs::symlink(root.join("a"), &link).unwrap();

        // Repointed after collection: left in place with the new target.
        assert!(!prune_recorded_link(&link, &root.join("b")).unwrap());
        assert_eq!(fs::read_link(&link).unwrap(), root.join("a"));

        assert!(prune_recorded_link(&link, &root.join("a")).unwrap());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(root.join("a").is_dir());
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            leftovers.len(),
            2,
            "no staging entry may remain: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn prune_continues_after_a_failed_link_removal() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_dir("prune-link-failure");
        let home = root.join("home");
        let claude = home.join(".claude/skills");
        let pi = home.join(".pi/agent/skills");
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&pi).unwrap();
        let src = source();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();
        create_symlink(&managed_herdr, &claude.join("herdr")).unwrap();
        create_symlink(&managed_herdr, &pi.join("herdr")).unwrap();
        assert!(claude.join("herdr").is_symlink());

        let mut perms = fs::metadata(&claude).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&claude, perms).unwrap();
        let outcome = prune_unselected_skill(&home, &home.join(".agents/skills"), HERDR_SPEC);
        let mut perms = fs::metadata(&claude).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&claude, perms).unwrap();
        let outcome = outcome.unwrap();

        assert_eq!(outcome.action, "removed");
        assert!(
            outcome
                .removed_links
                .iter()
                .any(|link| link == &pi.join("herdr").display().to_string()),
            "a failed first link must not abandon the remaining owned links: {outcome:?}"
        );
        assert_eq!(
            outcome.warnings.len(),
            1,
            "the failed link must be reported"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_rolls_up_deselected_remove_pending_skills() {
        let root = test_dir("status-remove-pending");
        let home = root.join("home");
        let src = source();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();

        for config in [default_config(), none_config()] {
            let status = status_json_for_home(&home, &config, &Ok(src.clone()));
            assert_eq!(
                status["current"],
                json!(false),
                "remove_pending must not report current: {status}"
            );
            assert_eq!(
                status["state"],
                json!("remove_pending"),
                "a pending removal must not be masked as disabled/current: {status}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_ignores_links_for_selected_skills_that_sync_would_skip() {
        let root = test_dir("status-skipped-links");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let claude = home.join(".claude/skills");
        fs::create_dir_all(&claude).unwrap();
        let unmanaged = home.join(".agents/skills/herdr");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("SKILL.md"), b"unmanaged").unwrap();

        let result = sync_all_with(
            &home,
            &default_config(),
            &source(),
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(
            result["skills"]["herdr"]["action"],
            json!("preserved_unmanaged")
        );
        let status = status_json_for_home(&home, &default_config(), &Ok(source()));
        let links = status["symlinks"].as_array().unwrap();
        assert!(
            links
                .iter()
                .any(|entry| entry["skill"] == json!("herdr-mcp"))
        );
        assert!(
            !links.iter().any(|entry| entry["skill"] == json!("herdr")),
            "sync never links a preserved unmanaged Skill, so status must not report it as missing: {links:?}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_lists_remove_pending_links_and_prune_echoes_inherited_backup() {
        let root = test_dir("remove-pending-reporting");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let src = source();
        let claude = home.join(".claude/skills");
        fs::create_dir_all(&claude).unwrap();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();
        create_symlink(&managed_herdr, &claude.join("herdr")).unwrap();

        let backup = root.join("prior-unmanaged-backup");
        let marker_path = home.join(".agents/skills/herdr").join(INSTALLED_MARKER);
        let mut marker: Value = serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        marker["previous_unmanaged_backup"] = json!(backup.display().to_string());
        fs::write(&marker_path, serde_json::to_vec_pretty(&marker).unwrap()).unwrap();

        let status = status_json_for_home(&home, &default_config(), &Ok(src.clone()));
        let links = status["symlinks"].as_array().unwrap();
        assert!(
            links
                .iter()
                .any(|entry| entry["skill"] == json!("herdr") && entry["state"] == json!("linked")),
            "pre-sync status must list links that removal will delete: {links:?}"
        );
        assert_eq!(
            status["skills"]["herdr"]["backup_path"],
            json!(backup.display().to_string())
        );

        let pruned = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        )
        .unwrap();
        assert_eq!(
            pruned["skills"]["herdr"]["backup_path"],
            json!(backup.display().to_string())
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_ownership_marker_fails_closed_before_reading_it() {
        let root = test_dir("marker-symlink");
        let target = root.join(SKILL_NAME);
        let bundle = bundle(&[("SKILL.md", b"skill")]);
        install_bundle(&target, &source(), &bundle).unwrap();
        let marker = target.join(INSTALLED_MARKER);
        let marker_bytes = fs::read(&marker).unwrap();
        let outside = root.join("outside-marker.json");
        fs::write(&outside, &marker_bytes).unwrap();
        fs::remove_file(&marker).unwrap();
        create_symlink(&outside, &marker).unwrap();

        assert_eq!(
            inspect_managed_tree(&target, HERDR_MCP_SPEC),
            TreeInspection::Unmanaged,
            "a symlink must never be accepted as the ownership marker"
        );
        assert_eq!(fs::read(&outside).unwrap(), marker_bytes);
        let _ = fs::remove_dir_all(root);
    }

    struct EnvVarGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let previous = env::var_os(name);
            unsafe { env::set_var(name, value) };
            Self { name, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.previous.as_ref() {
                Some(value) => unsafe { env::set_var(self.name, value) },
                None => unsafe { env::remove_var(self.name) },
            }
        }
    }

    #[test]
    fn skill_sync_summary_captures_removed_companion_and_actionable_guidance() {
        let root = test_dir("summary-removed");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let src = source();
        let managed_herdr = home.join(".agents/skills/herdr");
        let herdr_bundle = bundle_for(HERDR_SKILL_NAME, &[("SKILL.md", b"legacy-herdr")]);
        install_bundle_for(&managed_herdr, HERDR_SPEC, &src, &herdr_bundle).unwrap();

        let result = sync_all_with(
            &home,
            &default_config(),
            &src,
            "test",
            repo_fetch(&repo_root),
        );
        let summary = SkillSyncSummary::from_sync_result(result);
        assert_eq!(summary.outcome, SkillSyncOutcome::Synced);
        assert_eq!(summary.removed_skills, vec!["herdr".to_owned()]);
        assert_eq!(summary.skip_reason, None);
        let clause = summary
            .detail_clause()
            .expect("removed companion skill must produce detail clause");
        assert!(clause.contains("'herdr'"), "{clause}");
        assert!(
            clause.contains("agent_skill.targets in config.json"),
            "{clause}"
        );
        assert!(clause.contains("herdr-mcp config path"), "{clause}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn skill_sync_summary_is_silent_when_no_skill_removed_and_bounds_skip_errors() {
        let root = test_dir("summary-silent-and-error");
        let home = root.join("home");
        let repo_root = repo_assets_root();
        let result = sync_all_with(
            &home,
            &default_config(),
            &source(),
            "test",
            repo_fetch(&repo_root),
        );
        let clean = SkillSyncSummary::from_sync_result(result);
        assert_eq!(clean.outcome, SkillSyncOutcome::Synced);
        assert!(clean.removed_skills.is_empty());
        assert_eq!(clean.detail_clause(), None);

        let named = SkillSyncSummary {
            outcome: SkillSyncOutcome::SkippedNamedInstance,
            removed_skills: Vec::new(),
            skip_reason: None,
        };
        assert_eq!(named.detail_clause(), None);

        let long_err = format!("line1\nline2 {}", "é".repeat(150));
        let skipped = SkillSyncSummary::from_sync_result(Err(long_err));
        assert_eq!(skipped.outcome, SkillSyncOutcome::SkippedError);
        let clause = skipped.detail_clause().expect("skip error detail clause");
        assert!(!clause.contains('\n'), "{clause}");
        assert!(
            clause.starts_with("local agent Skill refresh skipped: "),
            "{clause}"
        );
        assert!(clause.len() <= 160, "len={}", clause.len());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn local_agent_skill_only_targets_raw_host_without_github_token() {
        let _lock = crate::test_env::lock();
        let _gh = EnvVarGuard::set("GH_TOKEN", "ghp_skill_never_send");
        let _github = EnvVarGuard::set("GITHUB_TOKEN", "ghp_skill_never_send_2");

        let url = raw_repo_url(&"a".repeat(40), SOURCE_MANIFEST).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("raw.githubusercontent.com"));
        assert_ne!(url.host_str(), Some("api.github.com"));

        let client = Client::builder().build().unwrap();
        let req = build_raw_repo_request(&client, &url, Duration::from_secs(5))
            .build()
            .unwrap();
        assert!(req.headers().get(reqwest::header::AUTHORIZATION).is_none());
    }

    #[test]
    fn skill_sync_remaining_timeout_enforces_hard_overall_deadline() {
        let now = std::time::Instant::now();
        assert_eq!(
            remaining_fetch_timeout(now + Duration::from_secs(25), now).unwrap(),
            SKILL_FETCH_REQUEST_TIMEOUT
        );
        assert_eq!(
            remaining_fetch_timeout(now + Duration::from_secs(4), now).unwrap(),
            Duration::from_secs(4)
        );
        let at_deadline = remaining_fetch_timeout(now, now).unwrap_err();
        assert!(at_deadline.contains("timed out"), "{at_deadline}");
        let past_deadline = remaining_fetch_timeout(now, now + Duration::from_secs(1)).unwrap_err();
        assert!(past_deadline.contains("timed out"), "{past_deadline}");
    }
}
