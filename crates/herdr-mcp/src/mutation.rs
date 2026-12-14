use crate::fs_security;
use crate::projects::ProjectTopology;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct MutationPolicy {
    readonly: bool,
    write_roots: Vec<PathBuf>,
}

/// The global readonly gate.
///
/// `HERDR_MCP_READONLY` is process-wide state, so a unit test must never rely on
/// it: Rust runs test modules concurrently in one process, and any window in
/// which one test sets the variable turns an unrelated test's write into
/// `readonly_mode` (CI:
/// `hm::tests::hm_cross_device_edge_write_main_path_run_send_keys_delivered`).
/// A test therefore declares the gate for itself with `test_env::readonly`, and
/// the process environment is read only by the test that holds the crate-wide
/// env guard. Every real process keeps reading the operator's environment.
pub(crate) fn readonly_mode() -> bool {
    #[cfg(test)]
    {
        if let Some(declared) = crate::test_env::readonly_declaration() {
            return declared;
        }
        // Only the test that holds the crate-wide env guard may read the
        // process environment; every other test sees an open gate, so no
        // concurrent test's env window can turn a write into `readonly_mode`.
        if !crate::test_env::lock_is_owned_by_current_test() {
            return false;
        }
        readonly_from_env_value(env::var("HERDR_MCP_READONLY").ok().as_deref())
    }
    #[cfg(not(test))]
    {
        readonly_from_env_value(env::var("HERDR_MCP_READONLY").ok().as_deref())
    }
}

/// The operator contract: exactly `HERDR_MCP_READONLY=1` closes the gate.
fn readonly_from_env_value(value: Option<&str>) -> bool {
    value == Some("1")
}

fn parse_write_roots(raw: &str) -> Vec<PathBuf> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn write_roots_from_env() -> Vec<PathBuf> {
    #[cfg(test)]
    {
        if let Some(declared) = crate::test_env::write_roots_declaration() {
            return declared;
        }
        if !crate::test_env::lock_is_owned_by_current_test() {
            return Vec::new();
        }
        env::var("HERDR_MCP_WRITE_ROOTS")
            .map(|raw| parse_write_roots(&raw))
            .unwrap_or_default()
    }
    #[cfg(not(test))]
    {
        env::var("HERDR_MCP_WRITE_ROOTS")
            .map(|raw| parse_write_roots(&raw))
            .unwrap_or_default()
    }
}

impl MutationPolicy {
    pub fn from_env() -> Self {
        let readonly = readonly_mode();
        let write_roots = write_roots_from_env();
        Self {
            readonly,
            write_roots,
        }
    }

    #[cfg(test)]
    fn new(readonly: bool, write_roots: Vec<PathBuf>) -> Self {
        Self {
            readonly,
            write_roots,
        }
    }
}

/// Busy-agent gate that reuses a routing topology already derived for this
/// request (same snapshot identity as managed-root validation).
pub fn check_with_topology(
    snapshot: &Value,
    topology: &ProjectTopology,
    root: &Path,
    confirm_busy: bool,
) -> Result<Vec<Value>, Value> {
    check_with_policy_and_topology(
        snapshot,
        topology,
        root,
        confirm_busy,
        &MutationPolicy::from_env(),
    )
}

pub fn check_global(action: &str) -> Result<(), Value> {
    check_global_with_policy(action, &MutationPolicy::from_env())
}

#[cfg(test)]
thread_local! {
    pub(crate) static TIMEOUT_PROBE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

// Bound the entire filesystem operation, including ancestor walks and metadata.
pub(crate) fn probe_mutation_path<T: Send + 'static>(
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    #[cfg(test)]
    if let Some(on_timeout) = TIMEOUT_PROBE.take() {
        on_timeout();
        return None;
    }
    #[cfg(any(target_os = "macos", test))]
    {
        use crate::macos_permissions::{
            ExclusiveProbeResult, ProbeSlot, run_exclusive_probe_bounded_named,
        };
        static SLOT: ProbeSlot = ProbeSlot::new();
        match run_exclusive_probe_bounded_named(
            &SLOT,
            "mutation-path",
            std::time::Duration::from_millis(500),
            probe,
        ) {
            ExclusiveProbeResult::Completed(value) => Some(value),
            ExclusiveProbeResult::TimedOut | ExclusiveProbeResult::SpawnFailed(_) => None,
        }
    }
    #[cfg(not(any(target_os = "macos", test)))]
    Some(probe())
}

/// Apply explicitly configured write roots to an already-resolved text target.
/// Relative roots resolve from process CWD; text targets resolve from HOME.
/// Empty values are unrestricted; comma-only values are invalid, while empty
/// entries alongside real roots are ignored for compatibility.
/// This path-based check does not prevent concurrent filesystem path swaps.
pub fn check_text_write_root(target: &Path) -> Result<(), Value> {
    let roots = match env::var("HERDR_MCP_WRITE_ROOTS") {
        Ok(roots) if roots.trim().is_empty() => return Ok(()),
        Ok(roots) => roots,
        Err(env::VarError::NotPresent) => return Ok(()),
        Err(env::VarError::NotUnicode(_)) => return Err(invalid_text_write_roots()),
    };
    let target = target.to_owned();
    probe_mutation_path(move || check_configured_text_roots(&roots, &target))
        .ok_or_else(invalid_text_write_roots)?
}

fn check_configured_text_roots(roots: &str, target: &Path) -> Result<(), Value> {
    let mut configured = false;
    let mut allowed = false;
    for root in roots
        .split(',')
        .map(str::trim)
        .filter(|root| !root.is_empty())
    {
        configured = true;
        let canonical =
            fs::canonicalize(Path::new(root)).map_err(|_| invalid_text_write_roots())?;
        if !canonical.is_dir() {
            return Err(invalid_text_write_roots());
        }
        allowed |= fs_security::path_within(&canonical, target);
    }
    if !configured {
        return Err(invalid_text_write_roots());
    }
    if !allowed {
        return Err(json!({
            "ok": false,
            "reason": "root_not_whitelisted",
            "hint": "target is outside HERDR_MCP_WRITE_ROOTS",
        }));
    }
    Ok(())
}

fn invalid_text_write_roots() -> Value {
    json!({
        "ok": false,
        "reason": "invalid_write_roots",
        "hint": "HERDR_MCP_WRITE_ROOTS entries must resolve to existing directories",
    })
}

fn check_global_with_policy(action: &str, policy: &MutationPolicy) -> Result<(), Value> {
    if policy.readonly {
        return Err(json!({
            "ok": false,
            "reason": "readonly_mode",
            "action": action,
            "hint": "HERDR_MCP_READONLY=1 — all mutating operations are disabled",
        }));
    }
    Ok(())
}

/// Resolve working agents for a project root from an already-derived topology.
pub fn working_agents_from(
    topology: &ProjectTopology,
    snapshot: &Value,
    root: &Path,
) -> Vec<Value> {
    let mut working = working_agent_entries(topology, snapshot, root)
        .into_iter()
        .filter_map(|agent| {
            let pane = agent.get("pane_id").and_then(Value::as_str)?;
            Some(json!({
                "pane": pane,
                "agent": agent.get("agent").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect::<Vec<_>>();
    working.sort_by(|left, right| {
        left.get("pane")
            .and_then(Value::as_str)
            .cmp(&right.get("pane").and_then(Value::as_str))
    });
    working
}

fn working_agent_entries<'a>(
    topology: &ProjectTopology,
    snapshot: &'a Value,
    root: &Path,
) -> Vec<&'a Value> {
    let pane_ids = topology
        .projects
        .get(root)
        .map(|project| project.pane_ids.iter().cloned().collect::<HashSet<_>>())
        .unwrap_or_default();
    snapshot
        .get("agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|agent| {
            let status = agent
                .get("agent_status")
                .and_then(Value::as_str)
                .or_else(|| agent.get("status").and_then(Value::as_str));
            if status != Some("working") {
                return false;
            }
            agent
                .get("pane_id")
                .and_then(Value::as_str)
                .is_some_and(|pane| pane_ids.contains(pane))
        })
        .collect()
}

fn explicitly_read_only_agent(agent: &Value) -> bool {
    agent.get("read_only").and_then(Value::as_bool) == Some(true)
        || agent.get("intent").and_then(Value::as_str) == Some("read_only")
}

fn busy_kind_for_working_agents(
    topology: &ProjectTopology,
    snapshot: &Value,
    root: &Path,
) -> &'static str {
    let working = working_agent_entries(topology, snapshot, root);
    if !working.is_empty() && working.into_iter().all(explicitly_read_only_agent) {
        "readers_only"
    } else {
        // An active agent without an explicit read-only declaration may be
        // writing. Unknown activity is therefore classified conservatively.
        "writers"
    }
}

fn check_with_policy_and_topology(
    snapshot: &Value,
    topology: &ProjectTopology,
    root: &Path,
    confirm_busy: bool,
    policy: &MutationPolicy,
) -> Result<Vec<Value>, Value> {
    if policy.readonly {
        return Err(json!({
            "ok": false,
            "reason": "readonly_mode",
            "hint": "HERDR_MCP_READONLY=1 — all mutating operations are disabled",
        }));
    }

    if !policy.write_roots.is_empty() {
        let target = root.to_owned();
        let roots = policy.write_roots.clone();
        // An entry that cannot be resolved grants nothing but must not hide later entries.
        let allowed = probe_mutation_path(move || {
            fs::canonicalize(target).is_ok_and(|target| {
                roots.iter().any(|base| {
                    fs::canonicalize(base)
                        .is_ok_and(|base| fs_security::path_within(&base, &target))
                })
            })
        })
        .unwrap_or(false);
        if !allowed {
            return Err(json!({
                "ok": false,
                "reason": "root_not_whitelisted",
                "root": root.to_string_lossy(),
                "write_roots": policy.write_roots.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
                "hint": "add this root to HERDR_MCP_WRITE_ROOTS, or unset it to allow all managed roots",
            }));
        }
    }

    let working = working_agents_from(topology, snapshot, root);

    if !working.is_empty() && !confirm_busy {
        return Err(json!({
            "ok": false,
            "reason": "agent_working",
            "root": root.to_string_lossy(),
            "working": working,
            "busy_kind": busy_kind_for_working_agents(topology, snapshot, root),
            "hint": "A project agent is active; confirm_busy=true acknowledges concurrent modification risk, or the operation can run after the agent settles.",
        }));
    }
    Ok(working)
}

#[cfg(test)]
fn check_with_policy(
    snapshot: &Value,
    root: &Path,
    confirm_busy: bool,
    policy: &MutationPolicy,
) -> Result<Vec<Value>, Value> {
    let topology = crate::projects::derive_routing(snapshot);
    check_with_policy_and_topology(snapshot, &topology, root, confirm_busy, policy)
}

#[derive(Debug, Clone)]
pub struct AtomicStage {
    pub path: PathBuf,
    pub content: Option<Vec<u8>>,
}

impl AtomicStage {
    pub fn write(path: PathBuf, content: Vec<u8>) -> Self {
        Self {
            path,
            content: Some(content),
        }
    }

    pub fn delete(path: PathBuf) -> Self {
        Self {
            path,
            content: None,
        }
    }
}

/// Failure of an atomic commit. `rollback_failed` is a structured signal —
/// not a substring callers must sniff — that staged mutations may be
/// partially applied because undoing them errored too, so a retry without
/// inspecting the tree is unsafe.
#[derive(Debug)]
pub struct AtomicCommitError {
    pub message: String,
    pub rollback_failed: bool,
}

impl AtomicCommitError {
    fn clean(message: String) -> Self {
        Self {
            message,
            rollback_failed: false,
        }
    }
}

impl std::fmt::Display for AtomicCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AtomicCommitError {}

pub fn atomic_write(path: &Path, content: &[u8]) -> Result<(), AtomicCommitError> {
    commit_atomic(&[AtomicStage::write(path.to_path_buf(), content.to_vec())])
}

pub fn commit_atomic(stages: &[AtomicStage]) -> Result<(), AtomicCommitError> {
    commit_atomic_inner(stages, None)
}

fn commit_atomic_inner(
    stages: &[AtomicStage],
    fail_after: Option<usize>,
) -> Result<(), AtomicCommitError> {
    if stages.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    for stage in stages {
        if !seen.insert(stage.path.clone()) {
            return Err(AtomicCommitError::clean(format!(
                "duplicate atomic target: {}",
                stage.path.display()
            )));
        }
        let parent = stage.path.parent().ok_or_else(|| {
            AtomicCommitError::clean(format!("target has no parent: {}", stage.path.display()))
        })?;
        if !parent.is_dir() {
            return Err(AtomicCommitError::clean(format!(
                "target parent is not a directory: {}",
                parent.display()
            )));
        }
        if stage.path.is_dir() {
            return Err(AtomicCommitError::clean(format!(
                "atomic file stage cannot target a directory: {}",
                stage.path.display()
            )));
        }
        if stage.content.is_none() && !stage.path.is_file() {
            return Err(AtomicCommitError::clean(format!(
                "delete target does not exist as a file: {}",
                stage.path.display()
            )));
        }
    }

    let transaction = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut prepared = Vec::<(PathBuf, PathBuf)>::new();
    for (index, stage) in stages.iter().enumerate() {
        let Some(content) = &stage.content else {
            continue;
        };
        let parent = stage.path.parent().expect("validated parent");
        let name = stage
            .path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                AtomicCommitError::clean(format!(
                    "target has invalid filename: {}",
                    stage.path.display()
                ))
            })?;
        let temporary = parent.join(format!(".{name}.herdr-mcp-{transaction}-{index}.tmp"));
        let previous_permissions = fs::metadata(&stage.path)
            .ok()
            .map(|metadata| metadata.permissions());
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) => {
                cleanup_prepared(&prepared);
                return Err(AtomicCommitError::clean(format!(
                    "cannot create temporary file: {error}"
                )));
            }
        };
        if let Some(permissions) = previous_permissions
            && let Err(error) = file.set_permissions(permissions)
        {
            let _ = fs::remove_file(&temporary);
            cleanup_prepared(&prepared);
            return Err(AtomicCommitError::clean(format!(
                "cannot preserve target permissions: {error}"
            )));
        }
        if let Err(error) = file.write_all(content).and_then(|_| file.sync_all()) {
            let _ = fs::remove_file(&temporary);
            cleanup_prepared(&prepared);
            return Err(AtomicCommitError::clean(format!(
                "cannot prepare atomic file: {error}"
            )));
        }
        drop(file);
        prepared.push((stage.path.clone(), temporary));
    }

    let mut backups = Vec::<(PathBuf, PathBuf)>::new();
    let mut created = Vec::<PathBuf>::new();
    let apply_result = (|| -> Result<(), String> {
        for (index, stage) in stages.iter().enumerate() {
            let existed = stage.path.exists();
            if existed {
                let parent = stage.path.parent().expect("validated parent");
                let name = stage
                    .path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| {
                        format!("target has invalid filename: {}", stage.path.display())
                    })?;
                let backup = parent.join(format!(".{name}.herdr-mcp-{transaction}-{index}.bak"));
                if backup.exists() {
                    return Err(format!(
                        "atomic backup path already exists: {}",
                        backup.display()
                    ));
                }
                fs::rename(&stage.path, &backup).map_err(|error| {
                    format!("cannot stage backup for {}: {error}", stage.path.display())
                })?;
                backups.push((stage.path.clone(), backup));
            } else if stage.content.is_none() {
                return Err(format!(
                    "delete target disappeared: {}",
                    stage.path.display()
                ));
            }

            if stage.content.is_some() {
                let temporary = prepared
                    .iter()
                    .find(|(path, _)| path == &stage.path)
                    .map(|(_, temporary)| temporary)
                    .ok_or_else(|| format!("missing prepared file for {}", stage.path.display()))?;
                fs::rename(temporary, &stage.path).map_err(|error| {
                    format!("cannot activate {}: {error}", stage.path.display())
                })?;
                if !existed {
                    created.push(stage.path.clone());
                }
            }
            if fail_after == Some(index) {
                return Err(format!(
                    "injected atomic commit failure after stage {index}"
                ));
            }
        }
        Ok(())
    })();

    if let Err(error) = apply_result {
        let mut rollback_errors = Vec::new();
        for path in created.iter().rev() {
            if path.exists()
                && let Err(rollback_error) = fs::remove_file(path)
            {
                rollback_errors.push(format!("remove {}: {rollback_error}", path.display()));
            }
        }
        for (path, backup) in backups.iter().rev() {
            if path.exists()
                && let Err(rollback_error) = fs::remove_file(path)
            {
                rollback_errors.push(format!("clear {}: {rollback_error}", path.display()));
                continue;
            }
            if backup.exists()
                && let Err(rollback_error) = fs::rename(backup, path)
            {
                rollback_errors.push(format!("restore {}: {rollback_error}", path.display()));
            }
        }
        cleanup_prepared(&prepared);
        return Err(if rollback_errors.is_empty() {
            AtomicCommitError::clean(error)
        } else {
            AtomicCommitError {
                message: format!("{error}; rollback errors: {}", rollback_errors.join("; ")),
                rollback_failed: true,
            }
        });
    }

    cleanup_prepared(&prepared);
    for (_, backup) in backups {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

fn cleanup_prepared(prepared: &[(PathBuf, PathBuf)]) {
    for (_, temporary) in prepared {
        let _ = fs::remove_file(temporary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_REPO_ID: AtomicU64 = AtomicU64::new(0);

    fn repo() -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_REPO_ID.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "herdr-mcp-mutation-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        root
    }

    fn snapshot(root: &Path, working: bool) -> Value {
        json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": if working {
                vec![json!({"agent": "pi", "pane_id": "w1:p1", "workspace_id": "w1", "cwd": root, "agent_status": "working"})]
            } else {
                vec![]
            }
        })
    }

    /// user operator | Given the operator's environment | When the readonly
    /// gate parses `HERDR_MCP_READONLY` | Then only the literal `1` closes it.
    #[test]
    fn user_only_the_literal_one_env_value_closes_the_readonly_gate() {
        assert!(super::readonly_from_env_value(Some("1")));
        for open in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
            assert!(
                !super::readonly_from_env_value(open),
                "{open:?} must not close the readonly gate"
            );
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn policy_enforces_readonly_write_roots_and_busy_agents() {
        let root = repo();
        let snap = snapshot(&root, true);
        let readonly = MutationPolicy::new(true, vec![]);
        assert_eq!(
            check_with_policy(&snap, &root, false, &readonly).unwrap_err()["reason"],
            "readonly_mode"
        );

        let other = root.with_file_name(format!(
            "{}-other",
            root.file_name().unwrap().to_string_lossy()
        ));
        fs::create_dir_all(&other).unwrap();
        let restricted = MutationPolicy::new(false, vec![other.clone()]);
        assert_eq!(
            check_with_policy(&snap, &root, false, &restricted).unwrap_err()["reason"],
            "root_not_whitelisted"
        );

        let allowed = MutationPolicy::new(false, vec![root.clone()]);
        assert_eq!(
            check_with_policy(&snap, &root, false, &allowed).unwrap_err()["reason"],
            "agent_working"
        );
        // An unresolvable whitelist entry listed first must not hide a later valid root.
        let missing = other.join("deleted-worktree");
        let missing_first = MutationPolicy::new(false, vec![missing, root.clone()]);
        assert_eq!(
            check_with_policy(&snap, &root, false, &missing_first).unwrap_err()["reason"],
            "agent_working"
        );
        assert_eq!(
            check_with_policy(&snap, &root, false, &allowed).unwrap_err()["busy_kind"],
            "writers"
        );
        let forced = check_with_policy(&snap, &root, true, &allowed).unwrap();
        assert_eq!(forced.len(), 1);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(other).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn explicit_read_only_agent_activity_is_classified_as_readers_only() {
        let root = repo();
        let mut snap = snapshot(&root, true);
        snap["agents"][0]["intent"] = json!("read_only");
        let policy = MutationPolicy::new(false, vec![]);
        let error = check_with_policy(&snap, &root, false, &policy).unwrap_err();
        assert_eq!(error["reason"], "agent_working");
        assert_eq!(error["busy_kind"], "readers_only");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn mutation_gate_reuses_one_routing_derive_for_validate_and_busy_check() {
        let root = repo();
        let file = root.join("src.txt");
        fs::write(&file, "hello").unwrap();
        let snap = snapshot(&root, false);
        let policy = MutationPolicy::new(false, vec![]);

        crate::projects::reset_derive_routing_call_count();
        let _ = fs_security::validate_existing(&snap, file.to_str().unwrap()).unwrap();
        let _ = check_with_policy(&snap, &root, false, &policy).unwrap();
        assert_eq!(
            crate::projects::derive_routing_call_count(),
            2,
            "separate validate+check still derives twice"
        );

        crate::projects::reset_derive_routing_call_count();
        let topology = crate::projects::derive_routing(&snap);
        let validated = fs_security::validate_existing_validated_with_topology(
            &topology,
            file.to_str().unwrap(),
        )
        .unwrap();
        let working = check_with_topology(&snap, &topology, &validated.root, false).unwrap();
        assert!(working.is_empty());
        assert_eq!(
            crate::projects::derive_routing_call_count(),
            1,
            "shared topology must resolve managed root identity once per request"
        );

        fs::remove_dir_all(root).unwrap();
    }

    /// Given an `HERDR_MCP_WRITE_ROOTS` whitelist
    /// When a root reaches it through a symlink or a `..` component
    /// Then containment is decided on the resolved real path, so neither escape
    /// inherits the whitelisted base's authority.
    ///
    /// This locks the canonical-containment behaviour: a pending macOS consent
    /// prompt may make this check fail closed, but it must never fall back to a
    /// raw string-prefix comparison.
    #[cfg(unix)]
    #[test]
    fn write_root_whitelist_denies_symlink_and_dotdot_escapes() {
        use std::os::unix::fs::symlink;

        let allowed = repo();
        let outside = allowed.with_file_name(format!(
            "{}-outside",
            allowed.file_name().unwrap().to_string_lossy()
        ));
        fs::create_dir_all(&outside).unwrap();
        let escape = allowed.join("escape");
        symlink(&outside, &escape).unwrap();
        let inside = allowed.join("child");
        fs::create_dir_all(&inside).unwrap();
        let policy = MutationPolicy::new(false, vec![allowed.clone()]);
        let topology = crate::projects::ProjectTopology::default();
        let check = |root: &Path| {
            check_with_policy_and_topology(&json!({}), &topology, root, false, &policy)
        };

        assert_eq!(
            check(&escape).unwrap_err()["reason"],
            "root_not_whitelisted",
            "a symlinked root must not borrow the whitelisted base"
        );

        let dotted = allowed.join("..").join(outside.file_name().unwrap());
        assert_eq!(
            check(&dotted).unwrap_err()["reason"],
            "root_not_whitelisted",
            "a `..` spelling must be resolved, not prefix-matched"
        );

        // The same whitelist still admits a real child of the base.
        assert!(check(&inside).is_ok());

        fs::remove_dir_all(allowed).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn global_gate_only_applies_readonly_not_write_roots() {
        let readonly = MutationPolicy::new(true, vec![PathBuf::from("/tmp/only")]);
        let denied = check_global_with_policy("herdr_prompt", &readonly).unwrap_err();
        assert_eq!(denied["reason"], "readonly_mode");
        assert_eq!(denied["action"], "herdr_prompt");

        let writable = MutationPolicy::new(false, vec![PathBuf::from("/tmp/only")]);
        assert!(check_global_with_policy("herdr_prompt", &writable).is_ok());
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn multi_file_atomic_commit_rolls_back_partial_apply() {
        let root = repo();
        let existing = root.join("existing.txt");
        let created = root.join("created.txt");
        fs::write(&existing, "original").unwrap();
        let stages = vec![
            AtomicStage::write(existing.clone(), b"replaced".to_vec()),
            AtomicStage::write(created.clone(), b"created".to_vec()),
        ];
        let error = commit_atomic_inner(&stages, Some(1)).unwrap_err();
        assert!(error.message.contains("injected atomic commit failure"));
        assert!(!error.rollback_failed);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original");
        assert!(!created.exists());
        assert!(
            !fs::read_dir(&root)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.contains(".herdr-mcp-")
                        && (name.ends_with(".tmp") || name.ends_with(".bak"))
                })
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires git CLI in PATH (not installed on Windows runner; follow-up: install Git for Windows on runner or run on windows-2025 CI)"
    )]
    fn atomic_write_replaces_without_partial_content() {
        let root = repo();
        let file = root.join("file.txt");
        fs::write(&file, "before").unwrap();
        atomic_write(&file, b"after").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "after");
        assert!(
            !fs::read_dir(&root)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".herdr-mcp-"))
        );
        fs::remove_dir_all(root).unwrap();
    }
}
