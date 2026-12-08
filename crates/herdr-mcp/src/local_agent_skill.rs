use crate::cli::AgentSkillCommand;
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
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

const DEFAULT_AGENT_SKILL_LINK_DIRS: [&str; 3] =
    [".claude/skills", ".pi/agent/skills", ".codex/skills"];

static BACKUP_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy)]
struct SkillSpec {
    name: &'static str,
    source_root: &'static str,
    source_manifest: &'static str,
    takeover_unmanaged: bool,
}

const HERDR_MCP_SPEC: SkillSpec = SkillSpec {
    name: SKILL_NAME,
    source_root: SOURCE_ROOT,
    source_manifest: SOURCE_MANIFEST,
    takeover_unmanaged: false,
};

const HERDR_SPEC: SkillSpec = SkillSpec {
    name: HERDR_SKILL_NAME,
    source_root: HERDR_SOURCE_ROOT,
    source_manifest: HERDR_SOURCE_MANIFEST,
    takeover_unmanaged: true,
};

const MANAGED_SPECS: [SkillSpec; 2] = [HERDR_MCP_SPEC, HERDR_SPEC];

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
    backup_path: Option<PathBuf>,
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

/// Refresh the user-global local-agent Skills after a successful default-instance
/// service install. Skill delivery is an additive developer surface, not part of
/// the runtime transaction: a network/source failure must never roll back an
/// otherwise healthy service upgrade. The prior complete Skill is retained.
pub(crate) fn sync_after_install_best_effort() {
    let Ok(paths) = RuntimePaths::discover() else {
        return;
    };
    if paths.instance.is_named() {
        return;
    }
    if let Err(error) = sync_from_runtime() {
        eprintln!("herdr-mcp: local agent Skill refresh skipped: {error}");
    }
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
    let home = user_home_dir()?;
    let expected = current_source_identity();
    Ok(status_json_for_home(&home, &expected))
}

fn status_json_for_home(home: &Path, expected: &Result<SourceIdentity, String>) -> Value {
    let managed_root = home.join(".agents/skills");
    let primary = skill_status_json(
        &managed_root.join(HERDR_MCP_SPEC.name),
        HERDR_MCP_SPEC,
        expected,
    );
    let herdr = skill_status_json(&managed_root.join(HERDR_SPEC.name), HERDR_SPEC, expected);
    let symlinks = inspect_skill_symlinks(
        home,
        &managed_root,
        &[HERDR_MCP_SPEC.name, HERDR_SPEC.name],
        &DEFAULT_AGENT_SKILL_LINK_DIRS,
    );

    let mut backups = Vec::new();
    for skill_entry in [&primary, &herdr] {
        if let Some(backup) = skill_entry.get("backup_path").and_then(Value::as_str) {
            backups.push(backup.to_owned());
        }
    }

    let primary_current = primary.get("current").and_then(Value::as_bool) == Some(true);
    let herdr_current = herdr.get("current").and_then(Value::as_bool) == Some(true);
    let all_current = primary_current && herdr_current;

    let mut combined = primary.clone();
    if let Some(object) = combined.as_object_mut() {
        object.insert("current".to_owned(), json!(all_current));
        object.insert(
            "skills".to_owned(),
            json!({
                HERDR_MCP_SPEC.name: primary,
                HERDR_SPEC.name: herdr,
            }),
        );
        object.insert("symlinks".to_owned(), json!(symlinks));
        if !backups.is_empty() {
            object.insert("backups".to_owned(), json!(backups));
        }
    }
    combined
}

fn skill_status_json(
    target: &Path,
    spec: SkillSpec,
    expected: &Result<SourceIdentity, String>,
) -> Value {
    if !target.exists() && fs::symlink_metadata(target).is_err() {
        return json!({
            "ok": true,
            "skill": spec.name,
            "current": false,
            "state": "missing",
            "path": target,
            "expected_source_commit": expected.as_ref().ok().map(|source| source.source_commit.as_str()),
            "expected_runtime_version": expected.as_ref().ok().map(|source| source.runtime_version.as_str()),
            "runtime_identity_error": expected.as_ref().err().map(|error| one_line(error)),
        });
    }
    let marker = match read_marker(target) {
        Ok(marker) => marker,
        Err(error) => {
            return json!({
                "ok": true,
                "skill": spec.name,
                "current": false,
                "state": "unmanaged_or_corrupt",
                "path": target,
                "reason": error,
                "expected_source_commit": expected.as_ref().ok().map(|source| source.source_commit.as_str()),
                "runtime_identity_error": expected.as_ref().err().map(|error| one_line(error)),
            });
        }
    };
    let manifest_bytes = match fs::read(target.join(INSTALLED_MANIFEST)) {
        Ok(bytes) => bytes,
        Err(error) => {
            return json!({
                "ok": true,
                "skill": spec.name,
                "current": false,
                "state": "corrupt",
                "path": target,
                "installed_source_commit": marker.source_commit,
                "backup_path": marker.previous_unmanaged_backup,
                "reason": format!("installed manifest is unavailable: {error}"),
            });
        }
    };
    let manifest_sha256 = sha256_bytes(&manifest_bytes);
    let manifest: SkillManifest = match serde_json::from_slice(&manifest_bytes) {
        Ok(value) => value,
        Err(error) => {
            return json!({
                "ok": true,
                "skill": spec.name,
                "current": false,
                "state": "corrupt",
                "path": target,
                "installed_source_commit": marker.source_commit,
                "backup_path": marker.previous_unmanaged_backup,
                "reason": format!("installed manifest is invalid JSON: {error}"),
            });
        }
    };
    let integrity = validate_manifest_for(&manifest, spec.name)
        .and_then(|_| verify_installed_files(target, &manifest))
        .is_ok()
        && manifest_sha256 == marker.manifest_sha256;
    let runtime_identity_available = expected.is_ok();
    let source_matches = expected.as_ref().ok().is_some_and(|source| {
        source.source_commit == marker.source_commit
            && source.runtime_version == marker.runtime_version
            && source.runtime_channel == marker.runtime_channel
    });
    let (state, current) =
        classify_installed_skill(integrity, runtime_identity_available, source_matches);
    let mut entry = json!({
        "ok": true,
        "skill": spec.name,
        "current": current,
        "state": state,
        "path": target,
        "installed_runtime_version": marker.runtime_version,
        "installed_runtime_channel": marker.runtime_channel,
        "installed_source_commit": marker.source_commit,
        "manifest_sha256": marker.manifest_sha256,
        "integrity_ok": integrity,
        "runtime_identity_available": runtime_identity_available,
        "runtime_identity_error": expected.as_ref().err().map(|error| one_line(error)),
        "expected_runtime_version": expected.as_ref().ok().map(|source| source.runtime_version.as_str()),
        "expected_runtime_channel": expected.as_ref().ok().map(|source| source.runtime_channel.as_str()),
        "expected_source_commit": expected.as_ref().ok().map(|source| source.source_commit.as_str()),
    });
    if let Some(backup) = marker.previous_unmanaged_backup.as_deref() {
        entry["backup_path"] = json!(backup);
    }
    entry
}

/// Classify an installed Skill without conflating content integrity with the
/// runtime source comparison. An unreadable runtime identity leaves the source
/// verdict unknowable, so it is reported as `runtime_unavailable` rather than
/// as content drift.
fn classify_installed_skill(
    integrity: bool,
    runtime_identity_available: bool,
    source_matches: bool,
) -> (&'static str, bool) {
    let current = integrity && runtime_identity_available && source_matches;
    let state = if !integrity {
        "corrupt"
    } else if !runtime_identity_available {
        "runtime_unavailable"
    } else if source_matches {
        "current"
    } else {
        "drift"
    };
    (state, current)
}

fn sync_from_runtime() -> Result<Value, String> {
    let paths = RuntimePaths::discover()?;
    let source = current_source_identity()?;
    let home = user_home_dir()?;
    let backups_dir = paths.config_dir.join("backups");
    let source_commit = source.source_commit.clone();
    let local_dev_repo = if source.runtime_channel == "dev" {
        crate::dev::local_agent_skill_source_repo(&source_commit)?
    } else {
        None
    };

    if let Some(repo) = local_dev_repo.as_ref() {
        sync_all_with(
            &home,
            &backups_dir,
            &source,
            "local_dev_git_object",
            |repo_path, max_bytes| fetch_local_git_file(repo, &source_commit, repo_path, max_bytes),
        )
    } else {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .user_agent(format!("herdr-mcp/{}", source.runtime_version))
            .build()
            .map_err(|error| format!("cannot create agent Skill fetch client: {error}"))?;
        sync_all_with(
            &home,
            &backups_dir,
            &source,
            "release_repository",
            |repo_path, max_bytes| fetch_repo_file(&client, &source_commit, repo_path, max_bytes),
        )
    }
}

fn sync_all_with<F>(
    home: &Path,
    backups_dir: &Path,
    source: &SourceIdentity,
    source_origin: &str,
    mut fetch: F,
) -> Result<Value, String>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    // Fetch and verify every managed bundle before mutating any installed skill,
    // backup directory, or symlink so a fetch/digest failure leaves prior state untouched.
    let mut fetched = Vec::with_capacity(MANAGED_SPECS.len());
    for spec in MANAGED_SPECS {
        let bundle = fetch_bundle_for(spec, source, &mut fetch)?;
        fetched.push((spec, bundle));
    }

    let managed_root = home.join(".agents/skills");
    let mut warnings = Vec::new();
    let mut backups = Vec::new();
    let mut skill_results = serde_json::Map::new();
    let mut primary_summary: Option<(PathBuf, InstallOutcome, String, usize)> = None;

    for (spec, bundle) in &fetched {
        let target = managed_root.join(spec.name);
        let outcome = install_bundle_for(&target, spec, source, bundle, Some(backups_dir))?;
        warnings.extend(outcome.warnings.iter().cloned());
        if let Some(backup) = outcome.backup_path.as_ref() {
            backups.push(backup.display().to_string());
        }
        let mut entry = json!({
            "action": outcome.action,
            "path": target,
            "manifest_sha256": bundle.manifest_sha256,
            "file_count": bundle.manifest.files.len(),
        });
        if let Some(backup) = outcome.backup_path.as_ref() {
            entry["backup_path"] = json!(backup);
        }
        skill_results.insert(spec.name.to_owned(), entry);
        if spec.name == HERDR_MCP_SPEC.name {
            primary_summary = Some((
                target,
                outcome,
                bundle.manifest_sha256.clone(),
                bundle.manifest.files.len(),
            ));
        }
    }

    let symlink_outcomes = sync_skill_symlinks(
        home,
        backups_dir,
        &managed_root,
        &[HERDR_MCP_SPEC.name, HERDR_SPEC.name],
        &DEFAULT_AGENT_SKILL_LINK_DIRS,
    )?;
    let mut symlinks_json = Vec::with_capacity(symlink_outcomes.len());
    for item in symlink_outcomes {
        if let Some(backup) = item.backup_path.as_ref() {
            backups.push(backup.display().to_string());
        }
        let mut entry = json!({
            "skill": item.skill,
            "link_path": item.link_path,
            "target_path": item.target_path,
            "action": item.action,
        });
        if let Some(backup) = item.backup_path.as_ref() {
            entry["backup_path"] = json!(backup);
        }
        symlinks_json.push(entry);
    }

    let (primary_target, primary_outcome, primary_sha, primary_files) = primary_summary
        .ok_or_else(|| "primary herdr-mcp skill missing from sync plan".to_owned())?;

    let mut result = json!({
        "ok": true,
        "action": primary_outcome.action,
        "path": primary_target,
        "runtime_version": source.runtime_version,
        "runtime_channel": source.runtime_channel,
        "source_commit": source.source_commit,
        "source_origin": source_origin,
        "manifest_sha256": primary_sha,
        "file_count": primary_files,
        "skills": Value::Object(skill_results),
        "symlinks": symlinks_json,
    });
    if !backups.is_empty() {
        result["backups"] = json!(backups);
    }
    if !warnings.is_empty() {
        // Activation already succeeded; a leftover backup is reported as a
        // non-fatal warning and never turns an explicit sync into a failure.
        result["warnings"] = json!(warnings);
    }
    Ok(result)
}

fn current_source_identity() -> Result<SourceIdentity, String> {
    let paths = RuntimePaths::discover()?;
    let config = crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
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

fn fetch_repo_file(
    client: &Client,
    source_commit: &str,
    repo_path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let url = raw_repo_url(source_commit, repo_path)?;
    let response = client
        .get(url.clone())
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

/// Outcome of refreshing the installed Skill. Activation is reported as
/// success even when a post-activation cleanup step fails: the new content is
/// already live, so a leftover backup is a non-fatal warning rather than a
/// failed sync.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallOutcome {
    action: &'static str,
    backup_path: Option<PathBuf>,
    warnings: Vec<String>,
}

#[cfg(test)]
fn install_bundle(
    target: &Path,
    source: &SourceIdentity,
    bundle: &SkillBundle,
) -> Result<InstallOutcome, String> {
    install_bundle_for(target, &HERDR_MCP_SPEC, source, bundle, None)
}

fn install_bundle_for(
    target: &Path,
    spec: &SkillSpec,
    source: &SourceIdentity,
    bundle: &SkillBundle,
    backups_dir: Option<&Path>,
) -> Result<InstallOutcome, String> {
    install_bundle_with_spec(
        target,
        spec,
        source,
        bundle,
        backups_dir,
        |backup: &Path| {
            if backup.is_dir() && !backup.is_symlink() {
                fs::remove_dir_all(backup)
            } else {
                fs::remove_file(backup)
            }
        },
    )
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
    install_bundle_with_spec(target, &HERDR_MCP_SPEC, source, bundle, None, remove_backup)
}

/// `install_bundle_for` with the post-activation temporary backup cleanup
/// injectable so a failing cleanup can be exercised deterministically in tests.
fn install_bundle_with_spec<F>(
    target: &Path,
    spec: &SkillSpec,
    source: &SourceIdentity,
    bundle: &SkillBundle,
    backups_dir: Option<&Path>,
    remove_backup: F,
) -> Result<InstallOutcome, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let target_state = inspect_target_state(target, spec.takeover_unmanaged)?;
    let (prior_marker, adopting_unmanaged) = match target_state {
        TargetState::Absent => (None, false),
        TargetState::Managed(marker) => (Some(marker), false),
        TargetState::Unmanaged => (None, true),
    };

    if let Some(marker) = prior_marker.as_ref()
        && marker.source_commit == source.source_commit
        && marker.runtime_version == source.runtime_version
        && marker.runtime_channel == source.runtime_channel
        && marker.manifest_sha256 == bundle.manifest_sha256
        && verify_installed_files(target, &bundle.manifest).is_ok()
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

    // For unmanaged takeover (e.g. ~/.agents/skills/herdr), back up the entire
    // existing target to ~/.config/herdr-mcp/backups/ BEFORE staging or swapping.
    let durable_backup_path = if adopting_unmanaged {
        let dir = backups_dir.ok_or_else(|| {
            format!(
                "cannot adopt unmanaged {} without a backups directory",
                target.display()
            )
        })?;
        Some(backup_existing_path(
            target,
            dir,
            &format!("agent-skill-{}", spec.name),
        )?)
    } else {
        prior_marker.as_ref().and_then(|marker| {
            marker
                .previous_unmanaged_backup
                .as_deref()
                .map(PathBuf::from)
        })
    };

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
        durable_backup_path
            .as_deref()
            .map(|p| p.display().to_string()),
    );
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    // Re-check target state before swapping to avoid racing concurrent changes.
    let current_state = inspect_target_state(target, spec.takeover_unmanaged)?;
    let state_changed = match (&prior_marker, adopting_unmanaged, &current_state) {
        (None, false, TargetState::Absent) => false,
        (Some(prev), false, TargetState::Managed(now)) => prev != now,
        (None, true, TargetState::Unmanaged) => false,
        _ => true,
    };
    if state_changed {
        let _ = fs::remove_dir_all(&staging);
        return Err(
            "agent Skill target changed while the refresh was staged; refusing to replace it"
                .to_owned(),
        );
    }

    let target_present = prior_marker.is_some() || adopting_unmanaged;
    if target_present {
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
        action: if adopting_unmanaged {
            "adopted_with_backup"
        } else {
            "updated"
        },
        backup_path: durable_backup_path,
        warnings,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum TargetState {
    Absent,
    Managed(InstalledMarker),
    Unmanaged,
}

fn inspect_target_state(target: &Path, allow_unmanaged: bool) -> Result<TargetState, String> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                if allow_unmanaged {
                    return Ok(TargetState::Unmanaged);
                }
                return Err(format!(
                    "refusing to replace existing {} because the Skill target is not a managed directory",
                    target.display()
                ));
            }
            match read_marker(target) {
                Ok(marker) => Ok(TargetState::Managed(marker)),
                Err(error) => {
                    if allow_unmanaged {
                        Ok(TargetState::Unmanaged)
                    } else {
                        Err(error)
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(TargetState::Absent),
        Err(error) => Err(format!(
            "cannot inspect agent Skill target {}: {error}",
            target.display()
        )),
    }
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

fn backup_existing_path(src: &Path, backups_dir: &Path, label: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(backups_dir).map_err(|error| {
        format!(
            "cannot create backups directory {}: {error}",
            backups_dir.display()
        )
    })?;
    let nonce = next_nonce();
    let staging = backups_dir.join(format!(".{label}.staging-{nonce}"));
    let destination = backups_dir.join(format!("{label}-{nonce}"));
    if staging.exists() || destination.exists() {
        return Err("agent Skill backup path collision".to_owned());
    }
    let copy_result = copy_path_preserving_symlinks(src, &staging);
    if let Err(error) = copy_result {
        let _ = remove_path_any(&staging);
        return Err(error);
    }
    if let Err(error) = fs::rename(&staging, &destination) {
        let _ = remove_path_any(&staging);
        return Err(format!(
            "cannot finalize backup at {}: {error}",
            destination.display()
        ));
    }
    Ok(destination)
}

fn copy_path_preserving_symlinks(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src)
        .map_err(|error| format!("cannot inspect {} for backup: {error}", src.display()))?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(src).map_err(|error| {
            format!("cannot read symlink {} for backup: {error}", src.display())
        })?;
        create_symlink(&target, dst)?;
        return Ok(());
    }
    if file_type.is_dir() {
        fs::create_dir(dst)
            .map_err(|error| format!("cannot create backup dir {}: {error}", dst.display()))?;
        for entry in fs::read_dir(src).map_err(|error| {
            format!(
                "cannot read directory {} for backup: {error}",
                src.display()
            )
        })? {
            let entry = entry
                .map_err(|error| format!("cannot iterate {} for backup: {error}", src.display()))?;
            copy_path_preserving_symlinks(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    fs::copy(src, dst).map_err(|error| {
        format!(
            "cannot copy {} to backup {}: {error}",
            src.display(),
            dst.display()
        )
    })?;
    Ok(())
}

fn remove_path_any(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn sync_skill_symlinks(
    home: &Path,
    backups_dir: &Path,
    managed_root: &Path,
    skill_names: &[&str],
    link_dirs: &[&str],
) -> Result<Vec<SymlinkOutcome>, String> {
    let canonical_managed_root = fs::canonicalize(managed_root).ok();
    let mut outcomes = Vec::new();
    for rel_dir in link_dirs {
        let dir = home.join(rel_dir);
        let Ok(dir_meta) = fs::metadata(&dir) else {
            // Directory does not exist: never create it.
            continue;
        };
        if !dir_meta.is_dir() {
            continue;
        }
        let canonical_dir = fs::canonicalize(&dir).ok();
        // If the agent skills directory itself resolves to managed_root
        // (e.g. ~/.claude/skills -> ~/.agents/skills), every managed skill is
        // already visible there; never mutate or delete anything inside it.
        if canonical_managed_root.is_some() && canonical_dir == canonical_managed_root {
            for &skill_name in skill_names {
                outcomes.push(SymlinkOutcome {
                    skill: skill_name.to_owned(),
                    link_path: dir.join(skill_name),
                    target_path: managed_root.join(skill_name),
                    action: "covered_by_dir_link",
                    backup_path: None,
                });
            }
            continue;
        }
        let slug = rel_dir.trim_start_matches('.').replace(['/', '\\'], "-");
        for &skill_name in skill_names {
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
                        backup_path: None,
                    });
                }
                Err(error) => {
                    return Err(format!(
                        "cannot inspect agent Skill symlink path {}: {error}",
                        link_path.display()
                    ));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    let resolves_to_same_target = canonical_target.is_some()
                        && fs::canonicalize(&link_path).ok() == canonical_target;
                    let exact_raw_match =
                        fs::read_link(&link_path).ok().as_deref() == Some(target_path.as_path());
                    if resolves_to_same_target || exact_raw_match {
                        outcomes.push(SymlinkOutcome {
                            skill: skill_name.to_owned(),
                            link_path,
                            target_path,
                            action: "unchanged",
                            backup_path: None,
                        });
                    } else {
                        replace_symlink(&target_path, &link_path)?;
                        outcomes.push(SymlinkOutcome {
                            skill: skill_name.to_owned(),
                            link_path,
                            target_path,
                            action: "repointed",
                            backup_path: None,
                        });
                    }
                }
                Ok(_) => {
                    let canonical_link = fs::canonicalize(&link_path).ok();
                    if canonical_target.is_some() && canonical_link == canonical_target {
                        outcomes.push(SymlinkOutcome {
                            skill: skill_name.to_owned(),
                            link_path,
                            target_path,
                            action: "unchanged",
                            backup_path: None,
                        });
                        continue;
                    }
                    // Hard safety fence: never back up or delete anything under managed_root.
                    if let (Some(canon_root), Some(canon_link)) =
                        (canonical_managed_root.as_ref(), canonical_link.as_ref())
                        && canon_link.starts_with(canon_root)
                    {
                        return Err(format!(
                            "refusing to back up or delete managed Skill path {} via {}",
                            canon_link.display(),
                            link_path.display()
                        ));
                    }
                    let backup = backup_existing_path(
                        &link_path,
                        backups_dir,
                        &format!("agent-skill-link-{slug}-{skill_name}"),
                    )?;
                    remove_path_any(&link_path).map_err(|error| {
                        format!(
                            "cannot remove backed-up path {} before symlinking: {error}",
                            link_path.display()
                        )
                    })?;
                    create_symlink(&target_path, &link_path)?;
                    outcomes.push(SymlinkOutcome {
                        skill: skill_name.to_owned(),
                        link_path,
                        target_path,
                        action: "replaced_with_backup",
                        backup_path: Some(backup),
                    });
                }
            }
        }
    }
    Ok(outcomes)
}

fn inspect_skill_symlinks(
    home: &Path,
    managed_root: &Path,
    skill_names: &[&str],
    link_dirs: &[&str],
) -> Vec<Value> {
    let canonical_managed_root = fs::canonicalize(managed_root).ok();
    let mut entries = Vec::new();
    for rel_dir in link_dirs {
        let dir = home.join(rel_dir);
        let Ok(dir_meta) = fs::metadata(&dir) else {
            continue;
        };
        if !dir_meta.is_dir() {
            continue;
        }
        let canonical_dir = fs::canonicalize(&dir).ok();
        if canonical_managed_root.is_some() && canonical_dir == canonical_managed_root {
            let dir_target = fs::read_link(&dir)
                .ok()
                .map(|path| path.display().to_string());
            for &skill_name in skill_names {
                entries.push(json!({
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
            let (state, current_target) = match fs::symlink_metadata(&link_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => ("missing", None),
                Err(_) => ("unreadable", None),
                Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(&link_path) {
                    Ok(observed)
                        if observed == target_path
                            || (canonical_target.is_some()
                                && fs::canonicalize(&link_path).ok() == canonical_target) =>
                    {
                        ("linked", Some(observed.display().to_string()))
                    }
                    Ok(observed) => ("points_elsewhere", Some(observed.display().to_string())),
                    Err(_) => ("unreadable", None),
                },
                Ok(_) => ("real_path", None),
            };
            entries.push(json!({
                "skill": skill_name,
                "link_path": link_path,
                "expected_target": target_path,
                "current_target": current_target,
                "state": state,
            }));
        }
    }
    entries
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

fn replace_symlink(target: &Path, link: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let parent = link
            .parent()
            .ok_or_else(|| format!("symlink {} has no parent directory", link.display()))?;
        let tmp = parent.join(format!(".herdr-link-tmp-{}", next_nonce()));
        create_symlink(target, &tmp)?;
        if let Err(error) = fs::rename(&tmp, link) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "cannot repoint symlink {} -> {}: {error}",
                link.display(),
                target.display()
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
        create_symlink(target, link)
    }
}

fn read_marker(target: &Path) -> Result<InstalledMarker, String> {
    let path = target.join(INSTALLED_MARKER);
    let bytes = fs::read(&path).map_err(|_| {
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
    let seq = BACKUP_NONCE.fetch_add(1, Ordering::Relaxed);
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

    fn repo_assets_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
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
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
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
    fn status_distinguishes_unavailable_runtime_identity_from_drift() {
        assert_eq!(
            classify_installed_skill(true, false, false),
            ("runtime_unavailable", false)
        );
        assert_eq!(
            classify_installed_skill(true, true, false),
            ("drift", false)
        );
        assert_eq!(
            classify_installed_skill(true, true, true),
            ("current", true)
        );
        assert_eq!(
            classify_installed_skill(false, false, false),
            ("corrupt", false)
        );
        assert_eq!(
            classify_installed_skill(false, true, true),
            ("corrupt", false)
        );
    }

    #[test]
    fn tracked_skill_bundles_are_valid_and_cover_herdr_and_herdr_mcp() {
        let repo_root = repo_assets_root();
        for spec in MANAGED_SPECS {
            let root = repo_root.join(spec.source_root);
            let manifest_bytes = fs::read(root.join("manifest.json")).unwrap();
            let manifest: SkillManifest = serde_json::from_slice(&manifest_bytes).unwrap();
            validate_manifest_for(&manifest, spec.name).unwrap();
            verify_installed_files(&root, &manifest).unwrap();
            let skill_bytes = fs::read(root.join("SKILL.md")).unwrap();
            validate_skill_entrypoint_for(&skill_bytes, spec.name).unwrap();
        }

        let herdr_skill =
            fs::read_to_string(repo_root.join(HERDR_SOURCE_ROOT).join("SKILL.md")).unwrap();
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
            "herdr-mcp agent inbox",
            "herdr_mcp.core.status",
            "herdr_mcp.core.terminals.list",
            "herdr_mcp.core.terminals.get",
            "herdr_mcp.core.terminals.read",
            "herdr_mcp.core.terminals.send",
            "herdr_mcp.terminal.list",
            "herdr_mcp.terminal.read",
            "herdr_mcp.terminal.search",
        ] {
            assert!(
                herdr_skill.contains(required),
                "assets/local-agent-skill/herdr/SKILL.md missing required guidance: {required}"
            );
        }

        let runtime_ref = fs::read_to_string(
            repo_root
                .join(SOURCE_ROOT)
                .join("references/herdr-runtime.md"),
        )
        .unwrap();
        for required in [
            "HC_TERMINAL_ID",
            "HERDR_ENV=1",
            "~/.agents/skills/herdr/SKILL.md",
            "loopback_open",
            "herdr_mcp.core.status",
            "herdr_mcp.core.terminals.send",
            "herdr_mcp.terminal.list",
            "herdr_mcp.terminal.read",
            "herdr_mcp.terminal.search",
        ] {
            assert!(
                runtime_ref.contains(required),
                "references/herdr-runtime.md missing required guidance: {required}"
            );
        }
    }

    #[test]
    fn sync_adopts_unmanaged_herdr_with_backup_is_idempotent_and_reports_backup_in_status() {
        let root = test_dir("adopt-herdr");
        let home = root.join("home");
        let backups = root.join("backups");
        let user_herdr = home.join(".agents/skills/herdr");
        fs::create_dir_all(&user_herdr).unwrap();
        fs::write(user_herdr.join("SKILL.md"), b"user-custom-herdr-skill").unwrap();
        fs::write(user_herdr.join("custom-note.txt"), b"keep-in-backup").unwrap();

        let repo_root = repo_assets_root();
        let src = source();

        let first = sync_all_with(&home, &backups, &src, "test", |repo_path, _| {
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap();

        assert_eq!(first["ok"], json!(true));
        assert_eq!(first["skills"]["herdr-mcp"]["action"], json!("updated"));
        assert_eq!(
            first["skills"]["herdr"]["action"],
            json!("adopted_with_backup")
        );
        let backup_path = PathBuf::from(
            first["skills"]["herdr"]["backup_path"]
                .as_str()
                .expect("herdr takeover must report backup_path"),
        );
        assert!(backup_path.starts_with(&backups));
        assert_eq!(
            fs::read(backup_path.join("SKILL.md")).unwrap(),
            b"user-custom-herdr-skill"
        );
        assert_eq!(
            fs::read(backup_path.join("custom-note.txt")).unwrap(),
            b"keep-in-backup"
        );
        assert!(
            fs::read_to_string(user_herdr.join("SKILL.md"))
                .unwrap()
                .contains("loopback_open")
        );

        // Status reports current=true and preserves backup_path for herdr.
        let status = status_json_for_home(&home, &Ok(src.clone()));
        assert_eq!(status["current"], json!(true));
        assert_eq!(status["skills"]["herdr"]["state"], json!("current"));
        assert_eq!(
            status["skills"]["herdr"]["backup_path"],
            json!(backup_path.display().to_string())
        );

        // Repeated sync is idempotent and does not create another backup.
        let backup_count_before = fs::read_dir(&backups).unwrap().count();
        let second = sync_all_with(&home, &backups, &src, "test", |repo_path, _| {
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap();
        assert_eq!(second["skills"]["herdr-mcp"]["action"], json!("unchanged"));
        assert_eq!(second["skills"]["herdr"]["action"], json!("unchanged"));
        assert_eq!(fs::read_dir(&backups).unwrap().count(), backup_count_before);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_manages_symlinks_only_in_existing_agent_dirs_repoints_and_backs_up_real_dirs() {
        let root = test_dir("symlinks");
        let home = root.join("home");
        let backups = root.join("backups");

        // Create ~/.claude/skills and ~/.pi/agent/skills, but deliberately do NOT
        // create ~/.codex/skills so we prove missing dirs are never created.
        let claude_skills = home.join(".claude/skills");
        let pi_skills = home.join(".pi/agent/skills");
        let codex_skills = home.join(".codex/skills");
        fs::create_dir_all(&claude_skills).unwrap();
        fs::create_dir_all(&pi_skills).unwrap();

        // Pre-seed ~/.claude/skills/herdr as a symlink pointing elsewhere.
        let wrong_target = root.join("somewhere-else");
        fs::create_dir_all(&wrong_target).unwrap();
        create_symlink(&wrong_target, &claude_skills.join("herdr")).unwrap();

        // Pre-seed ~/.pi/agent/skills/herdr-mcp as a real directory.
        let pi_real_dir = pi_skills.join("herdr-mcp");
        fs::create_dir_all(&pi_real_dir).unwrap();
        fs::write(pi_real_dir.join("SKILL.md"), b"old-pi-real-dir").unwrap();

        let repo_root = repo_assets_root();
        let src = source();
        let result = sync_all_with(&home, &backups, &src, "test", |repo_path, _| {
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap();

        assert!(
            !codex_skills.exists(),
            "missing ~/.codex/skills must not be created"
        );

        let expected_herdr = home.join(".agents/skills/herdr");
        let expected_herdr_mcp = home.join(".agents/skills/herdr-mcp");

        assert_eq!(
            fs::read_link(claude_skills.join("herdr")).unwrap(),
            expected_herdr
        );
        assert_eq!(
            fs::read_link(claude_skills.join("herdr-mcp")).unwrap(),
            expected_herdr_mcp
        );
        assert_eq!(
            fs::read_link(pi_skills.join("herdr")).unwrap(),
            expected_herdr
        );
        assert_eq!(
            fs::read_link(pi_skills.join("herdr-mcp")).unwrap(),
            expected_herdr_mcp
        );

        let symlinks = result["symlinks"].as_array().unwrap();
        assert_eq!(symlinks.len(), 4);
        assert!(symlinks.iter().any(|item| {
            item["link_path"] == json!(claude_skills.join("herdr"))
                && item["action"] == json!("repointed")
        }));
        let replaced = symlinks
            .iter()
            .find(|item| {
                item["link_path"] == json!(pi_skills.join("herdr-mcp"))
                    && item["action"] == json!("replaced_with_backup")
            })
            .expect("real directory must be backed up and replaced with symlink");
        let real_backup = PathBuf::from(replaced["backup_path"].as_str().unwrap());
        assert!(real_backup.starts_with(&backups));
        assert_eq!(
            fs::read(real_backup.join("SKILL.md")).unwrap(),
            b"old-pi-real-dir"
        );

        // Second sync leaves all symlinks unchanged.
        let second = sync_all_with(&home, &backups, &src, "test", |repo_path, _| {
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap();
        assert!(
            second["symlinks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["action"] == json!("unchanged"))
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_fetch_failure_on_second_skill_leaves_existing_install_untouched() {
        let root = test_dir("partial-fetch-fail");
        let home = root.join("home");
        let backups = root.join("backups");
        let repo_root = repo_assets_root();
        let first_src = source();

        // Install initial valid state.
        sync_all_with(&home, &backups, &first_src, "test", |repo_path, _| {
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap();

        let prior_mcp_marker =
            fs::read(home.join(".agents/skills/herdr-mcp").join(INSTALLED_MARKER)).unwrap();
        let prior_herdr_marker =
            fs::read(home.join(".agents/skills/herdr").join(INSTALLED_MARKER)).unwrap();

        // Next sync fails when fetching the second skill (herdr).
        let mut next_src = first_src.clone();
        next_src.runtime_version = "1.0.2-test".to_owned();
        let err = sync_all_with(&home, &backups, &next_src, "test", |repo_path, _| {
            if repo_path.starts_with(HERDR_SOURCE_ROOT) {
                return Err("simulated network failure for herdr skill".to_owned());
            }
            fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
        })
        .unwrap_err();
        assert!(err.contains("simulated network failure"));

        // Neither skill was modified.
        assert_eq!(
            fs::read(home.join(".agents/skills/herdr-mcp").join(INSTALLED_MARKER)).unwrap(),
            prior_mcp_marker
        );
        assert_eq!(
            fs::read(home.join(".agents/skills/herdr").join(INSTALLED_MARKER)).unwrap(),
            prior_herdr_marker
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
        let backups = root.join("backups");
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

        // 3. ~/.codex/skills is a real dir with an existing relative symlink for herdr.
        let codex_skills = home.join(".codex/skills");
        fs::create_dir_all(&codex_skills).unwrap();
        let relative_herdr = PathBuf::from("../../.agents/skills/herdr");
        create_symlink(&relative_herdr, &codex_skills.join("herdr")).unwrap();

        let repo_root = repo_assets_root();
        let src = source();

        for pass in 1..=2 {
            let result = sync_all_with(&home, &backups, &src, "test", |repo_path, _| {
                fs::read(repo_root.join(repo_path)).map_err(|err| err.to_string())
            })
            .unwrap();

            // Managed skills must stay real directories with intact SKILL.md (never self-looped).
            for skill in ["herdr-mcp", "herdr"] {
                let skill_dir = managed_root.join(skill);
                let meta = fs::symlink_metadata(&skill_dir).unwrap();
                assert!(
                    meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                    "pass {pass}: {skill} under managed_root must remain a real directory"
                );
                assert!(
                    skill_dir.join("SKILL.md").is_file(),
                    "pass {pass}: {skill}/SKILL.md must remain intact"
                );
            }

            // No backups must ever be created for managed_root or covered dir symlinks.
            assert!(
                !backups.exists() || fs::read_dir(&backups).unwrap().count() == 0,
                "pass {pass}: no backups should be created"
            );
            assert!(
                result.get("backups").is_none(),
                "pass {pass}: sync result must not report backups"
            );

            let symlinks = result["symlinks"].as_array().unwrap();
            for covered_dir in [home.join(".claude/skills"), home.join(".pi/agent/skills")] {
                for skill in ["herdr-mcp", "herdr"] {
                    let entry = symlinks
                        .iter()
                        .find(|item| item["link_path"] == json!(covered_dir.join(skill)))
                        .expect("covered dir symlink entry must be reported");
                    assert_eq!(entry["action"], json!("covered_by_dir_link"));
                }
            }

            // Existing relative symlink in ~/.codex/skills/herdr must stay untouched.
            let codex_herdr = symlinks
                .iter()
                .find(|item| item["link_path"] == json!(codex_skills.join("herdr")))
                .unwrap();
            assert_eq!(codex_herdr["action"], json!("unchanged"));
            assert_eq!(
                fs::read_link(codex_skills.join("herdr")).unwrap(),
                relative_herdr
            );

            // status must report covered_by_dir_link for both dir-symlinked agent dirs
            // and linked for the relative symlink in ~/.codex/skills/herdr.
            let status = status_json_for_home(&home, &Ok(src.clone()));
            assert_eq!(status["current"], json!(true));
            let status_links = status["symlinks"].as_array().unwrap();
            for covered_dir in [home.join(".claude/skills"), home.join(".pi/agent/skills")] {
                for skill in ["herdr-mcp", "herdr"] {
                    let entry = status_links
                        .iter()
                        .find(|item| item["link_path"] == json!(covered_dir.join(skill)))
                        .unwrap();
                    assert_eq!(entry["state"], json!("covered_by_dir_link"));
                }
            }
            let status_codex_herdr = status_links
                .iter()
                .find(|item| item["link_path"] == json!(codex_skills.join("herdr")))
                .unwrap();
            assert_eq!(status_codex_herdr["state"], json!("linked"));
        }

        let _ = fs::remove_dir_all(root);
    }
}
