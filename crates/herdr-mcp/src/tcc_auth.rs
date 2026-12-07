//! Runtime macOS TCC code-identity inspection, authorization state, protected-root
//! filesystem gating, update re-authorization pause, and setup guidance (P1-3).
//!
//! Design invariants:
//! - Authorization state is strictly `granted | required | unknown`.
//! - `unknown` is NEVER reported as `ready` or `OK`.
//! - Protected-root detection uses the pure lexical check first so background or
//!   status/health paths never stall on a macOS consent dialog.
//! - Live probes are bounded and non-blocking (never spawn unbounded threads or
//!   block when a prompt is already pending).
//! - Local self-signed builds bind TCC to a strict designated requirement;
//!   legacy ad-hoc builds bind TCC to `cdhash`. Identity changes pause updates
//!   unless explicitly forced and require authorization to be verified again.

use crate::local_signing_identity::{IdentityContinuity, compare_requirements, parse_requirement};
use crate::locale::Locale;
#[cfg(any(target_os = "macos", test))]
use crate::macos_permissions;
use crate::single_host::TccAuthorizationState;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Stable error code returned for protected-root filesystem requests when
/// macOS TCC authorization is not `granted`.
pub(crate) const TCC_AUTHORIZATION_REQUIRED_CODE: &str = "macos_tcc_authorization_required";

/// Stable operator guidance sequence for macOS TCC re-authorization.
pub(crate) const TCC_REAUTH_NEXT_STEP: &str =
    "herdr-mcp permissions setup → click Allow → herdr-mcp permissions verify";

/// Update pause code recorded when an update pauses before switching due to TCC
/// re-authorization or an unknown probe.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) const UPDATE_PAUSED_TCC_CODE: &str = "update_paused_tcc_reauth";

/// Auto-update pause code recorded when scheduled auto-update pauses before
/// switching due to TCC re-authorization or an unknown probe.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) const AUTO_UPDATE_PAUSED_TCC_CODE: &str = "auto_update_paused_tcc_reauth";

const RUNTIME_AUTH_FILE: &str = "tcc-runtime-auth.json";
const UPDATE_PAUSE_FILE: &str = "tcc-update-pause.json";
const RUNTIME_AUTH_SCHEMA_VERSION: u32 = 1;
const UPDATE_PAUSE_SCHEMA_VERSION: u32 = 1;

#[cfg(target_os = "macos")]
const CODESIGN_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Code-signing identity of a runtime (or candidate) executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeCodeIdentity {
    /// Signing mode: `"adhoc"`, `"developer-id"`, `"local-self-signed"`, `"signed-no-team"`,
    /// `"unsigned-or-unverifiable"`, `"unverifiable"`, or `"not-applicable"`.
    pub mode: String,
    pub identifier: Option<String>,
    pub team: Option<String>,
    pub cdhash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub designated_requirement: Option<String>,
}

impl RuntimeCodeIdentity {
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn not_applicable() -> Self {
        Self {
            mode: "not-applicable".to_owned(),
            identifier: None,
            team: None,
            cdhash: None,
            designated_requirement: None,
        }
    }

    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) fn unverifiable() -> Self {
        Self {
            mode: "unverifiable".to_owned(),
            identifier: None,
            team: None,
            cdhash: None,
            designated_requirement: None,
        }
    }

    /// Compact, secret-free human summary for CLI/status output.
    pub(crate) fn summary(&self) -> String {
        let mut parts = vec![format!("mode={}", self.mode)];
        if let Some(team) = self.team.as_deref() {
            parts.push(format!("team={team}"));
        }
        if let Some(identifier) = self.identifier.as_deref() {
            parts.push(format!("identifier={identifier}"));
        }
        if let Some(cdhash) = self.cdhash.as_deref() {
            let short = if cdhash.len() > 16 {
                &cdhash[..16]
            } else {
                cdhash
            };
            parts.push(format!("cdhash={short}"));
        }
        parts.join(" ")
    }
}

/// Classification of moving from one runtime executable's code identity to a
/// candidate generation's code identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdentityTransition {
    /// TCC identity is preserved (same Developer ID team + identifier, or
    /// identical ad-hoc/signed-no-team cdhash).
    Preserved,
    /// Identity differs in a way that drops macOS TCC authorization (e.g.
    /// ad-hoc cdhash change, signing mode change, or Team ID / identifier
    /// change).
    AuthorizationLost,
    /// One or both identities could not be verified — fail closed.
    Unknown,
}

/// Outcome of one bounded non-blocking TCC protected-path probe.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundedProbeOutcome {
    Granted,
    Denied,
    TimedOut,
    NotPresent,
    Unknown(String),
    NotApplicable,
}

/// Authoritative snapshot of macOS TCC authorization for the runtime code
/// identity, shared across `status`, `doctor --json` (`single_host.tcc`),
/// `/health`, protected-root fs gating, and update pausing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeTccAuthSnapshot {
    pub authorization_state: TccAuthorizationState,
    /// Strictly `authorization_state == Granted`. `Unknown` is NEVER `ready`.
    pub ready: bool,
    pub authorization_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    pub code_identity: Option<RuntimeCodeIdentity>,
    pub probe: String,
    pub probed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

impl RuntimeTccAuthSnapshot {
    pub(crate) fn as_health_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "authorization_state": "unknown",
                "ready": false,
                "authorization_required": false,
                "code_identity": Value::Null,
                "probe": "serialization_failed",
                "probed_at_ms": Value::Null,
                "reason": "tcc_snapshot_serialization_failed",
            })
        })
    }
}

/// Persisted authorization receipt stored at `<config_dir>/tcc-runtime-auth.json`.
/// Never contains secrets; binds the verified authorization verdict to one
/// observed `RuntimeCodeIdentity`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedRuntimeTccAuth {
    pub schema_version: u32,
    pub authorization_state: TccAuthorizationState,
    pub code_identity: RuntimeCodeIdentity,
    pub probe: String,
    pub probed_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Durable record persisted when `update apply` or `update auto` pauses before
/// switching because TCC re-authorization is required or the probe is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TccUpdatePauseRecord {
    pub schema_version: u32,
    pub paused: bool,
    pub code: String,
    pub reason: String,
    pub target_version: String,
    pub target_tag: String,
    pub current_identity: Option<RuntimeCodeIdentity>,
    pub candidate_identity: Option<RuntimeCodeIdentity>,
    pub authorization_state: TccAuthorizationState,
    pub identity_transition: IdentityTransition,
    pub one_command_guidance: String,
    pub next_action: String,
    pub recorded_at_ms: u64,
}

/// Decision made by the updater before switching `runtime/current`.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TccUpdateGateDecision {
    /// Identity is preserved and current authorization is granted (or platform
    /// does not use macOS TCC). Safe to switch.
    Proceed,
    /// Explicit `--force` acknowledged the identity change / unknown probe.
    /// Caller must mark authorization required so protected roots remain closed
    /// until `herdr-mcp permissions verify` passes.
    ProceedForced {
        reason: String,
        identity_transition: IdentityTransition,
    },
    /// Pause before switching; record in update status and guide the user.
    Pause(Box<TccUpdatePauseRecord>),
}

/// Parse `/usr/bin/codesign -dvvv --requirements -` stdout and stderr into a
/// [`RuntimeCodeIdentity`]. Pure and cross-platform testable.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn parse_codesign_output(stdout: &str, stderr: &str) -> RuntimeCodeIdentity {
    let identifier = line_value(stderr, "Identifier=");
    let team = line_value(stderr, "TeamIdentifier=")
        .filter(|value| value != "not set" && !value.is_empty());
    let cdhash = line_value(stderr, "CDHash=")
        .or_else(|| line_value(stderr, "CandidateCDHash sha256="))
        .or_else(|| line_value(stderr, "CandidateCDHashFull sha256="));
    let designated_requirement = line_value(stdout, "designated => ")
        .or_else(|| line_value(stderr, "# designated => "))
        .or_else(|| line_value(stderr, "designated => "));
    let is_adhoc = stderr.lines().any(|line| line.trim() == "Signature=adhoc")
        || designated_requirement
            .as_deref()
            .is_some_and(|req| req.trim_start().starts_with("cdhash "));
    let mode = if is_adhoc {
        "adhoc"
    } else if team.is_some() {
        "developer-id"
    } else if identifier.is_some() {
        "signed-no-team"
    } else {
        "unsigned-or-unverifiable"
    };
    RuntimeCodeIdentity {
        mode: mode.to_owned(),
        identifier,
        team,
        cdhash,
        designated_requirement,
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn line_value(text: &str, prefix: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix(prefix))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Compare two runtime code identities to determine whether macOS TCC
/// authorization would survive switching from `current` to `candidate`.
pub(crate) fn compare_identities(
    current: &RuntimeCodeIdentity,
    candidate: &RuntimeCodeIdentity,
) -> IdentityTransition {
    if is_unverifiable_mode(&current.mode) || is_unverifiable_mode(&candidate.mode) {
        return IdentityTransition::Unknown;
    }
    if current.mode == "not-applicable" && candidate.mode == "not-applicable" {
        return IdentityTransition::Preserved;
    }
    if current.mode != candidate.mode {
        return IdentityTransition::AuthorizationLost;
    }
    match current.mode.as_str() {
        "local-self-signed" => {
            match compare_requirements(local_requirement(current), local_requirement(candidate)) {
                IdentityContinuity::Same => IdentityTransition::Preserved,
                IdentityContinuity::Changed => IdentityTransition::AuthorizationLost,
                IdentityContinuity::Unknown => IdentityTransition::Unknown,
            }
        }
        "developer-id" => {
            if current.team.is_some()
                && current.team == candidate.team
                && current.identifier.is_some()
                && current.identifier == candidate.identifier
            {
                IdentityTransition::Preserved
            } else {
                IdentityTransition::AuthorizationLost
            }
        }
        "adhoc" | "signed-no-team" => match (&current.cdhash, &candidate.cdhash) {
            (Some(a), Some(b)) if a == b => IdentityTransition::Preserved,
            (Some(_), Some(_)) => IdentityTransition::AuthorizationLost,
            _ => IdentityTransition::Unknown,
        },
        _ => IdentityTransition::Unknown,
    }
}

fn local_requirement(identity: &RuntimeCodeIdentity) -> Option<&str> {
    let requirement = identity.designated_requirement.as_deref()?;
    let (identifier, _) = parse_requirement(requirement)?;
    (identity.team.is_none() && identity.identifier.as_deref() == Some(identifier))
        .then_some(requirement)
}

fn is_unverifiable_mode(mode: &str) -> bool {
    matches!(mode, "unverifiable" | "unsigned-or-unverifiable" | "")
}

/// Specific machine-readable reason when comparing two identities fails or
/// loses authorization.
fn identity_change_reason(
    current: Option<&RuntimeCodeIdentity>,
    candidate: &RuntimeCodeIdentity,
    transition: IdentityTransition,
) -> String {
    match transition {
        IdentityTransition::Unknown => "runtime_code_identity_unverifiable".to_owned(),
        IdentityTransition::Preserved => "identity_preserved".to_owned(),
        IdentityTransition::AuthorizationLost => {
            let Some(current) = current else {
                return "runtime_code_identity_unverifiable".to_owned();
            };
            if current.mode == "adhoc" || candidate.mode == "adhoc" {
                if current.mode == "adhoc" && candidate.mode == "adhoc" {
                    "adhoc_cdhash_changed".to_owned()
                } else {
                    "signing_mode_changed".to_owned()
                }
            } else if current.team != candidate.team {
                "signing_team_changed".to_owned()
            } else if current.identifier != candidate.identifier {
                "signing_identifier_changed".to_owned()
            } else {
                "runtime_code_identity_changed".to_owned()
            }
        }
    }
}

/// Inspect the code-signing identity of `path` with a bounded 2s timeout on
/// macOS. Cached by `(path, len, mtime)` in-process so `/health` and repeated
/// checks never repeatedly fork `/usr/bin/codesign`.
pub(crate) fn inspect_runtime_code_identity(path: &Path) -> RuntimeCodeIdentity {
    #[cfg(target_os = "macos")]
    {
        inspect_runtime_code_identity_macos(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        RuntimeCodeIdentity::not_applicable()
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct IdentityCacheKey {
    path: PathBuf,
    len: u64,
    mtime_nanos: u128,
}

#[cfg(target_os = "macos")]
static IDENTITY_CACHE: Mutex<Option<(IdentityCacheKey, RuntimeCodeIdentity)>> = Mutex::new(None);

#[cfg(target_os = "macos")]
fn inspect_runtime_code_identity_macos(path: &Path) -> RuntimeCodeIdentity {
    use crate::child_process;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::thread;

    let Ok(meta) = std::fs::metadata(path) else {
        return RuntimeCodeIdentity::unverifiable();
    };
    if !meta.is_file() {
        return RuntimeCodeIdentity::unverifiable();
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = IdentityCacheKey {
        path: path.to_path_buf(),
        len: meta.len(),
        mtime_nanos,
    };
    if let Ok(guard) = IDENTITY_CACHE.lock()
        && let Some((cached_key, cached_identity)) = guard.as_ref()
        && cached_key == &key
    {
        return cached_identity.clone();
    }

    let mut command = Command::new("/usr/bin/codesign");
    command
        .args(["-dvvv", "--requirements", "-"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    child_process::configure_process_group(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return RuntimeCodeIdentity::unverifiable(),
    };
    let _registration = child_process::register_owned_child("codesign-runtime-identity", &child);
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        child_process::terminate_and_reap(&mut child);
        return RuntimeCodeIdentity::unverifiable();
    };
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.by_ref().take(64 * 1024).read_to_end(&mut buf);
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(64 * 1024).read_to_end(&mut buf);
        buf
    });
    let status = child_process::wait_bounded(&mut child, CODESIGN_PROBE_TIMEOUT);
    let out_bytes = out_reader.join().unwrap_or_default();
    let err_bytes = err_reader.join().unwrap_or_default();
    if !matches!(status, Ok(Some(exit)) if exit.success()) {
        return RuntimeCodeIdentity {
            mode: "unsigned-or-unverifiable".to_owned(),
            identifier: None,
            team: None,
            cdhash: None,
            designated_requirement: None,
        };
    }
    let mut identity = parse_codesign_output(
        &String::from_utf8_lossy(&out_bytes),
        &String::from_utf8_lossy(&err_bytes),
    );
    if identity.mode == "signed-no-team"
        && let Some(requirement) = local_requirement(&identity)
        && parse_requirement(requirement).map(|(identifier, _)| identifier)
            == Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER)
    {
        if crate::local_signing_identity::macos::verify_requirement(path, requirement).is_err() {
            return RuntimeCodeIdentity::unverifiable();
        }
        identity.mode = "local-self-signed".to_owned();
    }
    if let Ok(mut guard) = IDENTITY_CACHE.lock() {
        *guard = Some((key, identity.clone()));
    }
    identity
}

/// Resolve the runtime executable path whose TCC identity is tracked.
/// Prefers `<config_dir>/runtime/current/herdr-mcp` when present.
pub(crate) fn active_runtime_binary_path(config_dir: &Path) -> PathBuf {
    config_dir.join("runtime/current/herdr-mcp")
}

/// Path to the persisted runtime TCC authorization receipt.
pub(crate) fn runtime_auth_path(config_dir: &Path) -> PathBuf {
    config_dir.join(RUNTIME_AUTH_FILE)
}

/// Path to the persisted TCC update pause record.
pub(crate) fn update_pause_path(config_dir: &Path) -> PathBuf {
    config_dir.join("update").join(UPDATE_PAUSE_FILE)
}

/// Persist one runtime TCC authorization receipt atomically.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn persist_runtime_tcc_auth(
    config_dir: &Path,
    record: &PersistedRuntimeTccAuth,
) -> Result<(), String> {
    let path = runtime_auth_path(config_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| format!("cannot serialize runtime TCC auth state: {error}"))?;
    crate::mutation::atomic_write(&path, &bytes).map_err(|error| error.message)
}

/// Read the persisted runtime TCC authorization receipt, if present and valid.
pub(crate) fn read_persisted_runtime_tcc_auth(
    config_dir: &Path,
) -> Result<Option<PersistedRuntimeTccAuth>, String> {
    let path = runtime_auth_path(config_dir);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect runtime TCC auth state {}: {error}",
                path.display()
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(format!(
                "runtime TCC auth state must be a regular file: {}",
                path.display()
            ));
        }
        Ok(_) => {}
    }
    let bytes = std::fs::read(&path).map_err(|error| {
        format!(
            "cannot read runtime TCC auth state {}: {error}",
            path.display()
        )
    })?;
    let record: PersistedRuntimeTccAuth = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid runtime TCC auth state {}: {error}", path.display()))?;
    if record.schema_version != RUNTIME_AUTH_SCHEMA_VERSION {
        return Err(format!(
            "unsupported runtime TCC auth schema_version {}",
            record.schema_version
        ));
    }
    Ok(Some(record))
}

/// Persist a TCC update pause record so `herdr-mcp update status` and
/// `herdr-mcp status` report it durably without re-probing.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) fn persist_tcc_update_pause(
    config_dir: &Path,
    record: &TccUpdatePauseRecord,
) -> Result<(), String> {
    let path = update_pause_path(config_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| format!("cannot serialize TCC update pause record: {error}"))?;
    crate::mutation::atomic_write(&path, &bytes).map_err(|error| error.message)
}

/// Read the persisted TCC update pause record, if any.
pub(crate) fn persisted_tcc_update_pause(config_dir: &Path) -> Option<TccUpdatePauseRecord> {
    let path = update_pause_path(config_dir);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let record: TccUpdatePauseRecord = serde_json::from_slice(&bytes).ok()?;
    if record.schema_version != UPDATE_PAUSE_SCHEMA_VERSION || !record.paused {
        return None;
    }
    Some(record)
}

/// Remove any persisted TCC update pause record (called once an update
/// proceeds or commits).
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
pub(crate) fn clear_tcc_update_pause(config_dir: &Path) {
    let path = update_pause_path(config_dir);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = std::fs::remove_file(&path);
    }
}

/// Attach persisted TCC update pause fields and notice onto an `update status`
/// JSON object.
pub(crate) fn attach_tcc_update_pause_to_status(
    object: &mut Map<String, Value>,
    config_dir: &Path,
) {
    match persisted_tcc_update_pause(config_dir) {
        Some(record) => {
            object.insert("update_paused".to_owned(), json!(true));
            object.insert(
                "tcc_update_pause".to_owned(),
                serde_json::to_value(&record).unwrap_or_else(|_| json!({"paused": true})),
            );
            let notice = json!({
                "code": "tcc_reauthorization_required",
                "severity": "action_required",
                "fatal": false,
                "reason": record.reason,
                "target_version": record.target_version,
                "message": "Update paused before switching because macOS TCC re-authorization is required or could not be verified.",
                "one_command_guidance": record.one_command_guidance,
                "next_action": record.next_action,
            });
            if let Some(notices) = object.get_mut("notices").and_then(Value::as_array_mut) {
                notices.push(notice);
            } else {
                object.insert("notices".to_owned(), json!([notice]));
            }
            let runtime_in_progress =
                object.get("runtime_outcome").and_then(Value::as_str) == Some("in_progress");
            if !runtime_in_progress {
                object.insert(
                    "next_action".to_owned(),
                    json!(record.one_command_guidance.clone()),
                );
            }
        }
        None => {
            object.insert("update_paused".to_owned(), json!(false));
            object.insert("tcc_update_pause".to_owned(), json!({"paused": false}));
        }
    }
}

/// Pure, injectable evaluator for the runtime TCC authorization snapshot.
///
/// Guarantees:
/// - `unknown` NEVER produces `ready = true`.
/// - When `marker_required` is `Ok(true)`, returns `Required` without invoking
///   `probe_fn`.
/// - When a persisted record belongs to a *different* code identity
///   (`AuthorizationLost`), returns `Required` (previous grant is invalidated)
///   without promoting to `Granted`.
/// - When `allow_live_probe` is `false` (e.g. non-blocking `/health` reads),
///   returns the persisted verdict if identity matches, or `Unknown` otherwise.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_runtime_tcc_auth<F>(
    is_macos: bool,
    target_path: Option<&Path>,
    current_identity: Option<RuntimeCodeIdentity>,
    marker_required: Result<bool, String>,
    persisted: Result<Option<PersistedRuntimeTccAuth>, String>,
    allow_live_probe: bool,
    now_ms: u64,
    probe_fn: F,
) -> RuntimeTccAuthSnapshot
where
    F: FnOnce() -> BoundedProbeOutcome,
{
    let target_display = target_path.map(|p| p.to_string_lossy().into_owned());
    if !is_macos {
        return RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: current_identity,
            probe: "not_applicable".to_owned(),
            probed_at_ms: None,
            reason: Some(format!("tcc_not_applicable_on_{}", std::env::consts::OS)),
            next_action: None,
        };
    }

    let Some(identity) = current_identity else {
        return RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: None,
            probe: "skipped_binary_missing".to_owned(),
            probed_at_ms: None,
            reason: Some("runtime_binary_missing".to_owned()),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        };
    };

    if is_unverifiable_mode(&identity.mode) {
        return RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "skipped_identity_unverifiable".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: Some("runtime_code_identity_unverifiable".to_owned()),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        };
    }

    match marker_required {
        Ok(true) => {
            return RuntimeTccAuthSnapshot {
                authorization_state: TccAuthorizationState::Required,
                ready: false,
                authorization_required: true,
                target_path: target_display,
                code_identity: Some(identity),
                probe: "skipped_authorization_pending".to_owned(),
                probed_at_ms: Some(now_ms),
                reason: Some("authorization_required_marker_present".to_owned()),
                next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            };
        }
        Err(error) => {
            return RuntimeTccAuthSnapshot {
                authorization_state: TccAuthorizationState::Unknown,
                ready: false,
                authorization_required: false,
                target_path: target_display,
                code_identity: Some(identity),
                probe: "error".to_owned(),
                probed_at_ms: Some(now_ms),
                reason: Some(format!("authorization_marker_unreadable: {error}")),
                next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            };
        }
        Ok(false) => {}
    }

    let persisted_record = match persisted {
        Ok(record) => record,
        Err(error) => {
            return RuntimeTccAuthSnapshot {
                authorization_state: TccAuthorizationState::Unknown,
                ready: false,
                authorization_required: false,
                target_path: target_display,
                code_identity: Some(identity),
                probe: "error".to_owned(),
                probed_at_ms: Some(now_ms),
                reason: Some(format!("persisted_tcc_auth_unreadable: {error}")),
                next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            };
        }
    };

    if let Some(record) = persisted_record.as_ref() {
        match compare_identities(&record.code_identity, &identity) {
            IdentityTransition::AuthorizationLost => {
                let reason = identity_change_reason(
                    Some(&record.code_identity),
                    &identity,
                    IdentityTransition::AuthorizationLost,
                );
                return RuntimeTccAuthSnapshot {
                    authorization_state: TccAuthorizationState::Required,
                    ready: false,
                    authorization_required: true,
                    target_path: target_display,
                    code_identity: Some(identity),
                    probe: "identity_changed".to_owned(),
                    probed_at_ms: Some(record.probed_at_ms),
                    reason: Some(reason),
                    next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
                };
            }
            IdentityTransition::Unknown => {
                return RuntimeTccAuthSnapshot {
                    authorization_state: TccAuthorizationState::Unknown,
                    ready: false,
                    authorization_required: false,
                    target_path: target_display,
                    code_identity: Some(identity),
                    probe: "identity_unverifiable".to_owned(),
                    probed_at_ms: Some(record.probed_at_ms),
                    reason: Some("runtime_code_identity_unverifiable".to_owned()),
                    next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
                };
            }
            IdentityTransition::Preserved => {
                if !allow_live_probe {
                    let ready = record.authorization_state == TccAuthorizationState::Granted;
                    let authorization_required =
                        record.authorization_state == TccAuthorizationState::Required;
                    return RuntimeTccAuthSnapshot {
                        authorization_state: record.authorization_state,
                        ready,
                        authorization_required,
                        target_path: target_display,
                        code_identity: Some(identity),
                        probe: record.probe.clone(),
                        probed_at_ms: Some(record.probed_at_ms),
                        reason: record.reason.clone(),
                        next_action: (!ready).then(|| TCC_REAUTH_NEXT_STEP.to_owned()),
                    };
                }
                // Even if live probe is allowed, an explicitly persisted
                // `Required` verdict stays required until `permissions verify`
                // passes (no silent re-probing).
                if record.authorization_state == TccAuthorizationState::Required {
                    return RuntimeTccAuthSnapshot {
                        authorization_state: TccAuthorizationState::Required,
                        ready: false,
                        authorization_required: true,
                        target_path: target_display,
                        code_identity: Some(identity),
                        probe: record.probe.clone(),
                        probed_at_ms: Some(record.probed_at_ms),
                        reason: record
                            .reason
                            .clone()
                            .or_else(|| Some("tcc_authorization_required".to_owned())),
                        next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
                    };
                }
            }
        }
    }

    if !allow_live_probe {
        return RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "not_probed".to_owned(),
            probed_at_ms: None,
            reason: Some("tcc_probe_not_run".to_owned()),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        };
    }

    match probe_fn() {
        BoundedProbeOutcome::Granted => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Granted,
            ready: true,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "ok".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: None,
            next_action: None,
        },
        BoundedProbeOutcome::NotPresent => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Granted,
            ready: true,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "documents_absent".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: None,
            next_action: None,
        },
        BoundedProbeOutcome::Denied => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Required,
            ready: false,
            authorization_required: true,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "denied".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: Some("tcc_permission_denied".to_owned()),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        },
        BoundedProbeOutcome::TimedOut => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Required,
            ready: false,
            authorization_required: true,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "timeout".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: Some("tcc_probe_timed_out_prompt_pending".to_owned()),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        },
        BoundedProbeOutcome::Unknown(detail) => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "unknown".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: Some(detail),
            next_action: Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        },
        BoundedProbeOutcome::NotApplicable => RuntimeTccAuthSnapshot {
            authorization_state: TccAuthorizationState::Unknown,
            ready: false,
            authorization_required: false,
            target_path: target_display,
            code_identity: Some(identity),
            probe: "not_applicable".to_owned(),
            probed_at_ms: Some(now_ms),
            reason: Some("tcc_not_applicable".to_owned()),
            next_action: None,
        },
    }
}

/// Run one bounded, non-blocking TCC protected-path probe against `binary` on
/// macOS using the disclaimed probe boundary. Never hangs the caller past
/// `PROBE_TIMEOUT`.
#[cfg(target_os = "macos")]
pub(crate) fn run_bounded_probe_for_binary(binary: &Path) -> BoundedProbeOutcome {
    if !binary.is_file() {
        return BoundedProbeOutcome::Unknown("probe_binary_missing".to_owned());
    }
    match crate::tcc_broker::run_disclaimed_documents_probe(
        binary,
        macos_permissions::PROBE_TIMEOUT,
    ) {
        Ok(Some(status)) if status.success() => BoundedProbeOutcome::Granted,
        Ok(Some(status)) if status.code() == Some(77) => BoundedProbeOutcome::Denied,
        Ok(Some(status)) if status.code() == Some(66) => BoundedProbeOutcome::NotPresent,
        Ok(Some(status)) => {
            BoundedProbeOutcome::Unknown(format!("probe_exit_{}", status.code().unwrap_or(-1)))
        }
        Ok(None) => BoundedProbeOutcome::TimedOut,
        Err(error) => BoundedProbeOutcome::Unknown(format!("probe_spawn_failed: {error}")),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn run_bounded_probe_for_binary(_binary: &Path) -> BoundedProbeOutcome {
    BoundedProbeOutcome::NotApplicable
}

/// Select the binary that owns TCC probes for `config_dir`.
///
/// Prefers `<config_dir>/runtime/current/herdr-mcp`; when `HERDR_MCP_TCC_BROKER=1`
/// and the stable broker is installed, falls back to the broker only for probing
/// legacy 4-process setups while keeping the runtime binary's identity primary.
fn select_identity_and_probe_binary(config_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let runtime_bin = active_runtime_binary_path(config_dir);
    let runtime_present = runtime_bin.is_file();
    let broker_bin = crate::tcc_broker::broker_path(config_dir);
    let broker_present = crate::tcc_broker::status(&broker_bin).is_some();

    let identity_target = if runtime_present {
        Some(runtime_bin.clone())
    } else if broker_present {
        Some(broker_bin.clone())
    } else {
        None
    };

    let probe_target =
        if std::env::var("HERDR_MCP_TCC_BROKER").ok().as_deref() == Some("1") && broker_present {
            Some(broker_bin)
        } else if runtime_present {
            Some(runtime_bin)
        } else if broker_present {
            Some(broker_bin)
        } else {
            None
        };

    (identity_target, probe_target)
}

/// Collect the runtime TCC authorization snapshot for `config_dir`.
///
/// When `allow_live_probe` is `false` (used by `/health`), performs zero TCC
/// syscalls and relies only on cached/bounded code-identity metadata, the
/// `authorization-required` marker, and persisted verification records.
pub(crate) fn collect_runtime_tcc_auth(
    config_dir: &Path,
    allow_live_probe: bool,
) -> RuntimeTccAuthSnapshot {
    let (identity_target, probe_target) = select_identity_and_probe_binary(config_dir);
    let current_identity = identity_target
        .as_deref()
        .map(inspect_runtime_code_identity);
    #[cfg(any(target_os = "macos", test))]
    let marker = macos_permissions::authorization_required(config_dir);
    #[cfg(not(any(target_os = "macos", test)))]
    let marker = Ok(false);
    let persisted = read_persisted_runtime_tcc_auth(config_dir);
    let now_ms = unix_now_ms();
    let probe_enabled =
        allow_live_probe && std::env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_none();

    evaluate_runtime_tcc_auth(
        cfg!(target_os = "macos"),
        identity_target.as_deref(),
        current_identity,
        marker,
        persisted,
        probe_enabled,
        now_ms,
        || match probe_target.as_deref() {
            Some(binary) => run_bounded_probe_for_binary(binary),
            None => BoundedProbeOutcome::Unknown("probe_binary_missing".to_owned()),
        },
    )
}

/// Record a `permissions verify` outcome for the active runtime identity.
/// Protected roots reopen ONLY after `verify` passes (`Granted`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn record_verify_outcome(
    config_dir: &Path,
    state: TccAuthorizationState,
    probe: &str,
    reason: Option<String>,
) -> Result<(), String> {
    let target = active_runtime_binary_path(config_dir);
    let target = if target.is_file() {
        target
    } else {
        let broker = crate::tcc_broker::broker_path(config_dir);
        if broker.is_file() {
            broker
        } else {
            std::env::current_exe().unwrap_or(target)
        }
    };
    let identity = inspect_runtime_code_identity(&target);
    let record = PersistedRuntimeTccAuth {
        schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
        authorization_state: state,
        code_identity: identity,
        probe: probe.to_owned(),
        probed_at_ms: unix_now_ms(),
        reason,
    };
    persist_runtime_tcc_auth(config_dir, &record)
}

/// Mark that a specific runtime identity requires explicit re-authorization
/// (called by `permissions setup` and `update apply --force`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn record_reauth_required_for_identity(
    config_dir: &Path,
    identity: RuntimeCodeIdentity,
    reason: &str,
) -> Result<(), String> {
    let record = PersistedRuntimeTccAuth {
        schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
        authorization_state: TccAuthorizationState::Required,
        code_identity: identity,
        probe: "reauthorization_required".to_owned(),
        probed_at_ms: unix_now_ms(),
        reason: Some(reason.to_owned()),
    };
    persist_runtime_tcc_auth(config_dir, &record)
}

/// Extract the target filesystem path from an MCP fs tool's arguments.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn fs_operation_target_path(
    op: &str,
    arguments: &Value,
    home: &Path,
) -> Option<PathBuf> {
    let key = match op {
        "fs_read" | "fs_list" | "fs_image" | "fs_edit" | "fs_write" => "path",
        "fs_grep" | "fs_patch" => "root",
        _ => return None,
    };
    let raw = arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(expand_leading_tilde(raw, home))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn expand_leading_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Build the stable refusal payload for a protected-root filesystem request
/// when macOS TCC authorization is not `granted`.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn protected_root_authorization_required_payload(
    op: &str,
    path: &Path,
    auth: &RuntimeTccAuthSnapshot,
) -> Value {
    json!({
        "ok": false,
        "code": TCC_AUTHORIZATION_REQUIRED_CODE,
        "reason": TCC_AUTHORIZATION_REQUIRED_CODE,
        "operation": op,
        "path": path.to_string_lossy(),
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "authorization_state": auth.authorization_state,
        "authorization_required": true,
        "code_identity": auth.code_identity,
        "message": format!(
            "macOS TCC authorization is {} for protected root; no filesystem operation was executed",
            auth.authorization_state.as_str()
        ),
        "next_action": TCC_REAUTH_NEXT_STEP,
        "hint": TCC_REAUTH_NEXT_STEP,
    })
}

/// Pure gate for protected-root filesystem requests:
/// - Non-protected paths return `None` with zero syscalls.
/// - Protected paths return `Some(refusal)` whenever `auth.authorization_state != Granted`,
///   guaranteeing `code = "macos_tcc_authorization_required"`,
///   `delivery_state = "not_delivered"`, and `next_action = TCC_REAUTH_NEXT_STEP`.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn gate_protected_root_fs_request(
    is_macos: bool,
    op: &str,
    arguments: &Value,
    home: &Path,
    auth: &RuntimeTccAuthSnapshot,
) -> Option<Value> {
    if !is_macos {
        return None;
    }
    let target = fs_operation_target_path(op, arguments, home)?;
    #[cfg(any(target_os = "macos", test))]
    let is_protected = macos_permissions::is_protected_user_path_lexical_for_home(&target, home);
    #[cfg(not(any(target_os = "macos", test)))]
    let is_protected = false;
    if !is_protected {
        return None;
    }
    if auth.authorization_state == TccAuthorizationState::Granted && auth.ready {
        return None;
    }
    Some(protected_root_authorization_required_payload(
        op, &target, auth,
    ))
}

/// Runtime entrypoint called before any fs operation executes in `mcp.rs`.
///
/// Only evaluates TCC authorization when on macOS, not inside a broker child,
/// and the request's target path is lexically inside a macOS protected root.
pub(crate) fn check_protected_root_fs_request(op: &str, arguments: &Value) -> Option<Value> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (op, arguments);
        None
    }
    #[cfg(target_os = "macos")]
    {
        if crate::tcc_broker::is_broker_child_process() {
            return None;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let target = fs_operation_target_path(op, arguments, &home)?;
        if !macos_permissions::is_protected_user_path_lexical_for_home(&target, &home) {
            return None;
        }
        let config_dir = crate::paths::RuntimePaths::discover()
            .map(|paths| paths.config_dir)
            .unwrap_or_else(|_| home.join(".config").join("herdr-mcp"));
        let auth = collect_runtime_tcc_auth(&config_dir, true);
        gate_protected_root_fs_request(true, op, arguments, &home, &auth)
    }
}

/// Evaluate whether `update apply` or `update auto` must pause before switching
/// `runtime/current` to a staged candidate generation.
///
/// Rules (P1-3):
/// - If candidate identity differs and authorization would be lost (e.g. ad-hoc
///   `cdhash` change) -> `Pause` (unless explicit `--force`).
/// - If current or candidate identity is unverifiable OR current TCC
///   authorization probe is `unknown` -> `Pause` (fail closed; no silent switch).
/// - If `--force` is true -> `ProceedForced` (caller marks authorization required
///   so protected roots stay closed until `permissions verify` passes).
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", test)),
    allow(dead_code)
)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_tcc_update_gate(
    is_macos: bool,
    force: bool,
    is_auto: bool,
    current_auth: &RuntimeTccAuthSnapshot,
    candidate_identity: &RuntimeCodeIdentity,
    target_version: &str,
    target_tag: &str,
    manifest_override: Option<&str>,
    now_ms: u64,
) -> TccUpdateGateDecision {
    if !is_macos {
        return TccUpdateGateDecision::Proceed;
    }

    let transition = match current_auth.code_identity.as_ref() {
        Some(current) => compare_identities(current, candidate_identity),
        None => IdentityTransition::Unknown,
    };

    let pause_reason = match transition {
        IdentityTransition::AuthorizationLost => Some(identity_change_reason(
            current_auth.code_identity.as_ref(),
            candidate_identity,
            transition,
        )),
        IdentityTransition::Unknown => Some("runtime_code_identity_unverifiable".to_owned()),
        IdentityTransition::Preserved => match current_auth.authorization_state {
            TccAuthorizationState::Granted if current_auth.ready => None,
            TccAuthorizationState::Required => Some(
                current_auth
                    .reason
                    .clone()
                    .unwrap_or_else(|| "tcc_authorization_required".to_owned()),
            ),
            TccAuthorizationState::Unknown | TccAuthorizationState::Granted => Some(
                current_auth
                    .reason
                    .clone()
                    .unwrap_or_else(|| "tcc_authorization_probe_unknown".to_owned()),
            ),
        },
    };

    let Some(reason) = pause_reason else {
        return TccUpdateGateDecision::Proceed;
    };

    if force && !is_auto {
        return TccUpdateGateDecision::ProceedForced {
            reason,
            identity_transition: transition,
        };
    }

    let one_command_guidance = match manifest_override {
        Some(url) => format!("herdr-mcp update apply --manifest {url} --force"),
        None => "herdr-mcp update apply --force".to_owned(),
    };
    let next_action = format!("Run `{one_command_guidance}`, then {TCC_REAUTH_NEXT_STEP}");
    let code = if is_auto {
        AUTO_UPDATE_PAUSED_TCC_CODE
    } else {
        UPDATE_PAUSED_TCC_CODE
    };

    TccUpdateGateDecision::Pause(Box::new(TccUpdatePauseRecord {
        schema_version: UPDATE_PAUSE_SCHEMA_VERSION,
        paused: true,
        code: code.to_owned(),
        reason,
        target_version: target_version.to_owned(),
        target_tag: target_tag.to_owned(),
        current_identity: current_auth.code_identity.clone(),
        candidate_identity: Some(candidate_identity.clone()),
        authorization_state: current_auth.authorization_state,
        identity_transition: transition,
        one_command_guidance,
        next_action,
        recorded_at_ms: now_ms,
    }))
}

/// Format prominent human-readable guidance for `herdr-mcp permissions setup`.
/// Prints the target binary path, target code identity (signing mode, Team ID,
/// identifier, cdhash), numbered stages, and "click Allow once" prominently.
pub(crate) fn format_permissions_setup_guidance(
    target_path: &Path,
    identity: &RuntimeCodeIdentity,
) -> Vec<String> {
    let mut lines = vec![
        "=== macOS TCC Authorization Setup ===".to_owned(),
        "stage: 1/3 target identity".to_owned(),
        format!("target_path: {}", target_path.display()),
        format!(
            "target_identity: mode={} identifier={} team={} cdhash={}",
            identity.mode,
            identity.identifier.as_deref().unwrap_or("unknown"),
            identity.team.as_deref().unwrap_or("none"),
            identity.cdhash.as_deref().unwrap_or("none"),
        ),
        "stage: 2/3 action required".to_owned(),
        "ACTION REQUIRED: Click Allow once when macOS prompts (or enable Full Disk Access for the target binary above in Privacy & Security).".to_owned(),
    ];
    if identity.mode == "adhoc" {
        lines.push(
            "note: ad-hoc signing binds macOS TCC to this binary's cdhash; future updates with a new cdhash will ask you to click Allow once again.".to_owned(),
        );
    }
    lines.push("stage: 3/3 verify authorization".to_owned());
    lines.push(format!("next_step: {TCC_REAUTH_NEXT_STEP}"));
    lines
}

/// Concise `herdr-mcp status` TCC line: shows runtime authorization state
/// (`granted|required|unknown`), signing mode (+ Team ID if any), never
/// presents `unknown` as ready/OK, and includes actionable guidance when not
/// granted.
pub(crate) fn format_status_tcc_line(
    auth: &RuntimeTccAuthSnapshot,
    broker_summary: &str,
    language: Locale,
) -> String {
    let identity_part = auth
        .code_identity
        .as_ref()
        .map(RuntimeCodeIdentity::summary)
        .unwrap_or_else(|| "mode=unknown".to_owned());
    let state_part = match auth.authorization_state {
        TccAuthorizationState::Granted => "granted".to_owned(),
        TccAuthorizationState::Required => format!(
            "required · {} ({TCC_REAUTH_NEXT_STEP})",
            language.text("re-authorization needed", "需要重新授权", "再認証が必要",)
        ),
        TccAuthorizationState::Unknown => format!(
            "unknown (not ready) · {}",
            language.text(
                "run `herdr-mcp permissions verify`",
                "请运行 `herdr-mcp permissions verify`",
                "`herdr-mcp permissions verify` を実行してください",
            )
        ),
    };
    format!("{state_part} · {identity_part} · broker={broker_summary}")
}

/// Verbose `herdr-mcp status --verbose` TCC authorization line.
pub(crate) fn format_status_tcc_verbose_line(auth: &RuntimeTccAuthSnapshot) -> String {
    let identity_part = auth
        .code_identity
        .as_ref()
        .map(RuntimeCodeIdentity::summary)
        .unwrap_or_else(|| "mode=unknown".to_owned());
    let reason = auth.reason.as_deref().unwrap_or("none");
    let next = auth.next_action.as_deref().unwrap_or("none");
    format!(
        "state={} ready={} authorization_required={} probe={} {} reason={} next_action={}",
        auth.authorization_state.as_str(),
        auth.ready,
        auth.authorization_required,
        auth.probe,
        identity_part,
        reason,
        next,
    )
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::InstanceId;
    use crate::single_host::{SingleHostLiveProbes, SubsystemHealthState, collect_inventory_in};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}-{}",
            std::process::id(),
            unix_now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_adhoc_identity(cdhash: &str) -> RuntimeCodeIdentity {
        parse_codesign_output(
            &format!("designated => cdhash H\"{cdhash}\"\n"),
            &format!(
                "Identifier=herdr-mcp\nCDHash={cdhash}\nSignature=adhoc\nTeamIdentifier=not set\n"
            ),
        )
    }

    /// Main path (fakes only):
    /// 1. Granted ad-hoc identity v1 is ready and allows protected-root fs.
    /// 2. Candidate generation v2 has a different ad-hoc cdhash -> update apply
    ///    and auto-update pause before switching, persist pause into update
    ///    status, and print one-command guidance; never switch silently.
    /// 3. Explicit `--force` proceeds and marks authorization required;
    ///    protected-root fs requests fail with `macos_tcc_authorization_required`
    ///    and `delivery_state=not_delivered` + exact next step text.
    /// 4. `permissions setup` prints target identity + "Click Allow once"
    ///    prominently; after `permissions verify` passes for v2, protected roots
    ///    reopen and status/health/doctor single_host report `granted` + `ready=true`.
    #[test]
    fn user_tcc_reauth_main_path_pauses_update_gates_protected_fs_and_guides_setup() {
        let root = unique_temp_dir("herdr-p13-main");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();

        let id_v1 = fake_adhoc_identity("1111111111111111111111111111111111111111");
        let id_v2 = fake_adhoc_identity("2222222222222222222222222222222222222222");
        assert_eq!(id_v1.mode, "adhoc");
        assert_eq!(id_v1.team, None);
        assert_eq!(
            compare_identities(&id_v1, &id_v2),
            IdentityTransition::AuthorizationLost
        );

        let runtime_bin = active_runtime_binary_path(&config_dir);

        // Step 1: v1 is verified Granted -> ready=true, protected fs allowed.
        let auth_v1 = evaluate_runtime_tcc_auth(
            true,
            Some(&runtime_bin),
            Some(id_v1.clone()),
            Ok(false),
            Ok(None),
            true,
            1_700_000_000_000,
            || BoundedProbeOutcome::Granted,
        );
        assert_eq!(auth_v1.authorization_state, TccAuthorizationState::Granted);
        assert!(auth_v1.ready);
        assert!(!auth_v1.authorization_required);

        let protected_read = json!({
            "path": home.join("Documents/repo/README.md").to_string_lossy(),
        });
        assert!(
            gate_protected_root_fs_request(true, "fs_read", &protected_read, &home, &auth_v1)
                .is_none()
        );

        // Step 2: Candidate v2 has changed ad-hoc cdhash -> auto-update &
        // default `update apply` MUST pause before switching.
        let auto_decision = evaluate_tcc_update_gate(
            true,
            false,
            true,
            &auth_v1,
            &id_v2,
            "1.5.0",
            "v1.5.0",
            None,
            1_700_000_001_000,
        );
        let pause_record = match auto_decision {
            TccUpdateGateDecision::Pause(record) => record,
            other => panic!("expected auto-update pause, got {other:?}"),
        };
        assert!(pause_record.paused);
        assert_eq!(pause_record.code, AUTO_UPDATE_PAUSED_TCC_CODE);
        assert_eq!(pause_record.reason, "adhoc_cdhash_changed");
        assert_eq!(
            pause_record.identity_transition,
            IdentityTransition::AuthorizationLost
        );
        assert_eq!(
            pause_record.one_command_guidance,
            "herdr-mcp update apply --force"
        );
        assert!(pause_record.next_action.contains(TCC_REAUTH_NEXT_STEP));

        // Manual `update apply` without `--force` also pauses before switching.
        let apply_decision = evaluate_tcc_update_gate(
            true,
            false,
            false,
            &auth_v1,
            &id_v2,
            "1.5.0",
            "v1.5.0",
            None,
            1_700_000_001_500,
        );
        assert!(matches!(
            apply_decision,
            TccUpdateGateDecision::Pause(ref r)
                if r.code == UPDATE_PAUSED_TCC_CODE && r.reason == "adhoc_cdhash_changed"
        ));

        // Persist pause and verify `update status` JSON surfaces it cleanly.
        persist_tcc_update_pause(&config_dir, &pause_record).unwrap();
        let mut status_obj = Map::new();
        status_obj.insert("runtime_outcome".to_owned(), json!("none"));
        status_obj.insert("notices".to_owned(), json!([]));
        attach_tcc_update_pause_to_status(&mut status_obj, &config_dir);
        assert_eq!(status_obj["update_paused"], json!(true));
        assert_eq!(status_obj["tcc_update_pause"]["paused"], json!(true));
        assert_eq!(
            status_obj["tcc_update_pause"]["reason"],
            json!("adhoc_cdhash_changed")
        );
        assert_eq!(
            status_obj["next_action"],
            json!("herdr-mcp update apply --force")
        );
        assert_eq!(
            status_obj["notices"][0]["code"],
            json!("tcc_reauthorization_required")
        );

        // Step 3: Explicit `--force` proceeds (while `auto` with force=true
        // still pauses, proving auto-update can never switch silently).
        let forced = evaluate_tcc_update_gate(
            true,
            true,
            false,
            &auth_v1,
            &id_v2,
            "1.5.0",
            "v1.5.0",
            None,
            1_700_000_002_000,
        );
        assert!(matches!(
            forced,
            TccUpdateGateDecision::ProceedForced {
                identity_transition: IdentityTransition::AuthorizationLost,
                ..
            }
        ));
        let auto_cannot_force = evaluate_tcc_update_gate(
            true,
            true,
            true,
            &auth_v1,
            &id_v2,
            "1.5.0",
            "v1.5.0",
            None,
            1_700_000_002_100,
        );
        assert!(matches!(auto_cannot_force, TccUpdateGateDecision::Pause(_)));

        // After forced switch, v1's persisted grant is stale for v2 -> Required.
        persist_runtime_tcc_auth(
            &config_dir,
            &PersistedRuntimeTccAuth {
                schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
                authorization_state: TccAuthorizationState::Granted,
                code_identity: id_v1.clone(),
                probe: "ok".to_owned(),
                probed_at_ms: 1_700_000_000_000,
                reason: None,
            },
        )
        .unwrap();
        let persisted = read_persisted_runtime_tcc_auth(&config_dir);
        let auth_v2_before_verify = evaluate_runtime_tcc_auth(
            true,
            Some(&runtime_bin),
            Some(id_v2.clone()),
            Ok(false),
            persisted,
            true,
            1_700_000_003_000,
            || panic!("identity change must return Required before probing"),
        );
        assert_eq!(
            auth_v2_before_verify.authorization_state,
            TccAuthorizationState::Required
        );
        assert!(!auth_v2_before_verify.ready);
        assert!(auth_v2_before_verify.authorization_required);

        // Protected-root fs request is refused with stable code + not_delivered + next step.
        let refusal = gate_protected_root_fs_request(
            true,
            "fs_write",
            &protected_read,
            &home,
            &auth_v2_before_verify,
        )
        .expect("protected root must be refused before verify passes");
        assert_eq!(refusal["ok"], json!(false));
        assert_eq!(refusal["code"], json!(TCC_AUTHORIZATION_REQUIRED_CODE));
        assert_eq!(refusal["delivery_state"], json!("not_delivered"));
        assert_eq!(refusal["next_action"], json!(TCC_REAUTH_NEXT_STEP));

        // Non-protected paths stay unaffected.
        let ordinary_read = json!({
            "path": home.join("work/repo/README.md").to_string_lossy(),
        });
        assert!(
            gate_protected_root_fs_request(
                true,
                "fs_read",
                &ordinary_read,
                &home,
                &auth_v2_before_verify,
            )
            .is_none()
        );

        // Step 4: `permissions setup` prints target identity + "Click Allow once" prominently.
        let setup_lines = format_permissions_setup_guidance(&runtime_bin, &id_v2);
        let setup_text = setup_lines.join("\n");
        assert!(setup_text.contains(&runtime_bin.to_string_lossy().to_string()));
        assert!(setup_text.contains("mode=adhoc"));
        assert!(setup_text.contains("2222222222222222222222222222222222222222"));
        assert!(setup_text.contains("Click Allow once"));
        assert!(setup_text.contains(TCC_REAUTH_NEXT_STEP));

        // After `permissions verify` passes for v2, protected roots reopen and
        // status/health/doctor single-host report Granted + ready=true.
        persist_runtime_tcc_auth(
            &config_dir,
            &PersistedRuntimeTccAuth {
                schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
                authorization_state: TccAuthorizationState::Granted,
                code_identity: id_v2.clone(),
                probe: "ok".to_owned(),
                probed_at_ms: 1_700_000_004_000,
                reason: None,
            },
        )
        .unwrap();
        let auth_v2_after_verify = evaluate_runtime_tcc_auth(
            true,
            Some(&runtime_bin),
            Some(id_v2.clone()),
            Ok(false),
            read_persisted_runtime_tcc_auth(&config_dir),
            false,
            1_700_000_005_000,
            || BoundedProbeOutcome::Unknown("should not probe".to_owned()),
        );
        assert_eq!(
            auth_v2_after_verify.authorization_state,
            TccAuthorizationState::Granted
        );
        assert!(auth_v2_after_verify.ready);
        assert!(
            gate_protected_root_fs_request(
                true,
                "fs_read",
                &protected_read,
                &home,
                &auth_v2_after_verify,
            )
            .is_none()
        );
        let health_json = auth_v2_after_verify.as_health_json();
        assert_eq!(health_json["authorization_state"], json!("granted"));
        assert_eq!(health_json["ready"], json!(true));
        let status_line = format_status_tcc_line(&auth_v2_after_verify, "OK", Locale::En);
        assert!(status_line.contains("granted"));
        assert!(status_line.contains("mode=adhoc"));

        clear_tcc_update_pause(&config_dir);
        assert!(persisted_tcc_update_pause(&config_dir).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    /// Failure path (fakes only):
    /// When the bounded TCC probe returns `Unknown` (or identity is unverifiable):
    /// - `authorization_state == Unknown` and `ready == false` (`unknown` is
    ///   NEVER shown as ready in status, health, or doctor `single_host`).
    /// - Protected-root fs requests fail closed with
    ///   `macos_tcc_authorization_required` and `delivery_state=not_delivered`.
    /// - `update apply` and `update auto` refuse to switch (pause + guidance).
    #[test]
    fn user_tcc_probe_unknown_stays_not_ready_blocks_protected_fs_and_refuses_update_switch() {
        let root = unique_temp_dir("herdr-p13-unknown");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();

        let runtime_bin = active_runtime_binary_path(&config_dir);
        let dev_id = parse_codesign_output(
            "designated => identifier \"dev.herdr.mcp\" and anchor apple generic\n",
            "Identifier=dev.herdr.mcp\nTeamIdentifier=TEAM123456\nCDHash=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        );
        assert_eq!(dev_id.mode, "developer-id");
        assert_eq!(dev_id.team.as_deref(), Some("TEAM123456"));

        let auth_unknown = evaluate_runtime_tcc_auth(
            true,
            Some(&runtime_bin),
            Some(dev_id.clone()),
            Ok(false),
            Ok(None),
            true,
            1_700_000_010_000,
            || BoundedProbeOutcome::Unknown("probe_spawn_failed: EAGAIN".to_owned()),
        );
        assert_eq!(
            auth_unknown.authorization_state,
            TccAuthorizationState::Unknown
        );
        assert!(
            !auth_unknown.ready,
            "unknown must never be reported as ready"
        );
        assert!(!auth_unknown.authorization_required);

        // Health JSON never marks unknown as ready.
        let health_json = auth_unknown.as_health_json();
        assert_eq!(health_json["authorization_state"], json!("unknown"));
        assert_eq!(health_json["ready"], json!(false));
        assert_eq!(health_json["code_identity"]["mode"], json!("developer-id"));
        assert_eq!(health_json["code_identity"]["team"], json!("TEAM123456"));

        // `status` never displays unknown as OK/ready.
        let status_line = format_status_tcc_line(&auth_unknown, "OK", Locale::En);
        assert!(status_line.contains("unknown (not ready)"));
        assert!(status_line.contains("team=TEAM123456"));
        assert!(!status_line.starts_with("OK"));

        // `doctor --json` single_host section keeps tcc unknown and subsystem not ready.
        let probes = SingleHostLiveProbes {
            runtime_tcc_auth: Some(&auth_unknown),
            ..SingleHostLiveProbes::default()
        };
        let single_host = collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            None,
            &probes,
        );
        assert_eq!(
            single_host.tcc.authorization_state,
            TccAuthorizationState::Unknown
        );
        assert!(!single_host.tcc.ready);
        assert_eq!(
            single_host.subsystems.tcc.state,
            SubsystemHealthState::Unknown
        );
        assert_ne!(
            single_host.subsystems.tcc.state,
            SubsystemHealthState::Ready
        );

        // Protected-root fs request fails closed when state is Unknown.
        let protected_patch = json!({
            "root": home.join("Documents/project").to_string_lossy(),
        });
        let refusal = gate_protected_root_fs_request(
            true,
            "fs_patch",
            &protected_patch,
            &home,
            &auth_unknown,
        )
        .expect("unknown authorization must refuse protected-root fs");
        assert_eq!(refusal["code"], json!(TCC_AUTHORIZATION_REQUIRED_CODE));
        assert_eq!(refusal["delivery_state"], json!("not_delivered"));
        assert_eq!(refusal["authorization_state"], json!("unknown"));
        assert_eq!(refusal["next_action"], json!(TCC_REAUTH_NEXT_STEP));

        // Update gate MUST NOT switch when current probe is Unknown (even if
        // candidate has the same Developer ID identity).
        let decision_unknown_probe = evaluate_tcc_update_gate(
            true,
            false,
            true,
            &auth_unknown,
            &dev_id,
            "1.5.1",
            "v1.5.1",
            None,
            1_700_000_011_000,
        );
        assert!(matches!(
            decision_unknown_probe,
            TccUpdateGateDecision::Pause(ref r)
                if r.paused
                    && r.authorization_state == TccAuthorizationState::Unknown
                    && r.one_command_guidance == "herdr-mcp update apply --force"
        ));

        // Update gate MUST NOT switch when candidate identity is unverifiable.
        let unverifiable = RuntimeCodeIdentity::unverifiable();
        let auth_granted = evaluate_runtime_tcc_auth(
            true,
            Some(&runtime_bin),
            Some(dev_id),
            Ok(false),
            Ok(None),
            true,
            1_700_000_012_000,
            || BoundedProbeOutcome::Granted,
        );
        let decision_unverifiable = evaluate_tcc_update_gate(
            true,
            false,
            false,
            &auth_granted,
            &unverifiable,
            "1.5.1",
            "v1.5.1",
            None,
            1_700_000_012_500,
        );
        assert!(matches!(
            decision_unverifiable,
            TccUpdateGateDecision::Pause(ref r)
                if r.paused
                    && r.identity_transition == IdentityTransition::Unknown
                    && r.reason == "runtime_code_identity_unverifiable"
        ));

        let _ = fs::remove_dir_all(&root);
    }
}
