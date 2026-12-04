//! Project roots contributed by the single admitted local Core endpoint.
//!
//! Each file request re-reads `terminal.list`. A terminal contributes a
//! directory only when it is live, positively local, and both `cwd` fields
//! canonicalize to the same real directory. Workspace membership is not
//! derived here: path reads do not need it, and the Herdr App layout unlock
//! is not proven, so labels are never consulted.

use crate::projects;
use crate::prompt::PromptRegistry;
use crate::runtime_adapter::HerdrCoreClient;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// A spawn whose receipt never came back. New terminals whose proven cwd is
/// inside `cwd` and whose `created_ms` is not strictly older than `since_ms`
/// do not contribute a root. Older terminals and other directories still do.
#[derive(Debug, Clone)]
pub(crate) struct SpawnGap {
    pub cwd: PathBuf,
    pub since_ms: u64,
}

/// Snapshot the file tools and the TCC broker already know how to validate.
///
/// Failure to list terminals or to read creation receipts refuses the request.
/// An empty eligible set is a successful snapshot with no roots.
pub fn fs_snapshot(client: &HerdrCoreClient, prompt: &PromptRegistry) -> Result<Value, Value> {
    let listed = client.list_terminals_for_topology()?;
    let (excluded, gaps) = prompt
        .runtime_core_terminal_ownership()
        .map_err(|message| {
            json!({
                "ok": false,
                "code": "core_topology_unproven",
                "operation": "terminal.list",
                "runtime_backend": "herdr-core",
                "fallback_allowed": false,
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": message,
            })
        })?;
    let (cwds, agents) = proven_local_topology(&listed, &excluded, &gaps);
    Ok(projects::proven_cwd_broker_snapshot_with_agents(
        &cwds, &agents,
    ))
}

/// Directories a Core `terminal.list` result may contribute.
///
/// `excluded_addresses` come from runtime creation receipts (and their
/// recorded children via `parent`). Labels are ignored, including a managed
/// label on a terminal this runtime did not create.
#[cfg(test)]
pub(crate) fn proven_local_cwds(
    list_result: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Vec<(String, PathBuf)> {
    let Some(terminals) = list_result.get("terminals").and_then(Value::as_array) else {
        return Vec::new();
    };
    eligible_local_terminals(terminals, excluded_addresses, gaps)
        .into_iter()
        .map(|(pane_id, cwd, _real, _working)| (pane_id, cwd))
        .collect()
}

fn proven_local_topology(
    list_result: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> (Vec<(String, PathBuf)>, Vec<Value>) {
    let Some(terminals) = list_result.get("terminals").and_then(Value::as_array) else {
        return (Vec::new(), Vec::new());
    };
    let eligible = eligible_local_terminals(terminals, excluded_addresses, gaps);
    let mut eligible_addrs = BTreeSet::new();
    let mut cwds = Vec::with_capacity(eligible.len());
    let mut agents = Vec::new();
    for (pane_id, cwd, _real, working_agent) in &eligible {
        if let Some(addr) = pane_id.strip_prefix("core:") {
            eligible_addrs.insert(addr.to_owned());
        }
        cwds.push((pane_id.clone(), cwd.clone()));
        if let Some(agent_row) = working_agent {
            agents.push(agent_row.clone());
        }
    }
    if eligible.is_empty() {
        return (cwds, agents);
    }
    // A runtime-owned or spawn-gap terminal never contributes a new root, but
    // when it is actively working inside a root already proven by an eligible
    // terminal, surface it to `mutation::check_with_topology` so writes still
    // see the busy agent. Binding it to the eligible terminal's own cwd keeps
    // the derived root set byte-for-byte identical.
    for terminal in terminals {
        let Some(address) = local_live_address(terminal) else {
            continue;
        };
        if eligible_addrs.contains(address) || !core_terminal_is_working(terminal) {
            continue;
        }
        if !foreground_pid_is_local(terminal) {
            continue;
        }
        let Some(terminal_cwd) = terminal.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let Some(foreground_cwd) = terminal.pointer("/foreground/cwd").and_then(Value::as_str)
        else {
            continue;
        };
        let Some(real) = same_real_directory(Path::new(terminal_cwd), Path::new(foreground_cwd))
        else {
            continue;
        };
        let Some((_, eligible_cwd, _, _)) = eligible
            .iter()
            .find(|(_, _, eligible_real, _)| same_root_scope(&real, eligible_real))
        else {
            continue;
        };
        let pane_id = format!("core:{address}");
        cwds.push((pane_id.clone(), eligible_cwd.clone()));
        agents.push(working_agent_row(&pane_id, terminal));
    }
    (cwds, agents)
}

fn eligible_local_terminals(
    terminals: &[Value],
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Vec<(String, PathBuf, PathBuf, Option<Value>)> {
    let mut eligible = Vec::new();
    for terminal in terminals {
        let Some(address) = local_live_address(terminal) else {
            continue;
        };
        if excluded_addresses.contains(address) {
            continue;
        }
        if terminal
            .get("parent")
            .and_then(Value::as_str)
            .is_some_and(|parent| excluded_addresses.contains(parent))
        {
            continue;
        }
        if !foreground_pid_is_local(terminal) {
            continue;
        }
        let Some(terminal_cwd) = terminal.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let Some(foreground_cwd) = terminal.pointer("/foreground/cwd").and_then(Value::as_str)
        else {
            continue;
        };
        let Some(real) = same_real_directory(Path::new(terminal_cwd), Path::new(foreground_cwd))
        else {
            continue;
        };
        if gaps.iter().any(|gap| gap_distrusts(gap, terminal, &real)) {
            continue;
        }
        // Keep the terminal's own spelling. `fs_security` matches a root by
        // lexical prefix before it canonicalizes, and macOS `/var` is
        // `/private/var`. Substituting the canonical path would reject the
        // path the terminal itself reported.
        let pane_id = format!("core:{address}");
        let working =
            core_terminal_is_working(terminal).then(|| working_agent_row(&pane_id, terminal));
        eligible.push((pane_id, PathBuf::from(terminal_cwd), real, working));
    }
    eligible
}

fn core_terminal_is_working(terminal: &Value) -> bool {
    if terminal.get("reported").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    terminal
        .pointer("/status/state")
        .and_then(Value::as_str)
        .or_else(|| terminal.get("status").and_then(Value::as_str))
        == Some("working")
}

fn working_agent_row(pane_id: &str, terminal: &Value) -> Value {
    let agent = terminal
        .pointer("/status/app")
        .and_then(Value::as_str)
        .or_else(|| terminal.get("template").and_then(Value::as_str))
        .or_else(|| terminal.pointer("/foreground/name").and_then(Value::as_str))
        .map(|name| json!(name))
        .unwrap_or(Value::Null);
    json!({
        "pane_id": pane_id,
        "agent": agent,
        "agent_status": "working",
    })
}

fn same_root_scope(worker_real: &Path, eligible_real: &Path) -> bool {
    if worker_real == eligible_real {
        return true;
    }
    match (
        unprotected_git_toplevel(worker_real),
        unprotected_git_toplevel(eligible_real),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn unprotected_git_toplevel(dir: &Path) -> Option<PathBuf> {
    let mut current = dir.to_path_buf();
    loop {
        if crate::macos_permissions::runtime_must_not_probe(&current) {
            return None;
        }
        if current.join(".git").exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn local_live_address(terminal: &Value) -> Option<&str> {
    if terminal.get("state").and_then(Value::as_str) != Some("live") {
        return None;
    }
    if terminal.get("on").is_some_and(|value| !value.is_null()) {
        return None;
    }
    let address = terminal.get("address").and_then(Value::as_str)?;
    if !unscoped_address(address) {
        return None;
    }
    Some(address)
}

/// A remote Core address is `machine/t7`. Absence of that prefix is not
/// itself proof of locality; the caller still requires a live local pid and
/// two cwds that resolve together.
fn unscoped_address(address: &str) -> bool {
    !address.is_empty()
        && address.len() <= 128
        && !address.contains('/')
        && !address.contains('\\')
        && address
            .chars()
            .all(|ch| !ch.is_whitespace() && !ch.is_control())
}

fn foreground_pid_is_local(terminal: &Value) -> bool {
    let Some(pid) = foreground_pid(terminal) else {
        return false;
    };
    local_process_exists(pid)
}

fn foreground_pid(terminal: &Value) -> Option<i32> {
    let value = terminal.pointer("/foreground/pid")?;
    let pid = value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))?;
    i32::try_from(pid).ok().filter(|pid| *pid > 0)
}

#[cfg(unix)]
fn local_process_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn local_process_exists(_pid: i32) -> bool {
    false
}

/// Both cwds must resolve here to one real directory. A protected path is
/// not probed by this process: without that proof the terminal contributes
/// nothing, and the request does not fall back to the TUI snapshot.
fn same_real_directory(left: &Path, right: &Path) -> Option<PathBuf> {
    if !left.is_absolute() || !right.is_absolute() {
        return None;
    }
    if crate::macos_permissions::runtime_must_not_probe(left)
        || crate::macos_permissions::runtime_must_not_probe(right)
    {
        return None;
    }
    let left = std::fs::canonicalize(left).ok()?;
    let right = std::fs::canonicalize(right).ok()?;
    if !left.is_dir() || !right.is_dir() {
        return None;
    }
    if left == right || same_directory_identity(&left, &right) {
        Some(left)
    } else {
        None
    }
}

#[cfg(unix)]
fn same_directory_identity(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(left) = std::fs::metadata(left) else {
        return false;
    };
    let Ok(right) = std::fs::metadata(right) else {
        return false;
    };
    left.is_dir() && right.is_dir() && left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_directory_identity(left: &Path, right: &Path) -> bool {
    left == right
}

fn gap_distrusts(gap: &SpawnGap, terminal: &Value, real: &Path) -> bool {
    let Some(scope) = same_real_directory(&gap.cwd, &gap.cwd) else {
        return false;
    };
    if real != scope && !real.starts_with(&scope) {
        return false;
    }
    !matches!(
        terminal.get("created_ms").and_then(Value::as_u64),
        Some(created_ms) if created_ms < gap.since_ms
    )
}
