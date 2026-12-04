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
    let cwds = proven_local_cwds(&listed, &excluded, &gaps);
    Ok(projects::proven_cwd_broker_snapshot(&cwds))
}

/// Directories a Core `terminal.list` result may contribute.
///
/// `excluded_addresses` come from runtime creation receipts (and their
/// recorded children via `parent`). Labels are ignored, including a managed
/// label on a terminal this runtime did not create.
pub(crate) fn proven_local_cwds(
    list_result: &Value,
    excluded_addresses: &BTreeSet<String>,
    gaps: &[SpawnGap],
) -> Vec<(String, PathBuf)> {
    let Some(terminals) = list_result.get("terminals").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut cwds = Vec::new();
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
        cwds.push((format!("core:{address}"), PathBuf::from(terminal_cwd)));
    }
    cwds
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
