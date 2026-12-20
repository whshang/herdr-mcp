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
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Stable error code returned for protected-root filesystem requests when
/// macOS TCC authorization is not `granted`.
pub(crate) const TCC_AUTHORIZATION_REQUIRED_CODE: &str = "macos_tcc_authorization_required";

/// Stable error code returned for protected-root execution requests when
/// macOS TCC authorization is not `granted`.
pub(crate) const PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE: &str =
    "protected_root_authorization_required";

/// Stable operator guidance sequence for macOS TCC re-authorization.
pub(crate) const TCC_REAUTH_NEXT_STEP: &str =
    "herdr-mcp permissions grant → enable Full Disk Access → herdr-mcp permissions verify";

/// Guidance for granting Full Disk Access to the managed host bundle.
#[cfg(target_os = "macos")]
pub(crate) const FIRST_APP_GRANT_REQUIRED: &str =
    "authorization_required: run herdr-mcp permissions grant on the target Mac, then retry";

pub(crate) const TCC_GRANT_NEXT_STEP: &str =
    "Run herdr-mcp permissions grant on the target Mac, then retry.";

/// Guidance when a different certificate with the same bundle ID destroyed the grant.
pub(crate) const TCC_READD_NEXT_STEP: &str = "Authorization was lost because a different signing certificate used the same bundle ID. Re-add Herdr MCP.app in System Settings -> Privacy & Security -> Full Disk Access, then run `herdr-mcp permissions grant`.";

/// Short TTL for caching a verified host-side FDA probe before re-verifying on protected exec.
pub(crate) const HOST_TCC_PROBE_TTL_MS: u64 = 5_000;

/// LaunchServices-registered application bundle name for the managed host.
pub(crate) const MANAGED_HOST_APP_NAME: &str = "Herdr MCP.app";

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

    /// Identity a `codesign` probe produced no usable signature for. Reported when the
    /// probe fails and, without any probe at all, when the signing target cannot be
    /// resolved. Consumers treat it as unverifiable ([`is_unverifiable_mode`]).
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) fn unsigned_or_unverifiable() -> Self {
        Self {
            mode: "unsigned-or-unverifiable".to_owned(),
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

fn default_tcc_scope() -> String {
    if cfg!(target_os = "macos") {
        "protected_roots".to_owned()
    } else {
        "not_applicable".to_owned()
    }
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
    #[serde(default = "default_tcc_scope")]
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_boot_id: Option<String>,
    pub code_identity: Option<RuntimeCodeIdentity>,
    pub probe: String,
    pub probed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl RuntimeTccAuthSnapshot {
    pub(crate) fn as_health_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "authorization_state": "unknown",
                "ready": false,
                "authorization_required": false,
                "scope": "unknown",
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

// Counts code-identity inspections on the current thread, so a test can prove a host
// controller forked no `codesign` during construction and first use without watching a
// process-global side effect (child-process registry lock) that any concurrently running
// test can also produce. Thread-local on purpose: the count must never observe inspections
// performed by another test. Counted before the cache lookup so even a cached or
// result-discarding inspection is visible.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    static IDENTITY_INSPECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, target_os = "macos"))]
fn identity_inspection_count() -> usize {
    IDENTITY_INSPECTIONS.with(std::cell::Cell::get)
}

#[cfg(target_os = "macos")]
fn inspect_runtime_code_identity_macos(path: &Path) -> RuntimeCodeIdentity {
    use crate::child_process;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::thread;

    #[cfg(test)]
    IDENTITY_INSPECTIONS.with(|count| count.set(count.get() + 1));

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
        return RuntimeCodeIdentity::unsigned_or_unverifiable();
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

/// Resolve the TCC signing target at construction time, plus any identity that is
/// already known at construction.
///
/// `runtime/current` is a mutable pointer that update/recovery can switch while this
/// host process runs, so identity is resolved later, on first use, only when `resolve`
/// proved the target is a concrete generation (canonicalization removes every symlink
/// component). A concrete generation path is immutable for this host process.
///
/// When resolution fails the target may still be that mutable pointer, and the
/// constructor runs before the bridge precheck that can refuse this process. Identity
/// is then neither inspected here (that would fork `codesign` and populate the child
/// process registry before the precheck) nor deferred (a later inspection would follow
/// the pointer and bind this host to another generation): it is reported as
/// [`RuntimeCodeIdentity::unsigned_or_unverifiable`] (identity comparison treats it as
/// unknown, so update gates fail closed; the FDA probe itself still runs), and the
/// unresolved path is kept for reporting only.
fn resolve_host_identity_target(
    is_macos: bool,
    candidate: Option<PathBuf>,
    resolve: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
) -> (Option<PathBuf>, Option<RuntimeCodeIdentity>) {
    let Some(path) = candidate else {
        return (None, None);
    };
    match resolve(&path) {
        Ok(resolved) => {
            // Non-macOS TCC never forks a probe and reports a constant `not-applicable`
            // identity, so resolving it here keeps `code_identity` non-null.
            let eager = if is_macos {
                None
            } else {
                Some(inspect_runtime_code_identity(&resolved))
            };
            (Some(resolved), eager)
        }
        Err(_) => {
            let identity = if is_macos {
                RuntimeCodeIdentity::unsigned_or_unverifiable()
            } else {
                inspect_runtime_code_identity(&path)
            };
            (Some(path), Some(identity))
        }
    }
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
            let stepping_stone_required = object.get("next_action").and_then(Value::as_str)
                == Some(crate::updater::STOCK_1_4_1_STEPPING_STONE_NEXT_ACTION);
            if !runtime_in_progress && !stepping_stone_required {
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

/// Canonical LaunchServices-registered application bundle path for the managed host.
pub(crate) fn managed_host_bundle_path(home: &Path) -> PathBuf {
    home.join("Applications").join(MANAGED_HOST_APP_NAME)
}

/// Validate that a managed host `.app` bundle lives in a LaunchServices-registered
/// Applications directory (never under `/tmp`, `/private/tmp`, `/var/folders`, or `temp_dir`).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn validate_launchservices_bundle_location(
    bundle_path: &Path,
    home: &Path,
) -> Result<(), String> {
    if bundle_path.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return Err(format!(
            "managed host bundle must end with .app: {}",
            bundle_path.display()
        ));
    }
    let temp_dir = std::env::temp_dir();
    let canonical_temp = std::fs::canonicalize(&temp_dir).ok();
    for forbidden in [
        Path::new("/tmp"),
        Path::new("/private/tmp"),
        Path::new("/var/folders"),
        Path::new("/private/var/folders"),
        temp_dir.as_path(),
    ] {
        if bundle_path.starts_with(forbidden) {
            return Err(format!(
                "bundle path {} is inside a temporary location not registered by LaunchServices",
                bundle_path.display()
            ));
        }
    }
    if let Some(canonical_temp) = canonical_temp.as_deref()
        && bundle_path.starts_with(canonical_temp)
    {
        return Err(format!(
            "bundle path {} is inside a temporary location not registered by LaunchServices",
            bundle_path.display()
        ));
    }
    let user_apps = home.join("Applications");
    let system_apps = Path::new("/Applications");
    let Some(parent) = bundle_path.parent() else {
        return Err(format!(
            "bundle path {} has no parent directory",
            bundle_path.display()
        ));
    };
    if parent != user_apps && parent != system_apps {
        return Err(format!(
            "bundle path {} must live directly under {} or {}",
            bundle_path.display(),
            user_apps.display(),
            system_apps.display()
        ));
    }
    Ok(())
}

/// Whether `current` represents a different signing certificate under the same
/// bundle identifier as `previous`, which macOS TCC treats as destroying the
/// existing grant (requiring explicit removal/re-addition in Full Disk Access).
pub(crate) fn is_foreign_signer_same_bundle_id(
    previous: &RuntimeCodeIdentity,
    current: &RuntimeCodeIdentity,
) -> bool {
    compare_identities(previous, current) == IdentityTransition::AuthorizationLost
        && previous.identifier.is_some()
        && previous.identifier == current.identifier
        && !(previous.mode == "adhoc" && current.mode == "adhoc")
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot(
    is_macos: bool,
    authorization_state: TccAuthorizationState,
    target_path: Option<String>,
    bundle_path: Option<String>,
    bundle_id: Option<String>,
    host_pid: Option<u32>,
    host_boot_id: Option<String>,
    code_identity: Option<RuntimeCodeIdentity>,
    probe: String,
    probed_at_ms: Option<u64>,
    reason: Option<String>,
    next_action: Option<String>,
) -> RuntimeTccAuthSnapshot {
    let ready = authorization_state == TccAuthorizationState::Granted;
    let authorization_required = authorization_state.requires_authorization();
    let scope = if is_macos {
        "protected_roots".to_owned()
    } else {
        "not_applicable".to_owned()
    };
    let next_step = next_action.clone();
    RuntimeTccAuthSnapshot {
        authorization_state,
        ready,
        authorization_required,
        scope,
        target_path,
        bundle_path,
        bundle_id,
        host_pid,
        host_boot_id,
        code_identity,
        probe,
        probed_at_ms,
        reason,
        next_action,
        next_step,
    }
}

/// Pure, injectable evaluator for the runtime TCC authorization snapshot.
///
/// Guarantees:
/// - `unknown` NEVER produces `ready = true`.
/// - When `marker_required` is `Ok(true)`, returns `Required` without invoking
///   `probe_fn`.
/// - When a persisted record belongs to a *different* code identity
///   (`AuthorizationLost`), returns `AuthorizationLost` (same bundle ID with
///   different certificate) or `Required` (previous grant is invalidated)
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
    let bundle_id = is_macos.then(|| crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned());
    if !is_macos {
        return build_snapshot(
            false,
            TccAuthorizationState::NotApplicable,
            target_display,
            None,
            None,
            None,
            None,
            current_identity,
            "not_applicable".to_owned(),
            None,
            Some(format!("tcc_not_applicable_on_{}", std::env::consts::OS)),
            None,
        );
    }

    let Some(identity) = current_identity else {
        return build_snapshot(
            true,
            TccAuthorizationState::Unknown,
            target_display,
            None,
            bundle_id,
            None,
            None,
            None,
            "skipped_binary_missing".to_owned(),
            None,
            Some("runtime_binary_missing".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        );
    };

    if is_unverifiable_mode(&identity.mode) {
        return build_snapshot(
            true,
            TccAuthorizationState::Unknown,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "skipped_identity_unverifiable".to_owned(),
            Some(now_ms),
            Some("runtime_code_identity_unverifiable".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        );
    }

    match marker_required {
        Ok(true) => {
            return build_snapshot(
                true,
                TccAuthorizationState::Required,
                target_display,
                None,
                bundle_id,
                None,
                None,
                Some(identity),
                "skipped_authorization_pending".to_owned(),
                Some(now_ms),
                Some("authorization_required_marker_present".to_owned()),
                Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            );
        }
        Err(error) => {
            return build_snapshot(
                true,
                TccAuthorizationState::Unknown,
                target_display,
                None,
                bundle_id,
                None,
                None,
                Some(identity),
                "error".to_owned(),
                Some(now_ms),
                Some(format!("authorization_marker_unreadable: {error}")),
                Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            );
        }
        Ok(false) => {}
    }

    let persisted_record = match persisted {
        Ok(record) => record,
        Err(error) => {
            return build_snapshot(
                true,
                TccAuthorizationState::Unknown,
                target_display,
                None,
                bundle_id,
                None,
                None,
                Some(identity),
                "error".to_owned(),
                Some(now_ms),
                Some(format!("persisted_tcc_auth_unreadable: {error}")),
                Some(TCC_REAUTH_NEXT_STEP.to_owned()),
            );
        }
    };

    if let Some(record) = persisted_record.as_ref() {
        match compare_identities(&record.code_identity, &identity) {
            IdentityTransition::AuthorizationLost => {
                if is_foreign_signer_same_bundle_id(&record.code_identity, &identity) {
                    return build_snapshot(
                        true,
                        TccAuthorizationState::AuthorizationLost,
                        target_display,
                        None,
                        bundle_id,
                        None,
                        None,
                        Some(identity),
                        "foreign_signer".to_owned(),
                        Some(record.probed_at_ms),
                        Some("foreign_signer_destroyed_grant".to_owned()),
                        Some(TCC_READD_NEXT_STEP.to_owned()),
                    );
                }
                let reason = identity_change_reason(
                    Some(&record.code_identity),
                    &identity,
                    IdentityTransition::AuthorizationLost,
                );
                return build_snapshot(
                    true,
                    TccAuthorizationState::Required,
                    target_display,
                    None,
                    bundle_id,
                    None,
                    None,
                    Some(identity),
                    "identity_changed".to_owned(),
                    Some(record.probed_at_ms),
                    Some(reason),
                    Some(TCC_REAUTH_NEXT_STEP.to_owned()),
                );
            }
            IdentityTransition::Unknown => {
                return build_snapshot(
                    true,
                    TccAuthorizationState::Unknown,
                    target_display,
                    None,
                    bundle_id,
                    None,
                    None,
                    Some(identity),
                    "identity_unverifiable".to_owned(),
                    Some(record.probed_at_ms),
                    Some("runtime_code_identity_unverifiable".to_owned()),
                    Some(TCC_REAUTH_NEXT_STEP.to_owned()),
                );
            }
            IdentityTransition::Preserved => {
                if !allow_live_probe {
                    let ready = record.authorization_state == TccAuthorizationState::Granted;
                    let next = if ready {
                        None
                    } else if record.authorization_state == TccAuthorizationState::AuthorizationLost
                    {
                        Some(TCC_READD_NEXT_STEP.to_owned())
                    } else {
                        Some(TCC_REAUTH_NEXT_STEP.to_owned())
                    };
                    return build_snapshot(
                        true,
                        record.authorization_state,
                        target_display,
                        None,
                        bundle_id,
                        None,
                        None,
                        Some(identity),
                        record.probe.clone(),
                        Some(record.probed_at_ms),
                        record.reason.clone(),
                        next,
                    );
                }
                // Even if live probe is allowed, an explicitly persisted
                // `Required` or `AuthorizationLost` verdict stays non-ready
                // until explicit verification passes (no silent re-probing).
                if matches!(
                    record.authorization_state,
                    TccAuthorizationState::Required | TccAuthorizationState::AuthorizationLost
                ) {
                    let next =
                        if record.authorization_state == TccAuthorizationState::AuthorizationLost {
                            TCC_READD_NEXT_STEP.to_owned()
                        } else {
                            TCC_REAUTH_NEXT_STEP.to_owned()
                        };
                    return build_snapshot(
                        true,
                        record.authorization_state,
                        target_display,
                        None,
                        bundle_id,
                        None,
                        None,
                        Some(identity),
                        record.probe.clone(),
                        Some(record.probed_at_ms),
                        record
                            .reason
                            .clone()
                            .or_else(|| Some("tcc_authorization_required".to_owned())),
                        Some(next),
                    );
                }
            }
        }
    }

    if !allow_live_probe {
        return build_snapshot(
            true,
            TccAuthorizationState::Unknown,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "not_probed".to_owned(),
            None,
            Some("tcc_probe_not_run".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        );
    }

    match probe_fn() {
        BoundedProbeOutcome::Granted => build_snapshot(
            true,
            TccAuthorizationState::Granted,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "ok".to_owned(),
            Some(now_ms),
            None,
            None,
        ),
        BoundedProbeOutcome::NotPresent => build_snapshot(
            true,
            TccAuthorizationState::Unknown,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "probe_target_absent".to_owned(),
            Some(now_ms),
            Some("tcc_probe_target_absent".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        ),
        BoundedProbeOutcome::Denied => build_snapshot(
            true,
            TccAuthorizationState::Required,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "denied".to_owned(),
            Some(now_ms),
            Some("tcc_permission_denied".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        ),
        BoundedProbeOutcome::TimedOut => build_snapshot(
            true,
            TccAuthorizationState::Required,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "timeout".to_owned(),
            Some(now_ms),
            Some("tcc_probe_timed_out_prompt_pending".to_owned()),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        ),
        BoundedProbeOutcome::Unknown(detail) => build_snapshot(
            true,
            TccAuthorizationState::Unknown,
            target_display,
            None,
            bundle_id,
            None,
            None,
            Some(identity),
            "unknown".to_owned(),
            Some(now_ms),
            Some(detail),
            Some(TCC_REAUTH_NEXT_STEP.to_owned()),
        ),
        BoundedProbeOutcome::NotApplicable => build_snapshot(
            false,
            TccAuthorizationState::NotApplicable,
            target_display,
            None,
            None,
            None,
            None,
            Some(identity),
            "not_applicable".to_owned(),
            Some(now_ms),
            Some("tcc_not_applicable".to_owned()),
            None,
        ),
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
        "fs_grep" | "fs_patch" | "git" => "root",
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
        let controller = active_host_tcc();
        if op == "git" && controller.is_none() {
            return None;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let target = fs_operation_target_path(op, arguments, &home)?;
        if !macos_permissions::is_protected_user_path_lexical_for_home(&target, &home) {
            return None;
        }
        let auth = if let Some(controller) = controller {
            controller.verify_for_protected_exec()
        } else {
            let config_dir = crate::paths::RuntimePaths::discover()
                .map(|paths| paths.config_dir)
                .unwrap_or_else(|_| home.join(".config").join("herdr-mcp"));
            collect_runtime_tcc_auth(&config_dir, true)
        };
        gate_protected_root_fs_request(true, op, arguments, &home, &auth)
    }
}

/// Single-host Core pre-snapshot gate for fs and git requests.
///
/// Only runs on macOS when an active `HostTccController` is registered (never
/// in a broker child, legacy broker route, or no-controller direct route).
/// Ordinary paths outside protected folders return `None` with zero probes.
pub(crate) fn check_protected_root_single_host_fs_git_request(
    op: &str,
    arguments: &Value,
) -> Option<Value> {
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
        let controller = active_host_tcc()?;
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let target = fs_operation_target_path(op, arguments, &home)?;
        if !macos_permissions::is_protected_user_path_lexical_for_home(&target, &home) {
            return None;
        }
        let auth = controller.verify_for_protected_exec();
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
            TccAuthorizationState::Required
            | TccAuthorizationState::PendingVerification
            | TccAuthorizationState::AuthorizationLost => Some(
                current_auth
                    .reason
                    .clone()
                    .unwrap_or_else(|| "tcc_authorization_required".to_owned()),
            ),
            TccAuthorizationState::Unknown
            | TccAuthorizationState::NotApplicable
            | TccAuthorizationState::Granted => Some(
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
            "required · {} ({TCC_GRANT_NEXT_STEP})",
            language.text("re-authorization needed", "需要重新授权", "再認証が必要",)
        ),
        TccAuthorizationState::PendingVerification => format!(
            "pending_verification · {} ({TCC_GRANT_NEXT_STEP})",
            language.text(
                "waiting for Full Disk Access",
                "等待完全磁盘访问权限验证",
                "フルディスクアクセス確認待ち"
            )
        ),
        TccAuthorizationState::AuthorizationLost => format!(
            "authorization_lost · {} ({TCC_READD_NEXT_STEP})",
            language.text(
                "re-add app in Full Disk Access",
                "请在完全磁盘访问权限中重新添加应用",
                "フルディスクアクセスで再追加が必要"
            )
        ),
        TccAuthorizationState::Unknown => format!(
            "unknown (not ready) · {}",
            language.text(
                "run `herdr-mcp permissions status`",
                "请运行 `herdr-mcp permissions status`",
                "`herdr-mcp permissions status` を実行してください",
            )
        ),
        TccAuthorizationState::NotApplicable => "not_applicable".to_owned(),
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

#[derive(Debug, Clone)]
struct HostTccInner {
    snapshot: RuntimeTccAuthSnapshot,
    last_probe_ms: Option<u64>,
    had_granted: bool,
    pending_grant: bool,
    // probe_lock allows only one verification to be invalidated at a time.
    probe_invalidated: bool,
}

#[cfg(any(target_os = "macos", test))]
static HOST_FDA_PROBE_SLOT: macos_permissions::ProbeSlot = macos_permissions::ProbeSlot::new();

#[cfg(any(target_os = "macos", test))]
const HOST_FDA_PROBE_THREAD_NAME: &str = "herdr-host-tcc-probe";

#[cfg(any(target_os = "macos", test))]
fn map_fda_probe_result(
    result: macos_permissions::ExclusiveProbeResult<BoundedProbeOutcome>,
) -> BoundedProbeOutcome {
    match result {
        macos_permissions::ExclusiveProbeResult::Completed(outcome) => outcome,
        macos_permissions::ExclusiveProbeResult::TimedOut => BoundedProbeOutcome::TimedOut,
        macos_permissions::ExclusiveProbeResult::SpawnFailed(error) => {
            BoundedProbeOutcome::Unknown(format!("probe_spawn_failed: {error}"))
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn run_host_fda_probe_in_slot(
    slot: &'static macos_permissions::ProbeSlot,
    budget: std::time::Duration,
    probe: impl FnOnce() -> BoundedProbeOutcome + Send + 'static,
) -> BoundedProbeOutcome {
    map_fda_probe_result(macos_permissions::run_exclusive_probe_bounded_named(
        slot,
        HOST_FDA_PROBE_THREAD_NAME,
        budget,
        probe,
    ))
}

/// Host-owned TCC state machine and bounded FDA probe controller.
///
/// Guarantees:
/// - Host starts with `Unknown` (macOS) or `NotApplicable` (non-macOS), never
///   pre-populating `ready = true` from a previous PID.
/// - Same-certificate re-sign across generations preserves readiness iff the
///   host's own bounded probe still passes.
/// - Revocation closes protected roots immediately on the next probe.
/// - A foreign signer using the same bundle ID flips immediately to
///   `AuthorizationLost` and never stays `ready`.
pub(crate) struct HostTccController {
    is_macos: bool,
    config_dir: PathBuf,
    target_path: Option<PathBuf>,
    bundle_path: Option<PathBuf>,
    bundle_id: String,
    host_pid: u32,
    host_boot_id: String,
    current_identity: OnceLock<Option<RuntimeCodeIdentity>>,
    ttl_ms: u64,
    probe_fn: Arc<dyn Fn() -> BoundedProbeOutcome + Send + Sync>,
    now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    #[cfg(any(target_os = "macos", test))]
    probe_slot: &'static macos_permissions::ProbeSlot,
    #[cfg(test)]
    probe_budget_override: Option<Arc<dyn Fn() -> std::time::Duration + Send + Sync>>,
    #[cfg(test)]
    before_probe_lock: Option<Arc<dyn Fn() + Send + Sync>>,
    probe_lock: Mutex<()>,
    state: Mutex<HostTccInner>,
}

impl std::fmt::Debug for HostTccController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostTccController")
            .field("is_macos", &self.is_macos)
            .field("config_dir", &self.config_dir)
            .field("host_pid", &self.host_pid)
            .field("host_boot_id", &self.host_boot_id)
            .field("ttl_ms", &self.ttl_ms)
            .finish()
    }
}

impl HostTccController {
    pub(crate) fn new_for_host(paths: &crate::paths::RuntimePaths, host_generation: &str) -> Self {
        Self::new_for_host_in(&paths.config_dir, host_generation)
    }

    /// [`Self::new_for_host`] against an explicit config dir, so a test exercises the real
    /// construction path without redirecting the process-global `HERDR_MCP_CONFIG_DIR`.
    fn new_for_host_in(config_dir: &Path, host_generation: &str) -> Self {
        Self::new_for_host_in_with_resolver(config_dir, host_generation, |path| {
            std::fs::canonicalize(path)
        })
    }

    /// [`Self::new_for_host_in`] with an injectable path resolver, so tests can drive the
    /// resolution-failure branch that reports an unverifiable identity.
    fn new_for_host_in_with_resolver(
        config_dir: &Path,
        host_generation: &str,
        resolve: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    ) -> Self {
        let is_macos = cfg!(target_os = "macos");
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let bundle_path = home.as_deref().map(managed_host_bundle_path);
        let active_bin = active_runtime_binary_path(config_dir);
        let candidate = if active_bin.is_file() {
            Some(active_bin)
        } else {
            std::env::current_exe().ok()
        };
        // Pin the signing target to the concrete generation now, without spawning
        // anything: `runtime/current` is a mutable pointer that update/recovery can
        // switch while this host is running, and the lazily inspected identity must
        // stay bound to the generation this host process actually runs. If pinning
        // fails the identity is unverifiable instead, so nothing at construction (or
        // later) can inspect that mutable pointer, bind to another generation, or fork
        // `codesign` before the bridge precheck has run. Non-macOS reports the eager
        // constant `not-applicable` identity rather than `null`.
        let (target_path, eager_identity) =
            resolve_host_identity_target(is_macos, candidate, resolve);
        let lazy_identity = is_macos && target_path.is_some() && eager_identity.is_none();
        let host_pid = std::process::id();
        let host_boot_id = format!("{host_generation}-pid-{host_pid}-{}", unix_now_ms());
        let probe_home = home.clone();
        let probe_fn: Arc<dyn Fn() -> BoundedProbeOutcome + Send + Sync> = Arc::new(move || {
            #[cfg(target_os = "macos")]
            {
                // Same order as the pre-single-slot probe: an unusable HOME is reported
                // before the dry-run switch, so dry-run mode never masks it.
                let Some(home) = probe_home.as_deref() else {
                    return BoundedProbeOutcome::Unknown("home_unavailable".to_owned());
                };
                if std::env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_some() {
                    return BoundedProbeOutcome::Unknown("permissions_dry_run".to_owned());
                }
                probe_fda_directories_sync(home)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = &probe_home;
                BoundedProbeOutcome::NotApplicable
            }
        });
        let mut controller = Self::with_injected(
            is_macos,
            config_dir.to_path_buf(),
            target_path,
            bundle_path,
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            host_pid,
            host_boot_id,
            eager_identity,
            HOST_TCC_PROBE_TTL_MS,
            probe_fn,
            Arc::new(unix_now_ms),
        );
        // Only a proven pinned target resolves identity lazily, so only then may the
        // cell be cleared for a first-use inspection of that pinned path.
        if lazy_identity {
            controller.current_identity = OnceLock::new();
        }
        controller
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_injected(
        is_macos: bool,
        config_dir: PathBuf,
        target_path: Option<PathBuf>,
        bundle_path: Option<PathBuf>,
        bundle_id: String,
        host_pid: u32,
        host_boot_id: String,
        current_identity: Option<RuntimeCodeIdentity>,
        ttl_ms: u64,
        probe_fn: Arc<dyn Fn() -> BoundedProbeOutcome + Send + Sync>,
        now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let initial_snapshot = if !is_macos {
            build_snapshot(
                false,
                TccAuthorizationState::NotApplicable,
                target_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                None,
                None,
                Some(host_pid),
                Some(host_boot_id.clone()),
                current_identity.clone(),
                "not_applicable".to_owned(),
                None,
                Some(format!("tcc_not_applicable_on_{}", std::env::consts::OS)),
                None,
            )
        } else {
            build_snapshot(
                true,
                TccAuthorizationState::Unknown,
                target_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                bundle_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                Some(bundle_id.clone()),
                Some(host_pid),
                Some(host_boot_id.clone()),
                current_identity.clone(),
                "host_starting".to_owned(),
                None,
                Some("host_tcc_probe_pending".to_owned()),
                Some(TCC_GRANT_NEXT_STEP.to_owned()),
            )
        };
        let identity_cell = OnceLock::new();
        let _ = identity_cell.set(current_identity.clone());
        Self {
            is_macos,
            config_dir,
            target_path,
            bundle_path,
            bundle_id,
            host_pid,
            host_boot_id,
            current_identity: identity_cell,
            ttl_ms,
            probe_fn,
            now_fn,
            #[cfg(any(target_os = "macos", test))]
            probe_slot: &HOST_FDA_PROBE_SLOT,
            #[cfg(test)]
            probe_budget_override: None,
            #[cfg(test)]
            before_probe_lock: None,
            probe_lock: Mutex::new(()),
            state: Mutex::new(HostTccInner {
                snapshot: initial_snapshot,
                last_probe_ms: None,
                had_granted: false,
                pending_grant: false,
                probe_invalidated: false,
            }),
        }
    }

    #[cfg(test)]
    fn with_probe_slot(mut self, slot: &'static macos_permissions::ProbeSlot) -> Self {
        self.probe_slot = slot;
        self
    }

    #[cfg(test)]
    fn with_probe_budget(
        mut self,
        budget_fn: Arc<dyn Fn() -> std::time::Duration + Send + Sync>,
    ) -> Self {
        self.probe_budget_override = Some(budget_fn);
        self
    }

    #[cfg(test)]
    fn with_before_probe_lock(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.before_probe_lock = Some(hook);
        self
    }

    #[cfg(any(target_os = "macos", test))]
    fn probe_budget(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(budget_fn) = self.probe_budget_override.as_ref() {
            return budget_fn();
        }
        macos_permissions::PROBE_TIMEOUT
    }

    fn run_bounded_probe(&self) -> BoundedProbeOutcome {
        #[cfg(any(target_os = "macos", test))]
        {
            let probe_fn = self.probe_fn.clone();
            run_host_fda_probe_in_slot(self.probe_slot, self.probe_budget(), move || probe_fn())
        }
        #[cfg(not(any(target_os = "macos", test)))]
        {
            (self.probe_fn)()
        }
    }

    fn is_fresh_granted(inner: &HostTccInner, now: u64, ttl_ms: u64) -> bool {
        inner.snapshot.authorization_state == TccAuthorizationState::Granted
            && inner.snapshot.ready
            && inner
                .last_probe_ms
                .is_some_and(|t| now.saturating_sub(t) < ttl_ms)
    }

    fn current_identity(&self) -> Option<&RuntimeCodeIdentity> {
        self.current_identity
            .get_or_init(|| {
                self.target_path
                    .as_deref()
                    .map(inspect_runtime_code_identity)
            })
            .as_ref()
    }

    fn make_snapshot(
        &self,
        authorization_state: TccAuthorizationState,
        probe: String,
        probed_at_ms: Option<u64>,
        reason: Option<String>,
        next_step: Option<String>,
    ) -> RuntimeTccAuthSnapshot {
        build_snapshot(
            self.is_macos,
            authorization_state,
            self.target_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            self.is_macos
                .then(|| {
                    self.bundle_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                })
                .flatten(),
            self.is_macos.then(|| self.bundle_id.clone()),
            Some(self.host_pid),
            Some(self.host_boot_id.clone()),
            self.current_identity().cloned(),
            probe,
            probed_at_ms,
            reason,
            next_step,
        )
    }

    /// Read-only projection of the host's last verified snapshot (zero syscalls).
    pub(crate) fn snapshot(&self) -> RuntimeTccAuthSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .snapshot
            .clone()
    }

    /// Whether the host currently holds a cached, non-expired `Granted` verdict.
    pub(crate) fn is_ready_cached(&self) -> bool {
        if !self.is_macos {
            return false;
        }

        let guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        Self::is_fresh_granted(&guard, (self.now_fn)(), self.ttl_ms)
    }

    /// Mark an interactive `permissions grant` as pending verification.
    pub(crate) fn mark_pending_verification(&self) -> RuntimeTccAuthSnapshot {
        if !self.is_macos {
            return self.snapshot();
        }
        let now = (self.now_fn)();
        let snapshot = self.make_snapshot(
            TccAuthorizationState::PendingVerification,
            "pending_verification".to_owned(),
            Some(now),
            Some("permissions_grant_pending_verification".to_owned()),
            Some(TCC_GRANT_NEXT_STEP.to_owned()),
        );
        {
            let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
            guard.pending_grant = true;
            guard.probe_invalidated = true;
            guard.last_probe_ms = None;
            guard.snapshot = snapshot.clone();
            self.persist_best_effort(&snapshot, now);
        }
        snapshot
    }

    /// Run one bounded, host-owned probe and update the authoritative state.
    pub(crate) fn verify_now(&self) -> RuntimeTccAuthSnapshot {
        let _probe_guard = self
            .probe_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !self.is_macos {
            return self.snapshot();
        }
        let (mut had_granted, mut pending_grant) = {
            let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
            guard.probe_invalidated = false;
            (guard.had_granted, guard.pending_grant)
        };
        let now = (self.now_fn)();
        let persisted = read_persisted_runtime_tcc_auth(&self.config_dir)
            .ok()
            .flatten();

        let mut persisted_lost = false;
        if let (Some(record), Some(current)) = (persisted.as_ref(), self.current_identity()) {
            match compare_identities(&record.code_identity, current) {
                IdentityTransition::AuthorizationLost
                    if current.identifier.as_deref()
                        == Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER)
                        && local_requirement(current).is_some()
                        && record.code_identity.identifier != current.identifier =>
                {
                    // First App launch: the old host receipt says nothing about the
                    // new owner. Let this host's live FDA probe establish its state.
                    had_granted = false;
                    pending_grant = false;
                }
                IdentityTransition::AuthorizationLost => {
                    if is_foreign_signer_same_bundle_id(&record.code_identity, current) {
                        let snapshot = self.make_snapshot(
                            TccAuthorizationState::AuthorizationLost,
                            "foreign_signer".to_owned(),
                            Some(now),
                            Some("foreign_signer_destroyed_grant".to_owned()),
                            Some(TCC_READD_NEXT_STEP.to_owned()),
                        );
                        return self.publish_identity_change(snapshot, now);
                    }
                    let reason = identity_change_reason(
                        Some(&record.code_identity),
                        current,
                        IdentityTransition::AuthorizationLost,
                    );
                    let snapshot = self.make_snapshot(
                        TccAuthorizationState::Required,
                        "identity_changed".to_owned(),
                        Some(now),
                        Some(reason),
                        Some(TCC_GRANT_NEXT_STEP.to_owned()),
                    );
                    return self.publish_identity_change(snapshot, now);
                }
                IdentityTransition::Preserved => {
                    if record.authorization_state == TccAuthorizationState::Granted {
                        had_granted = true;
                    } else if record.authorization_state
                        == TccAuthorizationState::PendingVerification
                    {
                        pending_grant = true;
                    } else if record.authorization_state == TccAuthorizationState::AuthorizationLost
                    {
                        persisted_lost = true;
                    }
                }
                IdentityTransition::Unknown => {}
            }
        }

        let outcome = self.run_bounded_probe();
        let now = (self.now_fn)();
        let (snapshot, new_had_granted, new_pending) = match outcome {
            BoundedProbeOutcome::Granted => (
                self.make_snapshot(
                    TccAuthorizationState::Granted,
                    "host_verified".to_owned(),
                    Some(now),
                    None,
                    None,
                ),
                true,
                false,
            ),
            BoundedProbeOutcome::Denied => {
                if pending_grant {
                    (
                        self.make_snapshot(
                            TccAuthorizationState::PendingVerification,
                            "denied".to_owned(),
                            Some(now),
                            Some("tcc_permission_denied".to_owned()),
                            Some(TCC_GRANT_NEXT_STEP.to_owned()),
                        ),
                        false,
                        true,
                    )
                } else if persisted_lost {
                    (
                        self.make_snapshot(
                            TccAuthorizationState::AuthorizationLost,
                            "denied".to_owned(),
                            Some(now),
                            Some("foreign_signer_destroyed_grant".to_owned()),
                            Some(TCC_READD_NEXT_STEP.to_owned()),
                        ),
                        false,
                        false,
                    )
                } else {
                    let reason = if had_granted {
                        "tcc_permission_revoked"
                    } else {
                        "tcc_permission_denied"
                    };
                    (
                        self.make_snapshot(
                            TccAuthorizationState::Required,
                            "denied".to_owned(),
                            Some(now),
                            Some(reason.to_owned()),
                            Some(TCC_GRANT_NEXT_STEP.to_owned()),
                        ),
                        false,
                        false,
                    )
                }
            }
            BoundedProbeOutcome::TimedOut => {
                let state = if pending_grant {
                    TccAuthorizationState::PendingVerification
                } else {
                    TccAuthorizationState::Required
                };
                (
                    self.make_snapshot(
                        state,
                        "timeout".to_owned(),
                        Some(now),
                        Some("tcc_probe_timed_out".to_owned()),
                        Some(TCC_GRANT_NEXT_STEP.to_owned()),
                    ),
                    false,
                    pending_grant,
                )
            }
            BoundedProbeOutcome::NotPresent => {
                let state = if pending_grant {
                    TccAuthorizationState::PendingVerification
                } else {
                    TccAuthorizationState::Unknown
                };
                (
                    self.make_snapshot(
                        state,
                        "probe_target_absent".to_owned(),
                        Some(now),
                        Some("tcc_probe_target_absent".to_owned()),
                        Some(TCC_GRANT_NEXT_STEP.to_owned()),
                    ),
                    false,
                    pending_grant,
                )
            }
            BoundedProbeOutcome::Unknown(detail) => {
                let state = if pending_grant {
                    TccAuthorizationState::PendingVerification
                } else {
                    TccAuthorizationState::Unknown
                };
                (
                    self.make_snapshot(
                        state,
                        "unknown".to_owned(),
                        Some(now),
                        Some(detail),
                        Some(TCC_GRANT_NEXT_STEP.to_owned()),
                    ),
                    false,
                    pending_grant,
                )
            }
            BoundedProbeOutcome::NotApplicable => (
                self.make_snapshot(
                    TccAuthorizationState::NotApplicable,
                    "not_applicable".to_owned(),
                    Some(now),
                    Some("tcc_not_applicable".to_owned()),
                    None,
                ),
                false,
                false,
            ),
        };

        // Serialize receipt writes and marker cleanup with invalidation.
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if guard.probe_invalidated {
            return guard.snapshot.clone();
        }
        #[cfg(any(target_os = "macos", test))]
        if snapshot.authorization_state == TccAuthorizationState::Granted {
            let _ = macos_permissions::clear_authorization_required(&self.config_dir);
        }
        self.persist_best_effort(&snapshot, now);
        guard.had_granted = new_had_granted;
        guard.pending_grant = new_pending;
        guard.last_probe_ms = Some(now);
        guard.snapshot = snapshot.clone();
        snapshot
    }

    fn publish_identity_change(
        &self,

        snapshot: RuntimeTccAuthSnapshot,
        now: u64,
    ) -> RuntimeTccAuthSnapshot {
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if guard.probe_invalidated {
            return guard.snapshot.clone();
        }
        guard.last_probe_ms = None;
        guard.had_granted = false;
        guard.pending_grant = false;
        guard.snapshot = snapshot.clone();
        self.persist_best_effort(&snapshot, now);
        snapshot
    }

    /// Bounded, short-TTL verification before executing in a protected root.
    pub(crate) fn verify_for_protected_exec(&self) -> RuntimeTccAuthSnapshot {
        if !self.is_macos {
            return self.snapshot();
        }
        {
            let guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if guard.snapshot.authorization_state == TccAuthorizationState::AuthorizationLost {
                return guard.snapshot.clone();
            }
            if Self::is_fresh_granted(&guard, (self.now_fn)(), self.ttl_ms) {
                return guard.snapshot.clone();
            }
        }
        #[cfg(test)]
        if let Some(hook) = self.before_probe_lock.as_ref() {
            hook();
        }
        self.verify_now()
    }

    fn persist_best_effort(&self, snapshot: &RuntimeTccAuthSnapshot, now_ms: u64) {
        let Some(identity) = self.current_identity() else {
            return;
        };
        let record = PersistedRuntimeTccAuth {
            schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
            authorization_state: snapshot.authorization_state,
            code_identity: identity.clone(),
            probe: snapshot.probe.clone(),
            probed_at_ms: now_ms,
            reason: snapshot.reason.clone(),
        };
        let _ = persist_runtime_tcc_auth(&self.config_dir, &record);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn probe_fda_directories_sync(home: &Path) -> BoundedProbeOutcome {
    const FDA_CANDIDATES: [&str; 4] = [
        "Library/Mail",
        "Library/Safari",
        "Library/Messages",
        "Library/Calendars",
    ];
    let mut saw_not_found = false;
    for rel in FDA_CANDIDATES {
        let dir = home.join(rel);
        match std::fs::read_dir(&dir) {
            Ok(mut entries) => match entries.next() {
                Some(Err(error)) if macos_permissions::is_permission_denied_io(&error) => {
                    return BoundedProbeOutcome::Denied;
                }
                Some(Err(error)) => return BoundedProbeOutcome::Unknown(error.to_string()),
                _ => return BoundedProbeOutcome::Granted,
            },
            Err(error) if macos_permissions::is_permission_denied_io(&error) => {
                return BoundedProbeOutcome::Denied;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                saw_not_found = true;
            }
            Err(error) => {
                return BoundedProbeOutcome::Unknown(format!("probe_io_error: {error}"));
            }
        }
    }
    if saw_not_found {
        BoundedProbeOutcome::NotPresent
    } else {
        BoundedProbeOutcome::Unknown("probe_no_candidates".to_owned())
    }
}

#[cfg(not(test))]
static ACTIVE_HOST_TCC: RwLock<Option<Arc<HostTccController>>> = RwLock::new(None);

#[cfg(test)]
#[derive(Clone)]
struct ActiveHostTccSlot {
    controller: Arc<HostTccController>,
    owner: crate::test_env::LockToken,
}

#[cfg(test)]
static ACTIVE_HOST_TCC: RwLock<Option<ActiveHostTccSlot>> = RwLock::new(None);

/// RAII guard registering the active process-wide `HostTccController` and
/// restoring the previous slot on drop.
///
/// Under `#[cfg(test)]`, the active slot is scoped to the `test_env::lock`
/// owner token (and any worker that explicitly adopts it) so concurrent
/// non-locking tests never observe or invoke another test's host controller.
pub(crate) struct HostTccActiveGuard {
    #[cfg(not(test))]
    previous: Option<Arc<HostTccController>>,
    #[cfg(test)]
    previous: Option<ActiveHostTccSlot>,
}

impl HostTccActiveGuard {
    pub(crate) fn activate(controller: Arc<HostTccController>) -> Self {
        #[cfg(not(test))]
        {
            let mut guard = ACTIVE_HOST_TCC
                .write()
                .unwrap_or_else(|error| error.into_inner());
            let previous = guard.replace(controller);
            Self { previous }
        }
        #[cfg(test)]
        {
            let owner = crate::test_env::lock_token_if_owned().expect(
                "HostTccActiveGuard::activate requires holding or adopting crate::test_env::lock()",
            );
            let slot = ActiveHostTccSlot { controller, owner };
            let mut guard = ACTIVE_HOST_TCC
                .write()
                .unwrap_or_else(|error| error.into_inner());
            let previous = guard.replace(slot);
            Self { previous }
        }
    }
}

impl Drop for HostTccActiveGuard {
    fn drop(&mut self) {
        let mut guard = ACTIVE_HOST_TCC
            .write()
            .unwrap_or_else(|error| error.into_inner());
        *guard = self.previous.take();
    }
}

pub(crate) fn active_host_tcc() -> Option<Arc<HostTccController>> {
    #[cfg(not(test))]
    {
        ACTIVE_HOST_TCC
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    #[cfg(test)]
    {
        let guard = ACTIVE_HOST_TCC
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let slot = guard.as_ref()?;
        (crate::test_env::lock_token_if_owned() == Some(slot.owner))
            .then(|| slot.controller.clone())
    }
}

pub(crate) fn is_managed_host_tcc_active() -> bool {
    active_host_tcc().is_some() || crate::tcc_broker::in_process_readonly_enabled()
}

pub(crate) fn managed_host_protected_roots_ready_cached() -> bool {
    active_host_tcc().is_some_and(|controller| controller.is_ready_cached())
}

/// Build the stable refusal payload for a protected-root execution request
/// when macOS TCC authorization is not `granted`.
pub(crate) fn protected_root_exec_authorization_required_payload(
    operation: &str,
    workspace: Option<&str>,
    root: &Path,
    command: &str,
    auth: &RuntimeTccAuthSnapshot,
) -> Value {
    let next_step = auth
        .next_step
        .clone()
        .or_else(|| auth.next_action.clone())
        .unwrap_or_else(|| TCC_GRANT_NEXT_STEP.to_owned());
    let mut payload = json!({
        "ok": false,
        "code": PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE,
        "reason": PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE,
        "operation": operation,
        "command": command,
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "authorization_state": auth.authorization_state,
        "authorization_required": true,
        "scope": auth.scope,
        "code_identity": auth.code_identity,
        "message": format!(
            "macOS TCC authorization is {} for protected root execution; no command was started",
            auth.authorization_state.as_str()
        ),
        "next_step": next_step,
        "next_action": next_step,
    });
    if let Some(object) = payload.as_object_mut() {
        if let Some(workspace) = workspace {
            object.insert("workspace".to_owned(), json!(workspace));
            object.insert("project_root".to_owned(), json!(root.to_string_lossy()));
        } else {
            object.insert("root".to_owned(), json!(root.to_string_lossy()));
        }
        crate::exec_evidence::insert_control_plane_rejection(object);
    }
    payload
}

/// Verify managed-host TCC authorization right before executing in a protected root.
pub(crate) fn verify_managed_host_protected_root_exec(
    operation: &str,
    workspace: Option<&str>,
    root: &Path,
    command: &str,
) -> Result<(), Value> {
    let auth = match active_host_tcc() {
        Some(controller) => controller.verify_for_protected_exec(),
        None => build_snapshot(
            cfg!(target_os = "macos"),
            if cfg!(target_os = "macos") {
                TccAuthorizationState::Unknown
            } else {
                TccAuthorizationState::NotApplicable
            },
            None,
            None,
            cfg!(target_os = "macos")
                .then(|| crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned()),
            None,
            None,
            None,
            "host_tcc_uninitialized".to_owned(),
            None,
            Some("managed_host_tcc_unavailable".to_owned()),
            cfg!(target_os = "macos").then(|| TCC_GRANT_NEXT_STEP.to_owned()),
        ),
    };
    if auth.authorization_state == TccAuthorizationState::Granted && auth.ready {
        Ok(())
    } else {
        Err(protected_root_exec_authorization_required_payload(
            operation, workspace, root, command, &auth,
        ))
    }
}

/// Pre-check requested root fields before topology probing when the managed host
/// is active and the requested path is lexically protected.
pub(crate) fn check_protected_root_exec_request_args(
    operation: &str,
    root_keys: &[&str],
    include_workspace: bool,
    args: &Value,
) -> Option<Value> {
    let requested_root = root_keys
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str).map(str::trim))
        .filter(|path| !path.is_empty())?;
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let expanded = expand_leading_tilde(requested_root, &home);
    #[cfg(any(target_os = "macos", test))]
    let is_protected = macos_permissions::is_protected_user_path_lexical_for_home(&expanded, &home);
    #[cfg(not(any(target_os = "macos", test)))]
    let is_protected = false;
    if !is_protected {
        return None;
    }
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| args.get("program").and_then(Value::as_str))
        .unwrap_or_default();
    let workspace = include_workspace.then(|| {
        args.get("workspace")
            .and_then(Value::as_str)
            .unwrap_or_default()
    });
    verify_managed_host_protected_root_exec(operation, workspace, &expanded, command).err()
}

/// Pure projection of managed-host TCC status for CLI `permissions status`,
/// `doctor`, and `status`. Never executes protected I/O or opens System Settings.
pub(crate) fn project_managed_host_tcc_status(
    is_macos: bool,
    bundle_path: Option<&Path>,
    active_identity: Option<RuntimeCodeIdentity>,
    host_snapshot: Option<RuntimeTccAuthSnapshot>,
    persisted: Result<Option<PersistedRuntimeTccAuth>, String>,
) -> RuntimeTccAuthSnapshot {
    let bundle_display = bundle_path.map(|p| p.to_string_lossy().into_owned());
    let bundle_id = is_macos.then(|| crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned());
    if !is_macos {
        return build_snapshot(
            false,
            TccAuthorizationState::NotApplicable,
            None,
            None,
            None,
            None,
            None,
            active_identity,
            "not_applicable".to_owned(),
            None,
            Some(format!("tcc_not_applicable_on_{}", std::env::consts::OS)),
            None,
        );
    }

    let persisted_record = persisted.ok().flatten();
    if let Some(mut host) = host_snapshot
        && host.host_pid.is_some()
    {
        if let Some(active) = active_identity.as_ref() {
            let foreign_from_host = host
                .code_identity
                .as_ref()
                .is_some_and(|h| is_foreign_signer_same_bundle_id(h, active));
            let foreign_from_persisted = persisted_record
                .as_ref()
                .is_some_and(|p| is_foreign_signer_same_bundle_id(&p.code_identity, active))
                && host.authorization_state != TccAuthorizationState::AuthorizationLost;
            if foreign_from_host || foreign_from_persisted {
                return build_snapshot(
                    true,
                    TccAuthorizationState::AuthorizationLost,
                    host.target_path,
                    host.bundle_path.or(bundle_display),
                    host.bundle_id.or(bundle_id),
                    host.host_pid,
                    host.host_boot_id,
                    Some(active.clone()),
                    "foreign_signer".to_owned(),
                    host.probed_at_ms,
                    Some("foreign_signer_destroyed_grant".to_owned()),
                    Some(TCC_READD_NEXT_STEP.to_owned()),
                );
            }
        }
        if host.bundle_path.is_none() {
            host.bundle_path = bundle_display;
        }
        if host.bundle_id.is_none() {
            host.bundle_id = bundle_id;
        }
        if host.next_step.is_none() && host.next_action.is_some() {
            host.next_step = host.next_action.clone();
        }
        return host;
    }

    if let Some(record) = persisted_record {
        if active_identity
            .as_ref()
            .is_some_and(|a| is_foreign_signer_same_bundle_id(&record.code_identity, a))
            || record.authorization_state == TccAuthorizationState::AuthorizationLost
        {
            return build_snapshot(
                true,
                TccAuthorizationState::AuthorizationLost,
                None,
                bundle_display,
                bundle_id,
                None,
                None,
                active_identity.or(Some(record.code_identity)),
                "foreign_signer".to_owned(),
                Some(record.probed_at_ms),
                Some("foreign_signer_destroyed_grant".to_owned()),
                Some(TCC_READD_NEXT_STEP.to_owned()),
            );
        }
        if record.authorization_state == TccAuthorizationState::PendingVerification {
            return build_snapshot(
                true,
                TccAuthorizationState::PendingVerification,
                None,
                bundle_display,
                bundle_id,
                None,
                None,
                active_identity.or(Some(record.code_identity)),
                record.probe,
                Some(record.probed_at_ms),
                record.reason,
                Some(TCC_GRANT_NEXT_STEP.to_owned()),
            );
        }
    }

    build_snapshot(
        true,
        TccAuthorizationState::Unknown,
        None,
        bundle_display,
        bundle_id,
        None,
        None,
        active_identity,
        "host_unreachable".to_owned(),
        None,
        Some("managed_host_unreachable".to_owned()),
        Some(
            "Start the managed herdr-mcp host, then run `herdr-mcp permissions status`.".to_owned(),
        ),
    )
}

/// Collect read-only TCC status from the running managed host `/health`.
/// Never launches an app, opens Settings, or probes protected directories.
pub(crate) fn collect_managed_host_tcc_status(
    config_dir: &Path,
    runtime_port: u16,
) -> RuntimeTccAuthSnapshot {
    if !cfg!(target_os = "macos") {
        return project_managed_host_tcc_status(false, None, None, None, Ok(None));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        match crate::service_manager::pending_first_app_bundle(config_dir, Path::new(&home)) {
            Ok(Some(candidate)) => {
                let (probe, next) = if candidate.verified {
                    (
                        "first_app_verified",
                        "Retry the migration or update to activate the verified App.",
                    )
                } else {
                    ("first_app_awaiting_grant", TCC_GRANT_NEXT_STEP)
                };
                return build_snapshot(
                    true,
                    if candidate.verified {
                        TccAuthorizationState::PendingVerification
                    } else {
                        TccAuthorizationState::Required
                    },
                    None,
                    Some(candidate.bundle.display().to_string()),
                    Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER.into()),
                    None,
                    None,
                    None,
                    probe.into(),
                    None,
                    Some(
                        if candidate.verified {
                            "awaiting_cutover"
                        } else {
                            "authorization_required"
                        }
                        .into(),
                    ),
                    Some(next.into()),
                );
            }
            Err(error) => {
                return build_snapshot(
                    true,
                    TccAuthorizationState::Unknown,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "first_app_state_unreadable".into(),
                    None,
                    Some(error),
                    None,
                );
            }
            Ok(None) => {}
        }
    }
    if let Some(controller) = active_host_tcc() {
        return controller.snapshot();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let bundle_path = home.as_deref().map(managed_host_bundle_path);
    let runtime_bin = active_runtime_binary_path(config_dir);
    let active_identity = runtime_bin
        .is_file()
        .then(|| inspect_runtime_code_identity(&runtime_bin));
    let host_snapshot = fetch_host_health_tcc_snapshot(runtime_port);
    let persisted = read_persisted_runtime_tcc_auth(config_dir);
    project_managed_host_tcc_status(
        true,
        bundle_path.as_deref(),
        active_identity,
        host_snapshot,
        persisted,
    )
}

fn fetch_host_health_tcc_snapshot(runtime_port: u16) -> Option<RuntimeTccAuthSnapshot> {
    if runtime_port == 0 {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(750))
        .connect_timeout(std::time::Duration::from_millis(500))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .ok()?;
    let url = format!("http://127.0.0.1:{runtime_port}/health");
    let response = client.get(url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: Value = response.json().ok()?;
    let tcc_val = payload.get("tcc_authorization")?.clone();
    serde_json::from_value::<RuntimeTccAuthSnapshot>(tcc_val).ok()
}

/// Ask the running managed host to mark `pending_verification` or run a bounded
/// host-side verification probe via `POST /internal/tcc/verify`.
#[cfg(target_os = "macos")]
pub(crate) fn request_host_tcc_verify(
    runtime_port: u16,
    bearer_token: &str,
    action: &str,
) -> Result<RuntimeTccAuthSnapshot, String> {
    if runtime_port == 0 {
        return Err("managed host port is not configured".to_owned());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .connect_timeout(std::time::Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|error| format!("cannot build local host HTTP client: {error}"))?;
    let url = format!("http://127.0.0.1:{runtime_port}/internal/tcc/verify");
    let response = client
        .post(url)
        .header("Host", format!("127.0.0.1:{runtime_port}"))
        .bearer_auth(bearer_token)
        .json(&json!({ "action": action }))
        .send()
        .map_err(|error| format!("managed host verification request failed: {error}"))?;
    let status = response.status();
    let payload: Value = response
        .json()
        .map_err(|error| format!("invalid managed host verification response: {error}"))?;
    if !status.is_success() {
        let message = payload
            .get("message")
            .or_else(|| payload.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("managed host rejected tcc verification");
        return Err(format!("{message} (HTTP {status})"));
    }
    serde_json::from_value::<RuntimeTccAuthSnapshot>(payload)
        .map_err(|error| format!("invalid host TCC snapshot: {error}"))
}

/// Persist `pending_verification` locally for the active runtime binary (or
/// placeholder local identity when no installed generation binary exists yet).
#[cfg(target_os = "macos")]
pub(crate) fn record_pending_verification(config_dir: &Path) -> Result<(), String> {
    let target = active_runtime_binary_path(config_dir);
    let identity = if target.is_file() {
        inspect_runtime_code_identity(&target)
    } else if let Ok(Some(prev)) = read_persisted_runtime_tcc_auth(config_dir) {
        prev.code_identity
    } else {
        RuntimeCodeIdentity {
            mode: "unverifiable".to_owned(),
            identifier: Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned()),
            team: None,
            cdhash: None,
            designated_requirement: None,
        }
    };
    let record = PersistedRuntimeTccAuth {
        schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
        authorization_state: TccAuthorizationState::PendingVerification,
        code_identity: identity,
        probe: "pending_verification".to_owned(),
        probed_at_ms: unix_now_ms(),
        reason: Some("permissions_grant_pending_verification".to_owned()),
    };
    persist_runtime_tcc_auth(config_dir, &record)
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

        // `doctor --json` single_host section keeps tcc not ready and subsystem not ready.
        // The classifier is platform-gated: macOS reports `unknown` here, while a
        // non-macOS host has no TCC at all and reports `not_applicable`.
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
            if cfg!(target_os = "macos") {
                TccAuthorizationState::Unknown
            } else {
                TccAuthorizationState::NotApplicable
            }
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

    fn fake_local_self_signed_identity(leaf_sha1: &str, cdhash: &str) -> RuntimeCodeIdentity {
        RuntimeCodeIdentity {
            mode: "local-self-signed".to_owned(),
            identifier: Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned()),
            team: None,
            cdhash: Some(cdhash.to_owned()),
            designated_requirement: Some(format!(
                "identifier \"{}\" and certificate leaf = H\"{leaf_sha1}\"",
                crate::macos_privacy::STABLE_CODE_IDENTIFIER
            )),
        }
    }

    struct EnvVarRestore {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarRestore {
        fn set(key: &'static str, value: &std::ffi::OsStr) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvVarRestore {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(val) => std::env::set_var(self.key, val),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// How long a concurrency test may wait for its own threads.
    const TEST_GATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    #[derive(Default)]
    struct TestGate {
        arrived: Mutex<usize>,
        parties: usize,
        changed: std::sync::Condvar,
        released: Mutex<bool>,
        resume: std::sync::Condvar,
    }
    impl TestGate {
        fn new(parties: usize) -> Arc<Self> {
            Arc::new(Self {
                parties,
                ..Self::default()
            })
        }
        fn wait(&self) {
            *self.arrived.lock().unwrap() += 1;
            self.changed.notify_all();
            let (released, _) = self
                .resume
                .wait_timeout_while(self.released.lock().unwrap(), TEST_GATE_TIMEOUT, |r| !*r)
                .unwrap();
            assert!(*released);
        }
        fn await_arrivals(&self) {
            let (count, _) = self
                .changed
                .wait_timeout_while(self.arrived.lock().unwrap(), TEST_GATE_TIMEOUT, |n| {
                    *n < self.parties
                })
                .unwrap();
            assert_eq!(*count, self.parties);
        }
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.resume.notify_all();
        }
    }

    /// Main path (injected host probe + fake clock, zero real TCC changes):
    /// 1. LaunchServices bundle validation rejects `/tmp` and accepts `~/Applications/Herdr MCP.app`.
    /// 2. Host starts unauthorized -> `/health`, `single_host`, and status project `ready=false`,
    ///    `scope="protected_roots"`. The platform classifier decides the state: macOS
    ///    `required` with `next_step`; non-macOS `not_applicable` with no next step. On macOS,
    ///    protected-root exec refuses with `protected_root_authorization_required` and
    ///    `delivery_state=not_delivered` with zero sessions.
    /// 3. `mark_pending_verification` keeps `pending_verification` (`ready=false`) while denied.
    /// 4. Injected probe grants -> `verify_now()` becomes `granted` (`ready=true`); same-certificate
    ///    re-sign across generations (new cdhash, same DR) keeps `granted` when probe still passes.
    /// 5. Authorized protected-root `herdr_exec` (with duplicate-key replay) and `herdr_exec_start`
    ///    (`read` + `kill`) succeed; non-protected root succeeds; out-of-root and symlink escape still refuse;
    ///    TTL caches within window and re-probes once fake clock passes TTL.
    #[test]
    fn user_protected_root_exec_and_status_lifecycle_with_managed_host() {
        #[cfg(target_os = "macos")]
        use crate::exec_sessions::ExecRegistry;
        #[cfg(target_os = "macos")]
        use crate::projects::{ProjectInfo, ProjectTopology};
        #[cfg(target_os = "macos")]
        use crate::state_store::StateStore;
        #[cfg(target_os = "macos")]
        use std::collections::{BTreeMap, HashMap};
        use std::sync::{Arc, Mutex};

        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-tcc2-main");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let protected_repo = home.join("Documents/demo-repo");
        let ordinary_repo = home.join("work/ordinary-repo");
        let outside_dir = root.join("outside");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&protected_repo).unwrap();
        fs::create_dir_all(&ordinary_repo).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let _home_guard = EnvVarRestore::set("HOME", home.as_os_str());

        // 1. LaunchServices bundle validation rejects /tmp and accepts ~/Applications/Herdr MCP.app.
        let synthetic_home = Path::new("/Users/example-tcc2");
        let bad_tmp_bundle = PathBuf::from("/tmp/Herdr MCP.app");
        assert!(validate_launchservices_bundle_location(&bad_tmp_bundle, synthetic_home).is_err());
        let good_bundle = managed_host_bundle_path(synthetic_home);
        assert!(validate_launchservices_bundle_location(&good_bundle, synthetic_home).is_ok());

        let cert_a = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let id_gen_a =
            fake_local_self_signed_identity(cert_a, "1111111111111111111111111111111111111111");
        let id_gen_b =
            fake_local_self_signed_identity(cert_a, "2222222222222222222222222222222222222222");

        let probe_outcome = Arc::new(Mutex::new(BoundedProbeOutcome::Denied));
        let probe_calls = Arc::new(AtomicU64::new(0));
        let now_ms = Arc::new(AtomicU64::new(1_700_000_000_000));

        let controller_a = Arc::new(HostTccController::with_injected(
            true,
            config_dir.clone(),
            Some(active_runtime_binary_path(&config_dir)),
            Some(good_bundle.clone()),
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            9001,
            "genA-pid-9001".to_owned(),
            Some(id_gen_a.clone()),
            HOST_TCC_PROBE_TTL_MS,
            {
                let probe_outcome = probe_outcome.clone();
                let probe_calls = probe_calls.clone();
                Arc::new(move || {
                    probe_calls.fetch_add(1, Ordering::Relaxed);
                    probe_outcome.lock().unwrap().clone()
                })
            },
            {
                let now_ms = now_ms.clone();
                Arc::new(move || now_ms.load(Ordering::Relaxed))
            },
        ));
        let mut active_guard = HostTccActiveGuard::activate(controller_a.clone());

        // 2. Unauthorized initial probe -> Denied => Required, ready=false.
        let initial = controller_a.verify_now();
        assert_eq!(initial.authorization_state, TccAuthorizationState::Required);
        assert!(!initial.ready);
        assert_eq!(initial.scope, "protected_roots");
        assert!(initial.next_step.is_some());

        let projected = project_managed_host_tcc_status(
            true,
            Some(&good_bundle),
            Some(id_gen_a.clone()),
            Some(initial.clone()),
            read_persisted_runtime_tcc_auth(&config_dir),
        );
        assert!(!projected.ready);
        assert_eq!(projected.host_pid, Some(9001));

        let probes = SingleHostLiveProbes {
            runtime_tcc_auth: Some(&initial),
            ..SingleHostLiveProbes::default()
        };
        let inv = collect_inventory_in(
            &home,
            &config_dir,
            &InstanceId::default_instance(),
            None,
            &probes,
        );
        assert!(!inv.tcc.ready);
        assert_eq!(inv.tcc.scope.as_deref(), Some("protected_roots"));
        // The injected probe carries macOS semantics (hence `scope`), but the
        // inventory classifier is platform-gated: macOS stays `required` with a
        // next step, while a non-macOS host reports `not_applicable` and no step.
        assert_eq!(
            inv.tcc.authorization_state,
            if cfg!(target_os = "macos") {
                TccAuthorizationState::Required
            } else {
                TccAuthorizationState::NotApplicable
            }
        );
        assert_eq!(inv.tcc.next_step.is_some(), cfg!(target_os = "macos"));
        // Non-macOS has no TCC gate at all: protected paths are not refused by TCC
        // (containment stays with the managed-roots checks).
        #[cfg(not(target_os = "macos"))]
        assert!(
            gate_protected_root_fs_request(
                false,
                "fs_patch",
                &json!({ "root": protected_repo.to_string_lossy() }),
                &home,
                &initial,
            )
            .is_none()
        );

        #[cfg(target_os = "macos")]
        let mut projects = BTreeMap::new();
        #[cfg(target_os = "macos")]
        for dir in [&protected_repo, &ordinary_repo] {
            projects.insert(
                dir.clone(),
                ProjectInfo {
                    root: dir.clone(),
                    vcs: None,
                    managed: false,
                    dirty: false,
                    changed_files: 0,
                    git_status_observed: false,
                    git_status_source: None,
                    pane_ids: Vec::new(),
                    cwds: vec![dir.clone()],
                },
            );
        }
        #[cfg(target_os = "macos")]
        let topology = ProjectTopology {
            projects,
            pane_to_workspace: HashMap::new(),
        };
        #[cfg(target_os = "macos")]
        let registry = ExecRegistry::new(root.join("exec")).unwrap();
        #[cfg(target_os = "macos")]
        let store = Arc::new(Mutex::new(
            StateStore::open_in_dir(&root, "state-tcc2-main").unwrap(),
        ));

        #[cfg(target_os = "macos")]
        {
            let denied_exec = crate::utility_exec::run_durable_for_none(
                &topology,
                &registry,
                &store,
                &json!({
                    "project_root": protected_repo.to_string_lossy(),
                    "command": "pwd",
                    "intent": "idempotent_write",
                    "idempotency_key": "tcc2-unauth-1",
                }),
            );
            assert_eq!(denied_exec["ok"], false);
            assert_eq!(denied_exec["code"], PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE);
            assert_eq!(denied_exec["delivery_state"], "not_delivered");

            let denied_start = crate::exec_tools::start_none(
                &topology,
                &registry,
                &json!({
                    "root": protected_repo.to_string_lossy(),
                    "command": "sleep 5",
                }),
            );
            assert_eq!(denied_start["ok"], false);
            assert_eq!(denied_start["code"], PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE);
            assert_eq!(denied_start["delivery_state"], "not_delivered");
            assert_eq!(
                registry.health_diagnostics()["count"],
                json!(0),
                "unauthorized protected-root exec must not spawn any session"
            );
            assert_eq!(
                registry.health_diagnostics()["running"],
                json!(0),
                "unauthorized protected-root exec must not have any running session"
            );
        }

        // 3. `mark_pending_verification` stays pending_verification while denied.
        let pending = controller_a.mark_pending_verification();
        assert_eq!(
            pending.authorization_state,
            TccAuthorizationState::PendingVerification
        );
        assert!(!pending.ready);
        let still_pending = controller_a.verify_now();
        assert_eq!(
            still_pending.authorization_state,
            TccAuthorizationState::PendingVerification
        );
        assert!(!still_pending.ready);

        // 4. Probe becomes Granted -> ready=true; same-cert re-sign gen B preserves Granted.
        *probe_outcome.lock().unwrap() = BoundedProbeOutcome::Granted;
        now_ms.fetch_add(100, Ordering::Relaxed);
        let granted_a = controller_a.verify_now();
        assert_eq!(
            granted_a.authorization_state,
            TccAuthorizationState::Granted
        );
        assert!(granted_a.ready);
        assert_eq!(granted_a.next_step, None);

        // Simulate host restart on generation B signed with the SAME certificate (different cdhash).
        drop(active_guard);
        let controller_b = Arc::new(HostTccController::with_injected(
            true,
            config_dir.clone(),
            Some(active_runtime_binary_path(&config_dir)),
            Some(good_bundle.clone()),
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            9002,
            "genB-pid-9002".to_owned(),
            Some(id_gen_b.clone()),
            HOST_TCC_PROBE_TTL_MS,
            {
                let probe_outcome = probe_outcome.clone();
                let probe_calls = probe_calls.clone();
                Arc::new(move || {
                    probe_calls.fetch_add(1, Ordering::Relaxed);
                    probe_outcome.lock().unwrap().clone()
                })
            },
            {
                let now_ms = now_ms.clone();
                Arc::new(move || now_ms.load(Ordering::Relaxed))
            },
        ));
        active_guard = HostTccActiveGuard::activate(controller_b.clone());
        let granted_b = controller_b.verify_now();
        assert_eq!(
            granted_b.authorization_state,
            TccAuthorizationState::Granted
        );
        assert!(granted_b.ready);

        // TTL caching check: calling verify_for_protected_exec within TTL reuses cached probe.
        let calls_before = probe_calls.load(Ordering::Relaxed);
        now_ms.fetch_add(1_000, Ordering::Relaxed);
        assert!(controller_b.verify_for_protected_exec().ready);
        assert_eq!(probe_calls.load(Ordering::Relaxed), calls_before);

        // Advance past TTL -> re-probes once.
        now_ms.fetch_add(HOST_TCC_PROBE_TTL_MS + 10, Ordering::Relaxed);
        assert!(controller_b.verify_for_protected_exec().ready);
        assert_eq!(probe_calls.load(Ordering::Relaxed), calls_before + 1);

        // 5. Authorized protected-root exec + start/read/kill + replay + ordinary + out-of-root/symlink.
        #[cfg(target_os = "macos")]
        {
            let exec_res = crate::utility_exec::run_durable_for_none(
                &topology,
                &registry,
                &store,
                &json!({
                    "project_root": protected_repo.to_string_lossy(),
                    "command": "printf 'tcc2-ok\\n'",
                    "intent": "idempotent_write",
                    "idempotency_key": "tcc2-exec-key-1",
                }),
            );
            assert_eq!(
                exec_res["ok"], true,
                "authorized protected exec failed: {exec_res}"
            );
            assert!(
                exec_res["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("tcc2-ok")
            );
            assert_eq!(exec_res["exit_code"], 0);

            // Duplicate idempotency key replays without re-running.
            let replay_res = crate::utility_exec::run_durable_for_none(
                &topology,
                &registry,
                &store,
                &json!({
                    "project_root": protected_repo.to_string_lossy(),
                    "command": "printf 'tcc2-ok\\n'",
                    "intent": "idempotent_write",
                    "idempotency_key": "tcc2-exec-key-1",
                }),
            );
            assert_eq!(replay_res["idempotent_replay"], true);

            // Non-protected root keeps working.
            let ordinary_res = crate::utility_exec::run_durable_for_none(
                &topology,
                &registry,
                &store,
                &json!({
                    "project_root": ordinary_repo.to_string_lossy(),
                    "command": "printf 'ordinary-ok\\n'",
                }),
            );
            assert_eq!(ordinary_res["ok"], true);

            // Out-of-root and symlink escape keep refusing with their existing codes.
            let outside_res = crate::utility_exec::run_durable_for_none(
                &topology,
                &registry,
                &store,
                &json!({
                    "project_root": outside_dir.to_string_lossy(),
                    "command": "pwd",
                }),
            );
            assert_eq!(outside_res["ok"], false);
            assert_eq!(outside_res["reason"], "outside_managed_roots");

            let symlink_escape = protected_repo.join("escape-link");
            std::os::unix::fs::symlink(&outside_dir, &symlink_escape).unwrap();
            let escape_start = crate::exec_tools::start_none(
                &topology,
                &registry,
                &json!({
                    "root": symlink_escape.to_string_lossy(),
                    "command": "pwd",
                }),
            );
            assert_eq!(escape_start["ok"], false);
            assert_ne!(escape_start["code"], PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE);

            // Long-lived session start -> read -> kill in protected root.
            let started = crate::exec_tools::start_none(
                &topology,
                &registry,
                &json!({
                    "root": protected_repo.to_string_lossy(),
                    "command": "printf 'stream-byte\\n'; sleep 10",
                }),
            );
            assert_eq!(started["ok"], true, "protected start failed: {started}");
            let session_id = started["session_id"].as_str().unwrap().to_owned();
            let mut saw_output = false;
            for _ in 0..40 {
                let read = crate::exec_tools::read(
                    &registry,
                    &json!({ "session_id": session_id, "cursor": 0 }),
                );
                if read["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("stream-byte")
                {
                    saw_output = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                saw_output,
                "expected real output bytes from protected start"
            );
            let killed = crate::exec_tools::kill(&registry, &json!({ "session_id": session_id }));
            assert_eq!(killed["ok"], true);
        }

        drop(active_guard);
        let _ = fs::remove_dir_all(&root);
    }

    /// Failure paths (injected probe + fake clock, zero real TCC):
    /// 1. Foreign signer with the same bundle ID destroys the existing grant ->
    ///    status immediately flips to `authorization_lost` with re-add guidance,
    ///    and protected-root exec refuses with zero sessions.
    /// 2. Revocation -> once TTL expires and probe returns Denied, host closes
    ///    protected roots immediately (`ready=false`, `protected_root_authorization_required`).
    /// 3. Host unreachable -> read-only status projection NEVER keeps showing `ready=true`
    ///    even when a stale persisted record was `granted`.
    #[test]
    fn user_loses_protected_root_access_on_foreign_signer_or_revocation() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-tcc2-fail");
        let home = root.join("home");
        let config_dir = home.join(".config/herdr-mcp");
        let protected_repo = home.join("Documents/demo-repo");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&protected_repo).unwrap();
        let _home_guard = EnvVarRestore::set("HOME", home.as_os_str());

        let cert_a = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let cert_b = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let id_a =
            fake_local_self_signed_identity(cert_a, "1111111111111111111111111111111111111111");
        let id_b =
            fake_local_self_signed_identity(cert_b, "3333333333333333333333333333333333333333");
        let good_bundle = managed_host_bundle_path(&home);

        // Persist a prior Granted receipt under certificate A.
        persist_runtime_tcc_auth(
            &config_dir,
            &PersistedRuntimeTccAuth {
                schema_version: RUNTIME_AUTH_SCHEMA_VERSION,
                authorization_state: TccAuthorizationState::Granted,
                code_identity: id_a.clone(),
                probe: "host_verified".to_owned(),
                probed_at_ms: 1_700_000_000_000,
                reason: None,
            },
        )
        .unwrap();

        // 1. Host unreachable NEVER reports ready=true from stale persisted Granted.
        let unreachable_status = project_managed_host_tcc_status(
            true,
            Some(&good_bundle),
            Some(id_a),
            None,
            read_persisted_runtime_tcc_auth(&config_dir),
        );
        assert_eq!(
            unreachable_status.authorization_state,
            TccAuthorizationState::Unknown
        );
        assert!(!unreachable_status.ready);
        assert_eq!(unreachable_status.probe, "host_unreachable");

        // 2. Foreign signer (cert B, same bundle ID) destroys the grant immediately.
        let now_ms = Arc::new(AtomicU64::new(1_700_000_010_000));
        let probe_outcome = Arc::new(Mutex::new(BoundedProbeOutcome::Granted));
        let foreign_calls = Arc::new(AtomicU64::new(0));
        let foreign_host = Arc::new(HostTccController::with_injected(
            true,
            config_dir.clone(),
            Some(active_runtime_binary_path(&config_dir)),
            Some(good_bundle.clone()),
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            9101,
            "foreign-pid-9101".to_owned(),
            Some(id_b),
            HOST_TCC_PROBE_TTL_MS,
            {
                let probe_outcome = probe_outcome.clone();
                let calls = foreign_calls.clone();
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    probe_outcome.lock().unwrap().clone()
                })
            },
            {
                let now_ms = now_ms.clone();
                Arc::new(move || now_ms.load(Ordering::Relaxed))
            },
        ));
        let foreign_snap = foreign_host.verify_now();
        assert_eq!(
            foreign_snap.authorization_state,
            TccAuthorizationState::AuthorizationLost
        );
        assert!(!foreign_snap.ready);
        assert_eq!(
            foreign_host.verify_for_protected_exec().authorization_state,
            TccAuthorizationState::AuthorizationLost
        );
        assert_eq!(foreign_calls.load(Ordering::SeqCst), 0);
        assert!(foreign_snap.authorization_required);
        assert!(
            foreign_snap
                .next_step
                .as_deref()
                .unwrap_or_default()
                .contains("Re-add")
        );

        let _foreign_guard = HostTccActiveGuard::activate(foreign_host);
        let err = verify_managed_host_protected_root_exec(
            "herdr_exec",
            Some("w1"),
            &protected_repo,
            "pwd",
        )
        .expect_err("foreign signer must refuse protected-root exec");
        assert_eq!(err["code"], PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE);
        assert_eq!(err["authorization_state"], "authorization_lost");
        assert_eq!(err["delivery_state"], "not_delivered");
        drop(_foreign_guard);

        // 3. Immediate revocation: fresh host starts Granted, then probe flips to Denied after TTL.
        let _ = fs::remove_file(runtime_auth_path(&config_dir));
        let revocable_host = Arc::new(HostTccController::with_injected(
            true,
            config_dir,
            None,
            Some(good_bundle),
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            9102,
            "revoke-pid-9102".to_owned(),
            None,
            HOST_TCC_PROBE_TTL_MS,
            {
                let probe_outcome = probe_outcome.clone();
                Arc::new(move || probe_outcome.lock().unwrap().clone())
            },
            {
                let now_ms = now_ms.clone();
                Arc::new(move || now_ms.load(Ordering::Relaxed))
            },
        ));
        assert!(revocable_host.verify_now().ready);

        *probe_outcome.lock().unwrap() = BoundedProbeOutcome::Denied;
        now_ms.fetch_add(HOST_TCC_PROBE_TTL_MS + 50, Ordering::Relaxed);

        let _revoke_guard = HostTccActiveGuard::activate(revocable_host.clone());
        let revoked_err = verify_managed_host_protected_root_exec(
            "herdr_exec_start",
            None,
            &protected_repo,
            "ls",
        )
        .expect_err("revoked TCC must immediately close protected roots");
        assert_eq!(revoked_err["code"], PROTECTED_ROOT_EXEC_AUTH_REQUIRED_CODE);
        assert_eq!(revoked_err["delivery_state"], "not_delivered");
        assert!(!revocable_host.snapshot().ready);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn evaluate_tcc_update_gate_enforces_app_cert_key_and_grant_continuity() {
        let fp_a = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let fp_b = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let id_a_v1 =
            fake_local_self_signed_identity(fp_a, "1111111111111111111111111111111111111111");
        let id_a_v2 =
            fake_local_self_signed_identity(fp_a, "2222222222222222222222222222222222222222");
        let id_b =
            fake_local_self_signed_identity(fp_b, "3333333333333333333333333333333333333333");

        let granted_auth = build_snapshot(
            true,
            TccAuthorizationState::Granted,
            None,
            Some("~/Applications/Herdr MCP.app".to_owned()),
            Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned()),
            Some(9100),
            None,
            Some(id_a_v1.clone()),
            "real_fda_probe".to_owned(),
            None,
            None,
            None,
        );

        // Same cert & DR, different payload cdhash -> auto-update proceeds.
        assert!(matches!(
            evaluate_tcc_update_gate(
                true,
                false,
                true,
                &granted_auth,
                &id_a_v2,
                "1.5.2",
                "v1.5.2",
                None,
                1_700_000_000_000,
            ),
            TccUpdateGateDecision::Proceed
        ));

        // Changed certificate / DR -> auto-update pauses.
        assert!(matches!(
            evaluate_tcc_update_gate(
                true,
                false,
                true,
                &granted_auth,
                &id_b,
                "1.5.2",
                "v1.5.2",
                None,
                1_700_000_000_000,
            ),
            TccUpdateGateDecision::Pause(_)
        ));

        // Missing signing key / unverifiable candidate -> auto-update pauses.
        assert!(matches!(
            evaluate_tcc_update_gate(
                true,
                false,
                true,
                &granted_auth,
                &RuntimeCodeIdentity::unverifiable(),
                "1.5.2",
                "v1.5.2",
                None,
                1_700_000_000_000,
            ),
            TccUpdateGateDecision::Pause(_)
        ));

        // Revoked grant (Required, ready=false) even with same cert -> auto-update pauses.
        let revoked_auth = build_snapshot(
            true,
            TccAuthorizationState::Required,
            None,
            Some("~/Applications/Herdr MCP.app".to_owned()),
            Some(crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned()),
            Some(9100),
            None,
            Some(id_a_v1),
            "real_fda_probe".to_owned(),
            None,
            Some("tcc_authorization_required".to_owned()),
            Some(TCC_GRANT_NEXT_STEP.to_owned()),
        );
        assert!(matches!(
            evaluate_tcc_update_gate(
                true,
                false,
                true,
                &revoked_auth,
                &id_a_v2,
                "1.5.2",
                "v1.5.2",
                None,
                1_700_000_000_000,
            ),
            TccUpdateGateDecision::Pause(_)
        ));
    }

    #[test]
    fn host_tcc_controller_new_for_host_does_not_spawn_child_or_write_registry() {
        let root = unique_temp_dir("herdr-tcc-lazy-init");
        let config_dir = root.join("config");
        let active_bin = active_runtime_binary_path(&config_dir);
        fs::create_dir_all(active_bin.parent().unwrap()).unwrap();
        fs::write(&active_bin, b"dummy-binary").unwrap();

        // A child process spawned here would be registered in the process-global child
        // registry, which any concurrently running test also writes, so this test observes
        // its own construction instead: the identity inspection count on this thread
        // (counted before the identity cache, on purpose) must not move.
        #[cfg(target_os = "macos")]
        let inspections_before = identity_inspection_count();
        let controller = HostTccController::new_for_host_in(&config_dir, "rust-test-lazy");

        #[cfg(target_os = "macos")]
        assert_eq!(
            identity_inspection_count(),
            inspections_before,
            "construction inspected a code identity, which would fork codesign"
        );
        assert!(!config_dir.join("tcc-runtime-auth.json").exists());
        if cfg!(target_os = "macos") {
            assert!(controller.snapshot().code_identity.is_none());
        } else {
            assert_eq!(
                controller
                    .snapshot()
                    .code_identity
                    .as_ref()
                    .map(|identity| identity.mode.as_str()),
                Some("not-applicable")
            );
        }
        assert!(!controller.snapshot().ready);

        let _ = fs::remove_dir_all(&root);
    }

    /// The host identity must bind to the concrete generation binary that was active
    /// at construction, never to the mutable `runtime/current` pointer: recovery can
    /// switch that pointer to a new generation before the lazy inspection runs.
    #[cfg(unix)]
    #[test]
    fn user_tcc_host_identity_binds_pinned_generation_path_not_mutable_pointer() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-tcc-pinned-generation");
        let config_dir = root.join("config");
        // Redirect the config dir before any identity inspection: a codesign probe
        // registers an owned child, which must never reach the real config dir.
        let _cfg_guard = EnvVarRestore::set("HERDR_MCP_CONFIG_DIR", config_dir.as_os_str());
        let runtime_dir = config_dir.join("runtime");
        let gen_a = runtime_dir.join("generations/rust-a/herdr-mcp");
        let gen_b = runtime_dir.join("generations/rust-b/herdr-mcp");
        fs::create_dir_all(gen_a.parent().unwrap()).unwrap();
        fs::create_dir_all(gen_b.parent().unwrap()).unwrap();
        // macOS needs two fixtures whose inspected signing identities really differ.
        #[cfg(target_os = "macos")]
        {
            fs::copy("/bin/ls", &gen_a).unwrap();
            fs::copy("/bin/cat", &gen_b).unwrap();
        }
        #[cfg(not(target_os = "macos"))]
        {
            fs::write(&gen_a, b"generation-a-binary").unwrap();
            fs::write(&gen_b, b"generation-b-binary").unwrap();
        }
        let current = runtime_dir.join("current");
        std::os::unix::fs::symlink(runtime_dir.join("generations/rust-a"), &current).unwrap();

        #[cfg(target_os = "macos")]
        let (expected_a, expected_b) = (
            inspect_runtime_code_identity(&gen_a),
            inspect_runtime_code_identity(&gen_b),
        );
        #[cfg(target_os = "macos")]
        assert_ne!(
            expected_a, expected_b,
            "fixtures must carry distinguishable signing identities"
        );

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let controller = HostTccController::new_for_host(&paths, "rust-test-pinned");

        let pinned_a = fs::canonicalize(&gen_a).unwrap();
        assert_eq!(controller.target_path.as_deref(), Some(pinned_a.as_path()));
        assert_ne!(
            controller.target_path,
            Some(active_runtime_binary_path(&config_dir)),
            "the signing target must not stay behind the mutable runtime/current pointer"
        );

        // Recovery/update switches the pointer to generation B before first use.
        fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(runtime_dir.join("generations/rust-b"), &current).unwrap();
        assert!(active_runtime_binary_path(&config_dir).is_file());

        // Normal entrypoint: marking an interactive grant pending resolves identity once.
        let snapshot = controller.mark_pending_verification();
        assert_eq!(
            snapshot.target_path.as_deref(),
            Some(pinned_a.to_string_lossy().as_ref())
        );

        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                controller.current_identity().cloned(),
                Some(expected_a.clone())
            );
            assert_eq!(snapshot.code_identity.as_ref(), Some(&expected_a));
            let persisted = read_persisted_runtime_tcc_auth(&config_dir)
                .unwrap()
                .expect("first use must persist the authorization receipt");
            assert_eq!(persisted.code_identity, expected_a);
            assert_ne!(persisted.code_identity, expected_b);
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Non-macOS resolves the constant not-applicable identity eagerly.
            assert_eq!(
                controller.snapshot().code_identity.as_ref(),
                Some(&inspect_runtime_code_identity(&gen_a))
            );
            assert_eq!(
                controller
                    .snapshot()
                    .code_identity
                    .map(|identity| identity.mode),
                Some("not-applicable".to_owned())
            );
            assert!(!config_dir.join("tcc-runtime-auth.json").exists());
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// When the runtime binary cannot be resolved to a concrete generation (for
    /// example a path that exceeds `PATH_MAX` once the generation segment is added),
    /// `runtime/current/herdr-mcp` may still be the mutable pointer. The constructor
    /// must then report the identity as unverifiable: inspecting it here would fork
    /// `codesign` and register an owned child before the bridge precheck can refuse this
    /// process, and deferring it would follow the pointer after recovery switched it to
    /// generation B and bind this host to B. The test observes the code-identity
    /// inspection count on its own thread rather than the process-global child-process
    /// registry, which any concurrently running test can also write.
    #[cfg(unix)]
    #[test]
    fn host_identity_is_unverifiable_when_generation_pinning_fails() {
        let root = unique_temp_dir("herdr-tcc-unpinned-generation");
        let config_dir = root.join("config");
        let runtime_dir = config_dir.join("runtime");
        let gen_a = runtime_dir.join("generations/rust-a/herdr-mcp");
        let gen_b = runtime_dir.join("generations/rust-b/herdr-mcp");
        fs::create_dir_all(gen_a.parent().unwrap()).unwrap();
        fs::create_dir_all(gen_b.parent().unwrap()).unwrap();
        // macOS needs two fixtures whose signing identities really differ, so a stray
        // inspection shows up as a verifiable identity instead of the expected constant.
        #[cfg(target_os = "macos")]
        {
            fs::copy("/bin/ls", &gen_a).unwrap();
            fs::copy("/bin/cat", &gen_b).unwrap();
        }
        #[cfg(not(target_os = "macos"))]
        {
            fs::write(&gen_a, b"generation-a-binary").unwrap();
            fs::write(&gen_b, b"generation-b-binary").unwrap();
        }
        let current = runtime_dir.join("current");
        std::os::unix::fs::symlink(runtime_dir.join("generations/rust-a"), &current).unwrap();

        // A child process spawned here would be registered in the process-global child
        // registry, which any concurrently running test also writes, so this test observes
        // its own construction instead: the identity inspection count on this thread
        // (counted before the identity cache, on purpose) must not move. On non-macOS the
        // inspector returns a constant and can spawn nothing, so there is nothing to count.
        #[cfg(target_os = "macos")]
        let inspections_before = identity_inspection_count();
        let controller = HostTccController::new_for_host_in_with_resolver(
            &config_dir,
            "rust-test-unpinned",
            |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::InvalidFilename)),
        );

        // Construction started no child process, so it inspected no code identity.
        #[cfg(target_os = "macos")]
        assert_eq!(
            identity_inspection_count(),
            inspections_before,
            "construction inspected a code identity, which would fork codesign"
        );
        // The unresolvable target is kept as-is instead of being redirected or probed.
        assert_eq!(
            controller.target_path.as_deref(),
            Some(active_runtime_binary_path(&config_dir).as_path())
        );
        let created = controller
            .snapshot()
            .code_identity
            .clone()
            .expect("an unresolvable target still reports an (unverifiable) identity");
        #[cfg(target_os = "macos")]
        assert_eq!(created, RuntimeCodeIdentity::unsigned_or_unverifiable());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(created.mode, "not-applicable");

        // Recovery switches the mutable pointer to generation B before first use.
        fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink(runtime_dir.join("generations/rust-b"), &current).unwrap();

        // First use must still report the same unverifiable identity and never inspect
        // the switched pointer (or the kept target path) on the way there.
        let snapshot = controller.mark_pending_verification();
        assert_eq!(snapshot.code_identity.as_ref(), Some(&created));
        assert_eq!(
            controller.current_identity().cloned(),
            Some(created.clone())
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            identity_inspection_count(),
            inspections_before,
            "first use inspected a code identity instead of reporting the unverifiable constant"
        );

        let _ = fs::remove_dir_all(&root);
    }

    type GateSlot = Arc<Mutex<Option<Arc<TestGate>>>>;

    fn concurrent_controller(
        root: &Path,
        identity: Option<RuntimeCodeIdentity>,
        probe: Arc<dyn Fn() -> BoundedProbeOutcome + Send + Sync>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
        gates: &GateSlot,
    ) -> HostTccController {
        let gates = gates.clone();
        HostTccController::with_injected(
            true,
            root.join("config"),
            None,
            Some(managed_host_bundle_path(root)),
            crate::macos_privacy::STABLE_CODE_IDENTIFIER.to_owned(),
            9201,
            "tcc-concurrent".to_owned(),
            identity,
            HOST_TCC_PROBE_TTL_MS,
            probe,
            clock,
        )
        .with_before_probe_lock(Arc::new(move || {
            let gate = gates.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.wait();
            }
        }))
    }

    type Verification = std::thread::JoinHandle<RuntimeTccAuthSnapshot>;

    fn finish(handle: Verification) -> RuntimeTccAuthSnapshot {
        let deadline = std::time::Instant::now() + TEST_GATE_TIMEOUT;
        while !handle.is_finished() {
            assert!(std::time::Instant::now() < deadline, "verification stalled");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        handle.join().unwrap()
    }

    fn park_callers(
        controller: &Arc<HostTccController>,
        gates: &GateSlot,
        count: usize,
    ) -> (Arc<TestGate>, Vec<Verification>) {
        let gate = TestGate::new(count);
        *gates.lock().unwrap() = Some(gate.clone());
        let handles = (0..count)
            .map(|_| {
                let controller = controller.clone();
                std::thread::spawn(move || controller.verify_for_protected_exec())
            })
            .collect();
        gate.await_arrivals();
        *gates.lock().unwrap() = None;
        (gate, handles)
    }

    #[test]
    fn user_waiter_rechecks_grant_invalidated_before_publication() {
        check_stale_grant(false);
    }
    // The CLI pending writer only exists on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_waiter_rechecks_after_cli_pending_write_races_a_grant() {
        check_stale_grant(true);
    }
    fn check_stale_grant(cli: bool) {
        let root = unique_temp_dir("stale-grant");
        fs::create_dir_all(root.join("config")).unwrap();
        let gates = GateSlot::default();
        let publication = TestGate::new(1);
        let calls = Arc::new(AtomicU64::new(0));
        let controller = Arc::new(concurrent_controller(
            &root,
            Some(fake_adhoc_identity(
                "1111111111111111111111111111111111111111",
            )),
            {
                let calls = calls.clone();
                Arc::new(move || match calls.fetch_add(1, Ordering::SeqCst) {
                    1 => BoundedProbeOutcome::Granted,
                    _ => BoundedProbeOutcome::Denied,
                })
            },
            {
                let calls = calls.clone();
                let pause = std::sync::atomic::AtomicBool::new(true);
                let publication = publication.clone();
                Arc::new(move || {
                    // Pause after the grant probe returns, before the host publishes it.
                    if calls.load(Ordering::SeqCst) == 2 && pause.swap(false, Ordering::SeqCst) {
                        publication.wait();
                    }
                    1_700_000_000_000
                })
            },
            &gates,
        ));
        assert_eq!(controller.verify_now().probe, "denied");
        let (gate, mut waiters) = park_callers(&controller, &gates, 1);
        let forced = {
            let controller = controller.clone();
            std::thread::spawn(move || controller.verify_now())
        };
        publication.await_arrivals();
        if cli {
            #[cfg(target_os = "macos")]
            record_pending_verification(&root.join("config")).unwrap();
        } else {
            controller.mark_pending_verification();
        }
        publication.release();
        let stale = finish(forced);
        let receipt = read_persisted_runtime_tcc_auth(&root.join("config"))
            .unwrap()
            .unwrap();
        gate.release();
        let result = finish(waiters.pop().unwrap());
        assert!(!result.ready);
        assert_eq!(result.probe, "denied");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        if cli {
            assert!(stale.ready);
        } else {
            assert_eq!(stale.probe, "pending_verification");
            assert_eq!(receipt.probe, "pending_verification");
        }
        assert_eq!(
            read_persisted_runtime_tcc_auth(&root.join("config"))
                .unwrap()
                .unwrap()
                .probe,
            "denied"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_waiter_rechecks_changed_identity_and_expired_denial() {
        let root = unique_temp_dir("changed-identity");
        fs::create_dir_all(root.join("config")).unwrap();
        let gates = GateSlot::default();
        let now = Arc::new(AtomicU64::new(1_700_000_000_000));
        let calls = Arc::new(AtomicU64::new(0));
        let make = |hash| {
            let now = now.clone();
            let calls = calls.clone();
            Arc::new(concurrent_controller(
                &root,
                Some(fake_adhoc_identity(hash)),
                Arc::new(move || {
                    if calls.fetch_add(1, Ordering::SeqCst) == 2 {
                        BoundedProbeOutcome::Denied
                    } else {
                        BoundedProbeOutcome::Granted
                    }
                }),
                Arc::new(move || now.load(Ordering::SeqCst)),
                &gates,
            ))
        };
        assert!(
            make("1111111111111111111111111111111111111111")
                .verify_now()
                .ready
        );
        let controller = make("2222222222222222222222222222222222222222");
        for expected in ["identity_changed", "denied"] {
            let (gate, mut waiters) = park_callers(&controller, &gates, 1);
            assert_eq!(controller.verify_now().probe, expected);
            if expected == "denied" {
                now.fetch_add(HOST_TCC_PROBE_TTL_MS, Ordering::SeqCst);
            }
            gate.release();
            assert_eq!(finish(waiters.pop().unwrap()).probe, "host_verified");
            now.fetch_add(HOST_TCC_PROBE_TTL_MS, Ordering::SeqCst);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_expired_cache_misses_probe_independently_in_production_slot() {
        let root = unique_temp_dir("expired-fda");
        let gates = GateSlot::default();
        let now = Arc::new(AtomicU64::new(0));
        let calls = Arc::new(AtomicU64::new(0));
        let active = AtomicU64::new(0);
        let peak = Arc::new(AtomicU64::new(0));
        let controller = Arc::new(concurrent_controller(
            &root,
            None,
            {
                let calls = calls.clone();
                let peak = peak.clone();
                Arc::new(move || {
                    assert_eq!(
                        std::thread::current().name(),
                        Some(HOST_FDA_PROBE_THREAD_NAME)
                    );
                    peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    active.fetch_sub(1, Ordering::SeqCst);
                    if call == 9 {
                        BoundedProbeOutcome::Denied
                    } else {
                        BoundedProbeOutcome::Granted
                    }
                })
            },
            {
                let now = now.clone();
                Arc::new(move || now.load(Ordering::SeqCst))
            },
            &gates,
        ));
        assert!(std::ptr::eq(controller.probe_slot, &HOST_FDA_PROBE_SLOT));
        assert!(controller.verify_now().ready);
        now.store(HOST_TCC_PROBE_TTL_MS, Ordering::SeqCst);
        let (gate, handles) = park_callers(&controller, &gates, 8);
        gate.release();
        for handle in handles {
            assert!(finish(handle).ready);
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert!(controller.verify_for_protected_exec().ready);
        assert_eq!(calls.load(Ordering::SeqCst), 9);
        assert_eq!(controller.verify_now().probe, "denied");
        assert!(controller.verify_for_protected_exec().ready);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_spawn_failure_leaves_host_readiness_unknown() {
        let root = unique_temp_dir("spawn-failure");
        let controller = concurrent_controller(
            &root,
            None,
            Arc::new(|| {
                map_fda_probe_result(macos_permissions::ExclusiveProbeResult::SpawnFailed(
                    std::io::ErrorKind::WouldBlock.into(),
                ))
            }),
            Arc::new(|| 0),
            &GateSlot::default(),
        );
        let result = controller.verify_now();
        assert_eq!(result.authorization_state, TccAuthorizationState::Unknown);
        assert!(result.reason.unwrap().starts_with("probe_spawn_failed: "));
        assert!(!result.ready && !controller.is_ready_cached());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_grant_expires_at_the_time_the_state_lock_is_held() {
        let root = unique_temp_dir("locked-clock");
        let calls = AtomicU64::new(0);
        let controller = Arc::new_cyclic(|weak: &std::sync::Weak<HostTccController>| {
            let weak = weak.clone();
            concurrent_controller(
                &root,
                None,
                Arc::new(move || {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        BoundedProbeOutcome::Granted
                    } else {
                        BoundedProbeOutcome::Denied
                    }
                }),
                Arc::new(move || {
                    // Simulate expiry during lock acquisition. An early read still sees a fresh grant.
                    if weak.upgrade().unwrap().state.try_lock().is_err() {
                        HOST_TCC_PROBE_TTL_MS
                    } else {
                        0
                    }
                }),
                &GateSlot::default(),
            )
        });
        assert!(controller.verify_now().ready);
        assert!(!controller.is_ready_cached());
        assert_eq!(controller.verify_for_protected_exec().probe, "denied");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_waiting_caller_probes_instead_of_reusing_pending_verification_marker() {
        let root = unique_temp_dir("pending-after-publication");
        let gates = GateSlot::default();
        let outcome = Arc::new(Mutex::new(BoundedProbeOutcome::Denied));
        let controller = Arc::new(concurrent_controller(
            &root,
            Some(fake_adhoc_identity(
                "1111111111111111111111111111111111111111",
            )),
            {
                let outcome = outcome.clone();
                Arc::new(move || outcome.lock().unwrap().clone())
            },
            Arc::new(|| 1_700_000_000_000),
            &gates,
        ));
        let (gate, mut waiters) = park_callers(&controller, &gates, 1);
        assert_eq!(controller.verify_now().probe, "denied");
        assert_eq!(
            controller.mark_pending_verification().authorization_state,
            TccAuthorizationState::PendingVerification
        );
        *outcome.lock().unwrap() = BoundedProbeOutcome::Granted;
        gate.release();
        assert!(finish(waiters.pop().unwrap()).ready);
        assert_eq!(
            read_persisted_runtime_tcc_auth(&root.join("config"))
                .unwrap()
                .unwrap()
                .authorization_state,
            TccAuthorizationState::Granted
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Given a single isolated FDA probe slot whose active probe blocks past its budget
    /// When repeated sequential, forced, and concurrent calls arrive while parked and then the worker is released
    /// Then at most one worker thread is ever parked, callers immediately see timeout, and the slot recovers to `Granted` once released.
    #[test]
    fn user_timed_out_fda_probe_parks_single_thread_and_recovers_after_release() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        static TEST_FDA_SLOT: macos_permissions::ProbeSlot = macos_permissions::ProbeSlot::new();

        let root = unique_temp_dir("herdr-tcc1-timeout");
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();

        let budget = Arc::new(Mutex::new(Duration::ZERO));
        let barrier_slot = GateSlot::default();

        let started_probes = Arc::new(AtomicUsize::new(0));
        let in_flight_probes = Arc::new(AtomicUsize::new(0));
        let max_concurrent_probes = Arc::new(AtomicUsize::new(0));
        let parked = TestGate::new(1);
        let controller = Arc::new(
            concurrent_controller(
                &root,
                None,
                {
                    let started_probes = started_probes.clone();
                    let in_flight_probes = in_flight_probes.clone();
                    let max_concurrent_probes = max_concurrent_probes.clone();
                    let parked = parked.clone();
                    Arc::new(move || {
                        let call_idx = started_probes.fetch_add(1, Ordering::SeqCst) + 1;
                        let current = in_flight_probes.fetch_add(1, Ordering::SeqCst) + 1;
                        max_concurrent_probes.fetch_max(current, Ordering::SeqCst);

                        if call_idx == 1 {
                            parked.wait();
                        }
                        in_flight_probes.fetch_sub(1, Ordering::SeqCst);
                        BoundedProbeOutcome::Granted
                    })
                },
                Arc::new(|| 1_700_000_000_000),
                &barrier_slot,
            )
            .with_probe_slot(&TEST_FDA_SLOT)
            .with_probe_budget({
                let budget = budget.clone();
                Arc::new(move || *budget.lock().unwrap())
            }),
        );

        let first = controller.verify_for_protected_exec();
        assert_eq!(first.authorization_state, TccAuthorizationState::Required);
        assert!(!first.ready);
        assert_eq!(first.probe, "timeout");
        assert_eq!(first.reason.as_deref(), Some("tcc_probe_timed_out"));

        parked.await_arrivals();
        assert!(TEST_FDA_SLOT.is_parked());
        assert_eq!(started_probes.load(Ordering::SeqCst), 1);
        assert_eq!(in_flight_probes.load(Ordering::SeqCst), 1);

        // Restore full 2s budget so recovery probe won't spuriously time out; while
        // parked, subsequent sequential, forced, and concurrent calls must all see
        // `timeout` immediately without spawning another worker thread.
        *budget.lock().unwrap() = macos_permissions::PROBE_TIMEOUT;
        for _ in 0..3 {
            let repeated = controller.verify_for_protected_exec();
            assert!(!repeated.ready);
            assert_eq!(repeated.probe, "timeout");
        }
        let forced_while_parked = controller.verify_now();
        assert!(!forced_while_parked.ready);
        assert_eq!(forced_while_parked.probe, "timeout");

        let (parked_callers, handles) = park_callers(&controller, &barrier_slot, 4);
        parked_callers.release();
        for handle in handles {
            let snap = finish(handle);
            assert!(!snap.ready);
            assert_eq!(snap.probe, "timeout");
        }
        assert_eq!(started_probes.load(Ordering::SeqCst), 1);
        assert_eq!(in_flight_probes.load(Ordering::SeqCst), 1);
        assert_eq!(max_concurrent_probes.load(Ordering::SeqCst), 1);

        // Release parked worker and wait deterministically for the slot to return to Idle.
        parked.release();
        TEST_FDA_SLOT.wait_until_idle();
        assert!(!TEST_FDA_SLOT.is_parked());
        assert_eq!(in_flight_probes.load(Ordering::SeqCst), 0);

        let recovered = controller.verify_for_protected_exec();
        assert_eq!(
            recovered.authorization_state,
            TccAuthorizationState::Granted
        );
        assert!(recovered.ready);
        assert_eq!(recovered.probe, "host_verified");
        assert_eq!(started_probes.load(Ordering::SeqCst), 2);
        assert_eq!(max_concurrent_probes.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&root);
    }

    /// user routes git under macOS TCC | Given a protected `root` argument for
    /// `git` | When checked with and without an active `HostTccController` |
    /// Then `git` extracts `root`, gates only when the single-host controller
    /// is active, renews on expiry, refuses Denied, and leaves ordinary paths
    /// untouched.
    #[test]
    fn user_single_host_git_gate_applies_only_with_active_controller() {
        let _env_guard = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!(
            "herdr-tcc-git-gate-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        let home = root.join("home");
        let config_dir = root.join("config");
        fs::create_dir_all(home.join("Documents/repo")).unwrap();
        fs::create_dir_all(home.join("work/repo")).unwrap();
        fs::create_dir_all(&config_dir).unwrap();

        let protected_git_args = json!({
            "root": home.join("Documents/repo").to_string_lossy(),
            "action": "status",
        });
        let ordinary_git_args = json!({
            "root": home.join("work/repo").to_string_lossy(),
            "action": "status",
        });
        assert_eq!(
            fs_operation_target_path("git", &protected_git_args, &home),
            Some(home.join("Documents/repo"))
        );

        let denied_auth = build_snapshot(
            true,
            TccAuthorizationState::Required,
            None,
            None,
            Some("dev.herdr-mcp.host".to_owned()),
            None,
            None,
            None,
            "host_denied".to_owned(),
            None,
            Some("tcc_authorization_required".to_owned()),
            Some(TCC_GRANT_NEXT_STEP.to_owned()),
        );
        let refusal =
            gate_protected_root_fs_request(true, "git", &protected_git_args, &home, &denied_auth)
                .expect("protected git root must be refused when auth is not Granted");
        assert_eq!(refusal["code"], TCC_AUTHORIZATION_REQUIRED_CODE);
        assert_eq!(refusal["delivery_state"], "not_delivered");
        assert_eq!(refusal["operation"], "git");
        assert!(
            gate_protected_root_fs_request(true, "git", &ordinary_git_args, &home, &denied_auth)
                .is_none()
        );

        #[cfg(target_os = "macos")]
        {
            let prev_home = std::env::var_os("HOME");
            unsafe {
                std::env::set_var("HOME", &home);
            }
            assert!(
                check_protected_root_fs_request("git", &protected_git_args).is_none(),
                "legacy/no-controller git route must stay ungated"
            );
            assert!(
                check_protected_root_single_host_fs_git_request("git", &protected_git_args)
                    .is_none(),
                "single-host gate must be inactive without HostTccController"
            );

            let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let allow_probe = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let now_ms = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_000_000));
            let probes_c = probes.clone();
            let allow_c = allow_probe.clone();
            let now_c = now_ms.clone();
            let controller = Arc::new(HostTccController::with_injected(
                true,
                config_dir.clone(),
                None,
                Some(managed_host_bundle_path(&home)),
                "dev.herdr-mcp.host".to_owned(),
                std::process::id(),
                "test-boot".to_owned(),
                None,
                5_000,
                Arc::new(move || {
                    probes_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if allow_c.load(std::sync::atomic::Ordering::SeqCst) {
                        BoundedProbeOutcome::Granted
                    } else {
                        BoundedProbeOutcome::Denied
                    }
                }),
                Arc::new(move || now_c.load(std::sync::atomic::Ordering::Relaxed)),
            ));
            let _guard = HostTccActiveGuard::activate(controller);

            assert!(
                check_protected_root_single_host_fs_git_request("git", &ordinary_git_args)
                    .is_none()
            );
            assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 0);

            assert!(
                check_protected_root_single_host_fs_git_request("git", &protected_git_args)
                    .is_none()
            );
            assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);

            now_ms.fetch_add(6_000, std::sync::atomic::Ordering::Relaxed);
            allow_probe.store(false, std::sync::atomic::Ordering::SeqCst);
            let denied =
                check_protected_root_single_host_fs_git_request("git", &protected_git_args)
                    .expect("expired controller renewed into Denied must refuse protected git");
            assert_eq!(denied["code"], TCC_AUTHORIZATION_REQUIRED_CODE);
            assert_eq!(denied["delivery_state"], "not_delivered");
            assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);

            unsafe {
                match prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// user isolates test TCC guards across concurrent threads | Given an active
    /// `HostTccActiveGuard` and `InProcessTccGuard` created under `test_env::lock` |
    /// When an unrelated spawned thread queries `active_host_tcc`,
    /// `in_process_readonly_enabled`, and `is_managed_host_tcc_active` vs a
    /// worker thread adopting the owner's `LockToken` | Then the unrelated
    /// thread sees none of them active while the adopting worker sees all active.
    #[test]
    fn user_host_and_in_process_tcc_guards_are_scoped_to_test_env_owner() {
        let _env_guard = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!(
            "herdr-tcc-scope-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let controller = Arc::new(HostTccController::with_injected(
            true,
            config_dir,
            None,
            None,
            "dev.herdr-mcp.host".to_owned(),
            std::process::id(),
            "scope-test".to_owned(),
            None,
            5_000,
            Arc::new(|| BoundedProbeOutcome::Granted),
            Arc::new(|| 1_700_000_000_000),
        ));
        let _host_guard = HostTccActiveGuard::activate(controller);
        let _tcc_guard = crate::tcc_broker::InProcessTccGuard::activate();
        assert!(active_host_tcc().is_some());
        assert!(crate::tcc_broker::in_process_readonly_enabled());
        assert!(is_managed_host_tcc_active());

        let token = crate::test_env::lock_token_if_owned();
        let (stranger_host, stranger_in_proc, stranger_managed) = std::thread::spawn(|| {
            (
                active_host_tcc().is_some(),
                crate::tcc_broker::in_process_readonly_enabled(),
                is_managed_host_tcc_active(),
            )
        })
        .join()
        .unwrap();
        assert!(!stranger_host);
        assert!(!stranger_in_proc);
        assert!(!stranger_managed);

        let (adopted_host, adopted_in_proc, adopted_managed) = std::thread::spawn(move || {
            let _adopted = crate::test_env::adopt_lock_token(token);
            (
                active_host_tcc().is_some(),
                crate::tcc_broker::in_process_readonly_enabled(),
                is_managed_host_tcc_active(),
            )
        })
        .join()
        .unwrap();
        assert!(adopted_host);
        assert!(adopted_in_proc);
        assert!(adopted_managed);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[should_panic(
        expected = "HostTccActiveGuard::activate requires holding or adopting crate::test_env::lock()"
    )]
    fn user_host_tcc_active_guard_panics_when_activated_without_test_env_lock() {
        let controller = Arc::new(HostTccController::with_injected(
            true,
            std::env::temp_dir().join("herdr-tcc-guard-panic-unused"),
            None,
            None,
            "dev.herdr-mcp.host".to_owned(),
            std::process::id(),
            "panic-test".to_owned(),
            None,
            5_000,
            Arc::new(|| BoundedProbeOutcome::Granted),
            Arc::new(|| 1_700_000_000_000),
        ));
        let _guard = HostTccActiveGuard::activate(controller);
    }

    #[test]
    fn user_host_tcc_active_guard_panic_leaves_owner_slot_and_lock_intact() {
        let env_guard = crate::test_env::lock();
        let make_controller = |boot_id: &str| {
            Arc::new(HostTccController::with_injected(
                true,
                std::env::temp_dir().join(format!("herdr-tcc-guard-panic-{boot_id}")),
                None,
                None,
                "dev.herdr-mcp.host".to_owned(),
                std::process::id(),
                boot_id.to_owned(),
                None,
                5_000,
                Arc::new(|| BoundedProbeOutcome::Granted),
                Arc::new(|| 1_700_000_000_000),
            ))
        };
        let owner_controller = make_controller("owner");
        let stranger_controller = make_controller("stranger");
        let worker_controller = make_controller("worker");
        let stale_controller = make_controller("stale");

        let owner_guard = HostTccActiveGuard::activate(owner_controller.clone());

        let stranger_err = std::thread::spawn(move || {
            let _guard = HostTccActiveGuard::activate(stranger_controller);
        })
        .join()
        .expect_err("stranger thread activating HostTccActiveGuard must panic");
        let panic_msg = if let Some(s) = stranger_err.downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = stranger_err.downcast_ref::<String>() {
            s.clone()
        } else {
            String::new()
        };
        assert!(
            panic_msg.contains(
                "HostTccActiveGuard::activate requires holding or adopting crate::test_env::lock()"
            ),
            "unexpected panic message: {panic_msg}"
        );

        assert!(!ACTIVE_HOST_TCC.is_poisoned());
        let active = active_host_tcc().expect("owner controller must remain active");
        assert!(Arc::ptr_eq(&active, &owner_controller));

        let token = crate::test_env::lock_token_if_owned();
        assert!(token.is_some());

        std::thread::spawn(move || {
            let _adopted = crate::test_env::adopt_lock_token(token);
            let worker_guard = HostTccActiveGuard::activate(worker_controller.clone());
            let worker_active = active_host_tcc().expect("adopted worker must observe its guard");
            assert!(Arc::ptr_eq(&worker_active, &worker_controller));
            drop(worker_guard);
        })
        .join()
        .expect("adopted worker must succeed");

        let restored = active_host_tcc().expect("owner controller must be restored on worker drop");
        assert!(Arc::ptr_eq(&restored, &owner_controller));

        drop(owner_guard);
        drop(env_guard);

        let stale_res = std::thread::spawn(move || {
            let _stale = crate::test_env::adopt_lock_token(token);
            assert!(_stale.is_none());
            let _guard = HostTccActiveGuard::activate(stale_controller);
        })
        .join();
        assert!(
            stale_res.is_err(),
            "stale lock token after TestEnvGuard drop must panic"
        );
    }
}
