//! User-facing macOS permission lifecycle for the unsigned stable TCC broker.
//!
//! Developer ID signing is optional hardening, not an installation gate. The stable
//! identity is the installed broker at `<config_dir>/tcc-broker/herdr-mcp-broker`.
//! `setup` may open Privacy & Security settings and must never claim to grant
//! permission.

use crate::tcc_broker;
use serde_json::{Value, json};
use std::io::ErrorKind;
#[cfg(target_os = "macos")]
use std::io::IsTerminal;
#[cfg(any(target_os = "macos", test))]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
#[cfg(any(target_os = "macos", test))]
use std::time::Duration;

#[cfg(any(target_os = "macos", test))]
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "macos", test))]
const HINT_SETUP: &str = "run `herdr-mcp permissions grant`";
const HINT_DENIED: &str =
    "enable Full Disk Access for herdr-mcp-broker, then `herdr-mcp permissions verify`";
#[cfg(any(target_os = "macos", test))]
const HINT_TIMEOUT: &str =
    "probe timed out (2s); finish the macOS prompt, then `herdr-mcp permissions verify`";
#[cfg(any(target_os = "macos", test))]
const HINT_UNKNOWN: &str = "re-run `herdr-mcp permissions verify`";
#[cfg(any(target_os = "macos", test))]
const HINT_GRANTED: &str = "protected path readable";
#[cfg(any(not(target_os = "macos"), test))]
const HINT_NOT_APPLICABLE: &str =
    "not applicable: this command manages macOS privacy/TCC permissions";
#[cfg(any(target_os = "macos", test))]
const FULL_DISK_ACCESS_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";
#[cfg(any(target_os = "macos", test))]
const AUTHORIZATION_PENDING_FILE: &str = "authorization-required";

/// Whether `path` is inside one of macOS' user privacy-protected folders.
///
/// High-frequency runtime metadata/preflight paths must use this before
/// touching the filesystem. The rotating runtime must not become the TCC
/// responsible client for Documents/Desktop/Downloads access; protected I/O
/// belongs to the stable broker (or to the Herdr terminal that already owns
/// the user's interactive workspace).
pub(crate) fn is_protected_user_path(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return true;
        };
        is_protected_user_path_for_home(path, &home)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

/// Pure lexical form of [`is_protected_user_path`]: never performs a syscall.
///
/// macOS authorizes a privacy-protected folder by *blocking the requesting
/// thread inside the first protected syscall*, so a guard that resolves a real
/// path (`canonicalize`/`stat`) to decide "is this protected?" can hang the
/// caller before it reaches any delegation check. Every implicit runtime path
/// (project discovery, security gates, background tailers) must decide from
/// this lexical form first, so a pending consent prompt can never stall it.
pub(crate) fn is_protected_user_path_lexical(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return false;
        };
        is_protected_user_path_lexical_for_home(path, &home)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

/// Structured result for a request that needs a protected path but must not
/// park on a macOS consent prompt.
///
/// The runtime generation is not the authorized client for Documents, so the
/// honest answer is "the stable broker has to answer this" rather than a
/// blocking syscall. `retryable` is true because a pending prompt resolves once
/// the operator answers it.
pub(crate) fn tcc_pending_payload(operation: &str, path: &Path) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "code": "tcc_pending",
        "retryable": true,
        "operation": operation,
        "path": path.to_string_lossy(),
        "message": "this request needs a macOS privacy-protected path that only the stable TCC broker may read; answer the Documents prompt and retry, or run the same operation through the broker",
        "next_action": "answer the macOS Documents prompt, then retry",
    })
}

/// Move a helper process off whatever working directory it inherited.
///
/// Helper entry points (extension host, credential helper) never need the
/// caller's cwd, and inheriting a protected one means `current_dir()`,
/// `canonicalize(".")` or a relative path join can all reach `~/Documents` from
/// an identity that has no grant. Helpers call this as their first action so
/// every later relative resolution stays inside a neutral, unprotected
/// directory.
pub(crate) fn enter_neutral_helper_cwd(neutral: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(neutral).map_err(|error| {
        format!(
            "cannot prepare neutral helper cwd {}: {error}",
            neutral.display()
        )
    })?;
    std::env::set_current_dir(neutral).map_err(|error| {
        format!(
            "cannot enter neutral helper cwd {}: {error}",
            neutral.display()
        )
    })?;
    Ok(neutral.to_path_buf())
}

fn runtime_may_probe_protected_paths() -> bool {
    crate::tcc_broker::is_broker_child_process()
        || crate::tcc_auth::managed_host_protected_roots_ready_cached()
}

/// Whether the rotating runtime must treat `path` as off-limits for direct
/// filesystem probing.
///
/// The stable broker child is the authorized client for these folders, so it
/// may probe them; every other process in a runtime generation must not.
/// Callers use this to *avoid* the access entirely (skip the probe and
/// delegate), because avoidance is what keeps a pending consent prompt from
/// parking the control path.
pub(crate) fn runtime_must_not_probe(path: &Path) -> bool {
    is_protected_user_path_lexical(path) && !runtime_may_probe_protected_paths()
}

/// Whether an already-resolved real path must still not be probed by the
/// rotating runtime.
pub(crate) fn resolved_path_must_not_probe(real: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if runtime_may_probe_protected_paths() {
            return false;
        }
        !matches!(check_resolved_user_path(real), ProtectedPathCheck::Ordinary)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = real;
        false
    }
}

/// Outcome of a bounded real-path resolution.
///
/// macOS-only by construction: the rotating runtime only bounds a resolution
/// that macOS may gate behind a consent prompt, so no other target compiles
/// this decision path at all.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundedRealPath {
    Resolved(PathBuf),
    /// The path does not exist (`ENOENT`).
    NotFound,
    /// Resolution failed for a reason other than "not found" (permission
    /// denied, symlink loop, I/O error). Callers must treat this as a hard
    /// deny and never as "does not exist".
    Failed,
    /// macOS is showing (or ignoring) a consent prompt; nothing was read.
    TimedOut,
}

tokio::task_local! {
    static PROBE_DEADLINE: std::time::Instant;
}

// Scope the entire synchronous validation, including nested config/root checks.
// sync_scope restores the previous deadline even when a pool worker unwinds.
pub(crate) fn with_probe_deadline<T>(deadline: std::time::Instant, check: impl FnOnce() -> T) -> T {
    let deadline = PROBE_DEADLINE
        .try_with(|outer| deadline.min(*outer))
        .unwrap_or(deadline);
    PROBE_DEADLINE.sync_scope(deadline, check)
}

#[cfg(any(target_os = "macos", test))]
const PROTECTED_FOLDERS: [&str; 3] = ["Documents", "Desktop", "Downloads"];
#[cfg(target_os = "macos")]
const ORDINARY_EXCLUDED_HOME_FOLDERS: [&str; 5] =
    ["Documents", "Desktop", "Downloads", "Library", ".Trash"];
#[cfg(any(target_os = "macos", test))]
const DATA_VOLUME_PREFIX: &str = "/System/Volumes/Data";

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtectedPathCheck {
    Ordinary,
    Protected,
    TimedOut,
}

#[cfg(any(target_os = "macos", test))]
fn os_eq_macos(part: &std::ffi::OsStr, expected: &str) -> bool {
    if cfg!(target_os = "macos") {
        part.to_string_lossy().eq_ignore_ascii_case(expected)
    } else {
        part == std::ffi::OsStr::new(expected)
    }
}

#[cfg(any(target_os = "macos", test))]
fn strip_data_volume_prefix(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return None;
    }
    for expected in ["System", "Volumes", "Data"] {
        match components.next() {
            Some(std::path::Component::Normal(part)) if os_eq_macos(part, expected) => {}
            _ => return None,
        }
    }
    let mut primary = PathBuf::from("/");
    for part in components {
        primary.push(part.as_os_str());
    }
    Some(primary)
}

#[cfg(any(target_os = "macos", test))]
fn firmlink_spellings(path: &Path) -> Vec<PathBuf> {
    let mut spellings = Vec::with_capacity(2);
    spellings.push(path.to_path_buf());
    if let Some(primary) = strip_data_volume_prefix(path) {
        if primary != path {
            spellings.push(primary);
        }
    } else if let Ok(rest) = path.strip_prefix("/") {
        spellings.push(Path::new(DATA_VOLUME_PREFIX).join(rest));
    }
    spellings
}

#[cfg(any(target_os = "macos", test))]
fn path_has_any_component(path: &Path, names: &[&str]) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            std::path::Component::Normal(part)
                if names.iter().any(|name| os_eq_macos(part, name))
        )
    })
}

/// Pure lexical check before any syscall on `path` for the ordinary fast-path.
///
/// Anything that could sit under current-user protected folders, iCloud /
/// `~/Library/*`, `~/.Trash`, inside another user's home under
/// `/Users/<other>/<child>`, or `/Volumes` / `/Network` (in either primary or
/// Data-firmlink spelling) is excluded here so it routes through the bounded
/// single slot instead of a synchronous `open(O_NOFOLLOW_ANY)`.
#[cfg(target_os = "macos")]
fn is_potentially_tcc_path_lexical(path: &Path, home: &Path) -> bool {
    if !path.is_absolute()
        || !home.is_absolute()
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        || home
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return true;
    }
    let primary_path = strip_data_volume_prefix(path).unwrap_or_else(|| path.to_path_buf());
    let primary_home = strip_data_volume_prefix(home).unwrap_or_else(|| home.to_path_buf());
    if starts_with_protected(&primary_path, Path::new("/Volumes"))
        || starts_with_protected(&primary_path, Path::new("/Network"))
    {
        return true;
    }
    for home_spelling in firmlink_spellings(home) {
        for folder in ORDINARY_EXCLUDED_HOME_FOLDERS {
            if starts_with_protected(path, &home_spelling.join(folder)) {
                return true;
            }
        }
    }
    let mut primary_components = primary_path.components();
    if matches!(
        primary_components.next(),
        Some(std::path::Component::RootDir)
    ) && matches!(
        primary_components.next(),
        Some(std::path::Component::Normal(part)) if os_eq_macos(part, "Users")
    ) && primary_components.next().is_some()
        && primary_components.next().is_some()
        && !starts_with_protected(&primary_path, &primary_home)
    {
        return true;
    }
    false
}

#[cfg(target_os = "macos")]
fn ordinary_real_path_with_home(
    path: &Path,
    home: &Path,
) -> Option<(BoundedRealPath, Option<PathBuf>)> {
    if is_potentially_tcc_path_lexical(path, home) {
        return None;
    }
    // A symlinked HOME may hide an excluded prefix in the candidate.
    // Verify HOME has no symlinks when the candidate contains any excluded
    // folder component, and return the verified HOME to avoid re-probing it.
    let verified_home =
        if path != home && path_has_any_component(path, &ORDINARY_EXCLUDED_HOME_FOLDERS) {
            // An ordinary candidate says nothing about the volume hosting HOME.
            if is_potentially_tcc_path_lexical(home, home) {
                return None;
            }
            match no_follow_path(home) {
                Some(BoundedRealPath::Resolved(real_home)) => Some(real_home),
                _ => return None,
            }
        } else {
            None
        };
    no_follow_path(path).map(|result| (result, verified_home))
}

#[cfg(target_os = "macos")]
fn ordinary_real_path_for_home(path: &Path, home: &Path) -> Option<BoundedRealPath> {
    ordinary_real_path_with_home(path, home).map(|(result, _)| result)
}

#[cfg(target_os = "macos")]
fn ordinary_real_path(path: &Path) -> Option<BoundedRealPath> {
    let home = std::env::var_os("HOME")?;
    ordinary_real_path_for_home(path, Path::new(&home))
}

#[cfg(target_os = "macos")]
fn fd_getpath(fd: std::os::fd::RawFd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut bytes = [0u8; libc::PATH_MAX as usize];
    // SAFETY: caller owns `fd` and F_GETPATH writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, bytes.as_mut_ptr()) } == -1 {
        return None;
    }
    let end = bytes.iter().position(|byte| *byte == 0)?;
    Some(Path::new(std::ffi::OsStr::from_bytes(&bytes[..end])).to_owned())
}

#[cfg(target_os = "macos")]
fn open_nofollow_event_only(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    // Darwin checks every component in one lookup. A separate lstat walk
    // followed by realpath would follow a swapped ancestor. O_EVTONLY avoids
    // opening devices or waiting for a FIFO writer.
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_EVTONLY)
        .open(path)
}

#[cfg(target_os = "macos")]
fn no_follow_path(path: &Path) -> Option<BoundedRealPath> {
    use std::os::fd::AsRawFd;

    let file = match open_nofollow_event_only(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(BoundedRealPath::NotFound),
        Err(_) => return None,
    };
    let resolved = fd_getpath(file.as_raw_fd())?;
    (resolved == path).then_some(BoundedRealPath::Resolved(resolved))
}

#[cfg(target_os = "macos")]
fn open_ordinary_root_fd() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_EVTONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        None
    } else {
        // SAFETY: `fd` is a newly opened descriptor owned exclusively here.
        Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "macos")]
fn open_ordinary_dir_nofollow(path: &Path) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_NOFOLLOW_ANY
                | libc::O_EVTONLY
                | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        None
    } else {
        // SAFETY: `fd` is a newly opened descriptor owned exclusively here.
        Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "macos")]
fn is_ordinary_ancestor_candidate(path: &Path, home: &Path) -> bool {
    !is_potentially_tcc_path_lexical(path, home)
        && !path_has_any_component(path, &ORDINARY_EXCLUDED_HOME_FOLDERS)
}

/// Resolve an ordinary path that may traverse symlinks (such as a symlinked
/// `HOME` or `/tmp` -> `/private/tmp`) component-by-component with `openat` +
/// `O_NOFOLLOW`, checking every intermediate and symlink-target step against
/// `is_potentially_tcc_path_lexical` and `ORDINARY_EXCLUDED_HOME_FOLDERS`
/// before touching it. Any potentially protected, excluded, looping, or
/// ambiguous step bails out (`None`) to `PROTECTED_PROBE_SLOT`.
#[cfg(target_os = "macos")]
fn ordinary_symlink_real_path_for_home(path: &Path, home: &Path) -> Option<BoundedRealPath> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    const MAX_SYMLINK_HOPS: usize = 40;

    enum Step {
        Parent,
        Normal(OsString),
    }

    if !is_ordinary_ancestor_candidate(path, home) {
        return None;
    }

    let mut pending = VecDeque::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => pending.push_back(Step::Normal(part.to_os_string())),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }

    let mut current_fd = open_ordinary_root_fd()?;
    let mut current_path = PathBuf::from("/");
    let mut symlinks_followed = 0usize;

    while let Some(step) = pending.pop_front() {
        match step {
            Step::Parent => {
                current_path.pop();
                if current_path.as_os_str().is_empty() {
                    current_path = PathBuf::from("/");
                }
                if !is_ordinary_ancestor_candidate(&current_path, home) {
                    return None;
                }
                current_fd = open_ordinary_dir_nofollow(&current_path)?;
            }
            Step::Normal(part) => {
                let next_path = current_path.join(&part);
                if !is_ordinary_ancestor_candidate(&next_path, home) {
                    return None;
                }
                let c_name = std::ffi::CString::new(part.as_bytes()).ok()?;
                let fd = unsafe {
                    libc::openat(
                        current_fd.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_EVTONLY | libc::O_CLOEXEC,
                    )
                };
                if fd >= 0 {
                    // SAFETY: `fd` is a newly opened descriptor owned exclusively here.
                    current_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                    current_path = next_path;
                    continue;
                }
                let errno = std::io::Error::last_os_error().raw_os_error();
                if errno == Some(libc::ENOENT) {
                    return Some(BoundedRealPath::NotFound);
                }
                if errno != Some(libc::ELOOP) {
                    return None;
                }
                symlinks_followed += 1;
                if symlinks_followed > MAX_SYMLINK_HOPS {
                    return None;
                }
                let mut target_buf = [0u8; libc::PATH_MAX as usize];
                let len = unsafe {
                    libc::readlinkat(
                        current_fd.as_raw_fd(),
                        c_name.as_ptr(),
                        target_buf.as_mut_ptr().cast::<libc::c_char>(),
                        target_buf.len(),
                    )
                };
                if len <= 0 || (len as usize) >= target_buf.len() {
                    return None;
                }
                let target = Path::new(std::ffi::OsStr::from_bytes(&target_buf[..len as usize]));
                if path_has_any_component(target, &ORDINARY_EXCLUDED_HOME_FOLDERS) {
                    return None;
                }
                if target.is_absolute() {
                    if !target.components().any(|part| part == Component::ParentDir)
                        && is_potentially_tcc_path_lexical(target, home)
                    {
                        return None;
                    }
                    current_fd = open_ordinary_root_fd()?;
                    current_path = PathBuf::from("/");
                }
                let mut target_steps = Vec::new();
                for part in target.components() {
                    match part {
                        Component::RootDir | Component::CurDir => {}
                        Component::ParentDir => target_steps.push(Step::Parent),
                        Component::Normal(name) => {
                            target_steps.push(Step::Normal(name.to_os_string()))
                        }
                        Component::Prefix(_) => return None,
                    }
                }
                for step in target_steps.into_iter().rev() {
                    pending.push_front(step);
                }
            }
        }
    }

    let resolved = fd_getpath(current_fd.as_raw_fd())?;
    is_ordinary_ancestor_candidate(&resolved, home).then_some(BoundedRealPath::Resolved(resolved))
}

#[cfg(any(target_os = "macos", test))]
fn bounded_probe_budget() -> Option<Duration> {
    let budget = PROBE_DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(std::time::Instant::now()))
        .unwrap_or(PROTECTED_REALPATH_BUDGET)
        .min(PROTECTED_REALPATH_BUDGET);
    (!budget.is_zero()).then_some(budget)
}

#[cfg(any(target_os = "macos", test))]
fn bounded_real_path_via_slot(path: &Path, budget: Duration) -> BoundedRealPath {
    let probe_path = path.to_path_buf();
    match run_exclusive_probe_bounded(&PROTECTED_PROBE_SLOT, budget, move || {
        std::fs::canonicalize(&probe_path)
    }) {
        Some(Ok(resolved)) => BoundedRealPath::Resolved(resolved),
        Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            BoundedRealPath::NotFound
        }
        Some(Err(_)) => BoundedRealPath::Failed,
        None => BoundedRealPath::TimedOut,
    }
}

/// Resolve a `HOME` ancestor path using the ordinary symlink-safe resolver when
/// neither the path nor any symlink target enters a potentially TCC-protected
/// folder, falling back to the single consent-gated probe slot otherwise.
#[cfg(target_os = "macos")]
pub(crate) fn bounded_real_path_for_home_ancestor(path: &Path, home: &Path) -> BoundedRealPath {
    #[cfg(test)]
    REAL_PATH_PROBES.with(|count| count.set(count.get() + 1));
    let Some(budget) = bounded_probe_budget() else {
        return BoundedRealPath::TimedOut;
    };
    if let Some(result) = ordinary_real_path_for_home(path, home) {
        return result;
    }
    if let Some(result) = ordinary_symlink_real_path_for_home(path, home) {
        return result;
    }
    bounded_real_path_via_slot(path, budget)
}

/// Resolve a real path without letting a pending macOS consent prompt park the
/// caller.
///
/// At most one worker may sit behind the prompt at a time: the slot is claimed
/// before the worker is spawned and released by the worker itself, so it stays
/// held for as long as the syscall stays blocked. While a worker is merely
/// running inside its own budget, later callers wait for it and then take their
/// turn; only a worker that has already outlived its caller's budget makes them
/// answer [`BoundedRealPath::TimedOut`] at once instead of parking another
/// thread. Resolution resumes on its own once the operator answers the prompt.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn bounded_real_path(path: &Path) -> BoundedRealPath {
    #[cfg(test)]
    REAL_PATH_PROBES.with(|count| count.set(count.get() + 1));
    let Some(budget) = bounded_probe_budget() else {
        return BoundedRealPath::TimedOut;
    };
    #[cfg(target_os = "macos")]
    if let Some(result) = ordinary_real_path(path) {
        return result;
    }
    bounded_real_path_via_slot(path, budget)
}

/// Wall-clock budget for one consent-gated real-path resolution. A granted
/// path resolves in microseconds; the budget only bounds a pending prompt.
#[cfg(any(target_os = "macos", test))]
const PROTECTED_REALPATH_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Exactly one consent-gated probe worker may own the slot at a time.
///
/// The slot is claimed before the worker is spawned and released by the worker
/// when the syscall returns, so a prompt that stays up for minutes cannot
/// accumulate one parked thread per request (or per retry window).
#[cfg(any(target_os = "macos", test))]
static PROTECTED_PROBE_SLOT: ProbeSlot = ProbeSlot::new();

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn park_path_probe() -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel();
    assert!(
        run_exclusive_probe_bounded(&PROTECTED_PROBE_SLOT, Duration::ZERO, move || wait.recv())
            .is_none()
    );
    assert!(PROTECTED_PROBE_SLOT.is_parked());
    release
}

/// Lifecycle of the single consent-gated probe slot.
///
/// The distinction between `Running` and `Parked` is the difference between "a
/// healthy syscall is in flight" and "the syscall outlived its caller's budget
/// and macOS has still not returned". Only the second one may refuse a caller
/// without waiting: treating a healthy probe as parked made every concurrent
/// caller fail closed and misclassify an ordinary path as privacy-protected.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbePhase {
    /// No worker owns the slot.
    Idle,
    /// `generation` owns the slot and is still inside its caller's budget.
    Running(u64),
    /// `generation` owns the slot and has outlived its caller's budget; the
    /// syscall has not returned, so nothing may claim the slot yet.
    Parked(u64),
}

/// The single consent-gated probe slot.
///
/// Every claim takes a fresh generation, so a late worker can never release a
/// newer owner's reservation.
#[cfg(any(target_os = "macos", test))]
pub(crate) struct ProbeSlot {
    phase: std::sync::Mutex<ProbePhase>,
    /// Signalled whenever the owning worker releases or parks the slot.
    released: std::sync::Condvar,
    next_generation: std::sync::atomic::AtomicU64,
}

#[cfg(any(target_os = "macos", test))]
impl ProbeSlot {
    pub(crate) const fn new() -> Self {
        Self {
            phase: std::sync::Mutex::new(ProbePhase::Idle),
            released: std::sync::Condvar::new(),
            next_generation: std::sync::atomic::AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_parked(&self) -> bool {
        matches!(*self.lock(), ProbePhase::Parked(_))
    }

    /// Block until the slot returns to [`ProbePhase::Idle`], failing the test
    /// loudly instead of hanging CI when the owner never comes back.
    #[cfg(test)]
    pub(crate) fn wait_until_idle(&self) {
        const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
        let (phase, _) = self
            .released
            .wait_timeout_while(self.lock(), IDLE_TIMEOUT, |phase| {
                *phase != ProbePhase::Idle
            })
            .unwrap();
        assert_eq!(*phase, ProbePhase::Idle);
    }

    /// A poisoned lock only means a probe thread panicked between two writes of
    /// an otherwise valid phase, so recover instead of panicking on every later
    /// caller.
    fn lock(&self) -> std::sync::MutexGuard<'_, ProbePhase> {
        self.phase.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Claim the slot for a new worker. The caller already holds the guard, so
    /// the claim cannot interleave with a release.
    fn claim(&self, phase: &mut ProbePhase) -> u64 {
        let generation = self
            .next_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *phase = ProbePhase::Running(generation);
        generation
    }

    /// Record that `generation` outlived its caller's budget while macOS has not
    /// returned yet.
    ///
    /// Only a state that still belongs to `generation` may be overwritten: if
    /// the worker returned just before the caller gave up, it already reset the
    /// slot to [`ProbePhase::Idle`] and parking it then would strand the slot
    /// for the life of the process.
    fn park(&self, generation: u64) {
        {
            let mut phase = self.lock();
            if *phase != ProbePhase::Running(generation) {
                return;
            }
            *phase = ProbePhase::Parked(generation);
        }
        self.released.notify_all();
    }

    /// Release `generation`'s claim. A worker only ever releases the slot it
    /// still owns.
    fn release(&self, generation: u64) {
        {
            let mut phase = self.lock();
            let owned = matches!(
                *phase,
                ProbePhase::Running(owner) | ProbePhase::Parked(owner) if owner == generation
            );
            if !owned {
                return;
            }
            *phase = ProbePhase::Idle;
        }
        self.released.notify_all();
    }
}

/// What one caller got out of trying to claim the slot within its own budget.
#[cfg(any(target_os = "macos", test))]
enum ProbeClaim {
    /// The caller now owns the slot with this generation.
    Claimed(u64),
    /// A worker is parked past its budget; answer without waiting.
    Parked,
    /// The caller's own budget ran out while a worker was still running.
    BudgetSpent,
}

/// Claim the slot inside `deadline`, waiting for a healthy in-flight probe.
///
/// A probe that is still inside its own budget is not a parked syscall, so a
/// concurrent caller waits for it instead of failing closed; once it finishes
/// the waiter claims the slot itself and runs its own probe with whatever
/// budget is left.
#[cfg(any(target_os = "macos", test))]
fn claim_probe_slot_within_budget(
    slot: &'static ProbeSlot,
    deadline: std::time::Instant,
) -> ProbeClaim {
    loop {
        let mut phase = slot.lock();
        match *phase {
            ProbePhase::Idle => return ProbeClaim::Claimed(slot.claim(&mut phase)),
            ProbePhase::Parked(_) => return ProbeClaim::Parked,
            ProbePhase::Running(_) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return ProbeClaim::BudgetSpent;
                }
                // The wake-up is advisory: the phase is re-inspected on every
                // loop, so a missed or spurious notify only costs one timeout
                // slice.
                let (guard, _) = slot
                    .released
                    .wait_timeout(phase, remaining)
                    .unwrap_or_else(|error| error.into_inner());
                drop(guard);
            }
        }
    }
}

/// Releases the slot when its worker returns, including while unwinding.
#[cfg(any(target_os = "macos", test))]
struct ProbeSlotOwner {
    slot: &'static ProbeSlot,
    generation: u64,
}

#[cfg(any(target_os = "macos", test))]
impl Drop for ProbeSlotOwner {
    fn drop(&mut self) {
        self.slot.release(self.generation);
    }
}

// Test-only count of real-path probes started by the calling thread. It exists
// so a test can prove that a lexically protected path is decided without any
// filesystem resolution at all.
#[cfg(test)]
thread_local! {
    static REAL_PATH_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only accessors so another module can prove that a decision took no
/// real-path probe at all.
#[cfg(test)]
pub(crate) fn test_real_path_probes() -> usize {
    REAL_PATH_PROBES.with(|count| count.get())
}

#[cfg(test)]
pub(crate) fn test_reset_real_path_probes() {
    REAL_PATH_PROBES.with(|count| count.set(0));
}

/// Outcome of running an exclusive bounded probe inside a [`ProbeSlot`].
#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
pub(crate) enum ExclusiveProbeResult<T> {
    Completed(T),
    TimedOut,
    SpawnFailed(std::io::Error),
}

/// Run `probe` on a named worker thread and give up after `budget`.
///
/// `slot` is the single-worker reservation. A caller waits for a healthy
/// in-flight probe, refuses at once while a worker is parked in a consent-gated
/// syscall, and never starts a second worker. The reservation is released by
/// the worker, never by the caller, so a caller that times out leaves the slot
/// held (and marked [`ProbePhase::Parked`]) until the parked syscall really
/// returns. The worker is detached on timeout because a consent-blocked syscall
/// has no cancellation path.
///
/// `budget` covers both waiting for the running probe and the probe itself inside
/// this call. Time spent queueing on outer locks or persisting the result is not
/// counted.
#[cfg(any(target_os = "macos", test))]
fn run_exclusive_probe_bounded_with_spawner<T: Send + 'static>(
    slot: &'static ProbeSlot,
    thread_name: &str,
    budget: std::time::Duration,
    probe: impl FnOnce() -> T + Send + 'static,
    spawn: impl FnOnce(
        &str,
        Box<dyn FnOnce() + Send + 'static>,
    ) -> std::io::Result<std::thread::JoinHandle<()>>,
) -> ExclusiveProbeResult<T> {
    let deadline = std::time::Instant::now() + budget;
    let generation = match claim_probe_slot_within_budget(slot, deadline) {
        ProbeClaim::Claimed(generation) => generation,
        ProbeClaim::Parked | ProbeClaim::BudgetSpent => return ExclusiveProbeResult::TimedOut,
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    let owner = ProbeSlotOwner { slot, generation };
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        // Held across `probe`, so a panicking probe still releases the slot
        // instead of stranding it for the life of the process.
        let _owner = owner;
        let value = probe();
        drop(_owner);
        let _ = sender.send(value);
    });
    if let Err(error) = spawn(thread_name, task) {
        slot.release(generation);
        return ExclusiveProbeResult::SpawnFailed(error);
    }
    match receiver.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        Ok(value) => ExclusiveProbeResult::Completed(value),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // The syscall has now outlived this caller's budget, so later
            // callers answer at once while the slot stays held until the worker
            // really returns.
            slot.park(generation);
            ExclusiveProbeResult::TimedOut
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => ExclusiveProbeResult::TimedOut,
    }
}

/// Run `probe` on a named worker thread inside `slot`, giving up after `budget`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn run_exclusive_probe_bounded_named<T: Send + 'static>(
    slot: &'static ProbeSlot,
    thread_name: &str,
    budget: std::time::Duration,
    probe: impl FnOnce() -> T + Send + 'static,
) -> ExclusiveProbeResult<T> {
    run_exclusive_probe_bounded_with_spawner(slot, thread_name, budget, probe, |name, task| {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(task)
    })
}

/// Run `probe` on the default probe worker thread name and map spawn failures
/// to `None` for path-resolution callers.
#[cfg(any(target_os = "macos", test))]
fn run_exclusive_probe_bounded<T: Send + 'static>(
    slot: &'static ProbeSlot,
    budget: std::time::Duration,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match run_exclusive_probe_bounded_named(slot, "herdr-tcc-probe", budget, probe) {
        ExclusiveProbeResult::Completed(value) => Some(value),
        ExclusiveProbeResult::TimedOut | ExclusiveProbeResult::SpawnFailed(_) => None,
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn bounded_resolved_metadata(
    real: &Path,
    home: Option<&Path>,
) -> Option<std::io::Result<std::fs::Metadata>> {
    let budget = bounded_probe_budget()?;
    if home.is_some_and(|home| is_ordinary_ancestor_candidate(real, home)) {
        return Some(open_nofollow_event_only(real).and_then(|file| file.metadata()));
    }
    // Realpath has released the slot. Stat on a remote volume can stall too.
    let real = real.to_path_buf();
    run_exclusive_probe_bounded(&PROTECTED_PROBE_SLOT, budget, move || {
        std::fs::metadata(real)
    })
}

#[cfg(target_os = "macos")]
fn read_git_marker(real: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    // Git caps gitfiles at 1 MiB. Refuse a swapped symlink or special file,
    // and never interpret an oversized marker as a truncated gitdir.
    const MAX_GITFILE_BYTES: u64 = 1024 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(real)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Ok(None);
    }
    if !metadata.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut content = String::new();
    file.take(MAX_GITFILE_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_GITFILE_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(content))
}

#[cfg(target_os = "macos")]
fn git_marker_needs_protected_transport(path: &Path, home: &Path) -> bool {
    let marker = path.join(".git");
    // Regular checkouts stay usable even while a consent probe is parked.
    let ordinary = is_ordinary_ancestor_candidate(&marker, home);
    if ordinary && open_ordinary_dir_nofollow(&marker).is_some() {
        return false;
    }
    let real = match bounded_real_path(&marker) {
        BoundedRealPath::Resolved(real) => real,
        BoundedRealPath::NotFound => return false,
        BoundedRealPath::Failed | BoundedRealPath::TimedOut => return true,
    };
    if check_resolved_user_path_for_home(&real, home, None) != ProtectedPathCheck::Ordinary {
        return true;
    }
    let Some(budget) = bounded_probe_budget() else {
        return true;
    };
    let ordinary = ordinary && real == marker;
    let result = if ordinary {
        Some(read_git_marker(&marker))
    } else {
        run_exclusive_probe_bounded(&PROTECTED_PROBE_SLOT, budget, move || {
            read_git_marker(&real)
        })
    };
    let content = match result {
        Some(Ok(Some(content))) => content,
        Some(Ok(None)) => return false,
        Some(Err(_)) | None => return true,
    };
    let Some(raw) = content.trim().strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    if raw.is_empty() {
        return false;
    }
    // O_NOFOLLOW_ANY proved the checkout prefix. Only consume leading parents
    // there: a later `..` may follow an unresolved symlink in the gitdir.
    let mut base = path;
    let mut target = Path::new(raw);
    if ordinary {
        while let Ok(rest) = target.strip_prefix("..") {
            base = base.parent().unwrap_or(base);
            target = rest;
        }
    }
    is_protected_user_path_for_home(&base.join(target), home)
}

/// Whether commands started from a project root need a TCC-authorized
/// transport because either the checkout itself or a linked worktree's Git
/// metadata lives under Documents/Desktop/Downloads.
pub(crate) fn project_path_needs_protected_transport(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return true;
        };
        let deadline = std::time::Instant::now() + PROTECTED_REALPATH_BUDGET;
        with_probe_deadline(deadline, || {
            is_protected_user_path_for_home(path, &home)
                || git_marker_needs_protected_transport(path, &home)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_protected_user_path_lexical_for_home(path: &Path, home: &Path) -> bool {
    protected_root_spellings(home)
        .iter()
        .any(|protected| starts_with_protected(path, protected))
}

/// Whether `candidate` starts with `root`, comparing case-insensitively on
/// macOS.
///
/// APFS is case-insensitive by default, so `~/documents/project` names the same
/// folder as `~/Documents/project`. A case-sensitive miss would send a
/// protected path down the direct-probe branch, so the comparison here stays
/// fail-closed instead.
#[cfg(any(target_os = "macos", test))]
fn starts_with_protected(candidate: &Path, root: &Path) -> bool {
    if candidate.starts_with(root) {
        return true;
    }
    if !cfg!(target_os = "macos") {
        return false;
    }
    let mut candidate_components = candidate.components();
    for root_component in root.components() {
        let Some(candidate_component) = candidate_components.next() else {
            return false;
        };
        if !candidate_component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&root_component.as_os_str().to_string_lossy())
        {
            return false;
        }
    }
    true
}

/// Every spelling of the three privacy-protected folders: the `$HOME` spelling
/// and its bidirectional `/System/Volumes/Data` firmlink spelling on macOS.
/// Pure lexical by construction.
#[cfg(any(target_os = "macos", test))]
fn protected_root_spellings(home: &Path) -> Vec<PathBuf> {
    let spellings = firmlink_spellings(home);
    let mut roots = Vec::with_capacity(PROTECTED_FOLDERS.len() * spellings.len());
    for home_spelling in &spellings {
        for name in PROTECTED_FOLDERS {
            roots.push(home_spelling.join(name));
        }
    }
    roots
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn check_resolved_user_path_for_home(
    resolved: &Path,
    home: &Path,
    verified_home: Option<&Path>,
) -> ProtectedPathCheck {
    if is_protected_user_path_lexical_for_home(resolved, home) {
        return ProtectedPathCheck::Protected;
    }
    // A resolved path with no protected folder component cannot sit under
    // `<canonical_home>/{Documents,Desktop,Downloads}` regardless of HOME aliases.
    if !path_has_any_component(resolved, &PROTECTED_FOLDERS) {
        return ProtectedPathCheck::Ordinary;
    }
    if let Some(canonical_home) = verified_home {
        return if is_protected_user_path_lexical_for_home(resolved, canonical_home) {
            ProtectedPathCheck::Protected
        } else {
            ProtectedPathCheck::Ordinary
        };
    }
    // The resolved candidate may be spelled through `/private` (temp dirs) or
    // the Data-volume firmlink while HOME is a symlink or spelled differently,
    // so compare against the canonical HOME too.
    match bounded_real_path(home) {
        BoundedRealPath::Resolved(canonical_home) => {
            if is_protected_user_path_lexical_for_home(resolved, &canonical_home) {
                ProtectedPathCheck::Protected
            } else {
                ProtectedPathCheck::Ordinary
            }
        }
        // A HOME that does not exist cannot contain `Documents`, `Desktop` or
        // `Downloads`, and `resolved` already exists, so no spelling of it can
        // name one of them.
        BoundedRealPath::NotFound => ProtectedPathCheck::Ordinary,
        BoundedRealPath::TimedOut => ProtectedPathCheck::TimedOut,
        // A HOME that exists but cannot be resolved may be a permission problem
        // on the way to a protected folder, so keep the fail-closed answer.
        BoundedRealPath::Failed => ProtectedPathCheck::Protected,
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn check_resolved_user_path(resolved: &Path) -> ProtectedPathCheck {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return ProtectedPathCheck::Protected;
    };
    check_resolved_user_path_for_home(resolved, &home, None)
}

#[cfg(any(target_os = "macos", test))]
fn is_protected_user_path_for_home(path: &Path, home: &Path) -> bool {
    // Decision by pure path comparison first. This is the branch that nearly
    // every runtime path takes, and it cannot block on a consent prompt.
    if is_protected_user_path_lexical_for_home(path, home) {
        return true;
    }

    // A candidate outside those spellings may still traverse a symlink into
    // one. Resolve the *candidate* under a bound and compare the result against
    // the lexical protected spellings only. The protected folders themselves
    // are never canonicalized: that stat is exactly the access macOS gates
    // behind the consent prompt, and doing it here is what parked the control
    // path on every fresh runtime generation.
    with_probe_deadline(
        std::time::Instant::now() + PROTECTED_REALPATH_BUDGET,
        || resolved_path_is_protected(path, home),
    )
}

#[cfg(any(target_os = "macos", test))]
fn resolved_path_is_protected(path: &Path, home: &Path) -> bool {
    #[cfg(target_os = "macos")]
    let fast = {
        let remaining = PROBE_DEADLINE
            .try_with(|deadline| deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or(PROTECTED_REALPATH_BUDGET);
        if remaining.is_zero() {
            return true;
        }
        ordinary_real_path_with_home(path, home)
    };
    #[cfg(not(target_os = "macos"))]
    let fast: Option<(BoundedRealPath, Option<PathBuf>)> = None;

    let (resolved, verified_home) = match fast {
        Some((BoundedRealPath::Resolved(resolved), verified_home)) => (resolved, verified_home),
        Some((
            BoundedRealPath::TimedOut | BoundedRealPath::Failed | BoundedRealPath::NotFound,
            _,
        )) => {
            return true;
        }
        None => match bounded_real_path(path) {
            BoundedRealPath::Resolved(resolved) => (resolved, None),
            // Fail closed: a pending prompt, a permission error, a symlink loop or
            // a missing path all mean "this cannot be proven unprotected".
            BoundedRealPath::TimedOut | BoundedRealPath::Failed | BoundedRealPath::NotFound => {
                return true;
            }
        },
    };
    !matches!(
        check_resolved_user_path_for_home(&resolved, home, verified_home.as_deref()),
        ProtectedPathCheck::Ordinary
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionState {
    #[cfg(any(target_os = "macos", test))]
    Granted,
    #[cfg(any(target_os = "macos", test))]
    Denied,
    #[cfg(any(target_os = "macos", test))]
    NeedsSetup,
    #[cfg(any(target_os = "macos", test))]
    Unknown,
    #[cfg(any(target_os = "macos", test))]
    Timeout,
    #[cfg(any(not(target_os = "macos"), test))]
    NotApplicable,
}

impl PermissionState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            #[cfg(any(target_os = "macos", test))]
            Self::Granted => "granted",
            #[cfg(any(target_os = "macos", test))]
            Self::Denied => "denied",
            #[cfg(any(target_os = "macos", test))]
            Self::NeedsSetup => "needs_setup",
            #[cfg(any(target_os = "macos", test))]
            Self::Unknown => "unknown",
            #[cfg(any(target_os = "macos", test))]
            Self::Timeout => "timeout",
            #[cfg(any(not(target_os = "macos"), test))]
            Self::NotApplicable => "not_applicable",
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn hint(self) -> &'static str {
        match self {
            Self::Granted => HINT_GRANTED,
            Self::Denied => HINT_DENIED,
            Self::NeedsSetup => HINT_SETUP,
            Self::Unknown => HINT_UNKNOWN,
            Self::Timeout => HINT_TIMEOUT,
            #[cfg(test)]
            Self::NotApplicable => HINT_NOT_APPLICABLE,
        }
    }

    fn doctor_pass(self) -> bool {
        match self {
            #[cfg(any(target_os = "macos", test))]
            Self::Granted => true,
            #[cfg(any(not(target_os = "macos"), test))]
            Self::NotApplicable => true,
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionReport {
    pub(crate) state: PermissionState,
    pub(crate) broker_installed: bool,
    pub(crate) broker_path: PathBuf,
    pub(crate) broker_update_available: bool,
    pub(crate) probe: &'static str,
    pub(crate) hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSync {
    pub path: PathBuf,
    pub installed: bool,
    pub broker_update_available: bool,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionsCommand {
    Status { json: bool },
    Grant,
    Setup { upgrade_broker: bool },
    Verify,
}

pub fn run_cli(
    command: PermissionsCommand,
    language: crate::locale::Locale,
) -> Result<ExitCode, String> {
    match command {
        PermissionsCommand::Status { json } => run_status_cli(json, language),
        PermissionsCommand::Grant => run_grant(language),
        PermissionsCommand::Setup { upgrade_broker } => run_setup(upgrade_broker),
        PermissionsCommand::Verify => run_verify(),
    }
}

fn read_runtime_port(paths: &crate::paths::RuntimePaths) -> u16 {
    crate::config::Config::read_only_for_instance(&paths.config_file, &paths.instance)
        .map(|(cfg, _)| cfg.runtime_port)
        .unwrap_or_else(|_| crate::config::Config::default().runtime_port)
}

fn run_status_cli(json_output: bool, language: crate::locale::Locale) -> Result<ExitCode, String> {
    let paths = crate::paths::RuntimePaths::discover()?;
    let runtime_port = read_runtime_port(&paths);
    let snapshot =
        crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, runtime_port);
    if json_output {
        let rendered = serde_json::to_string_pretty(&snapshot)
            .map_err(|error| format!("cannot serialize permissions status: {error}"))?;
        println!("{rendered}");
    } else {
        let report = permission_report_from_snapshot(&paths.config_dir, &snapshot);
        println!(
            "{}:",
            language.text("Host authorization", "宿主授权", "ホスト認可")
        );
        println!(
            "authorization_state: {}",
            snapshot.authorization_state.as_str()
        );
        println!("ready: {}", snapshot.ready);
        println!("scope: {}", snapshot.scope);
        println!("probe: {}", snapshot.probe);
        if let Some(bundle_path) = snapshot.bundle_path.as_deref() {
            println!("bundle_path: {bundle_path}");
        }
        if let Some(bundle_id) = snapshot.bundle_id.as_deref() {
            println!("bundle_id: {bundle_id}");
        }
        if let Some(host_pid) = snapshot.host_pid {
            println!("host_pid: {host_pid}");
        }
        if let Some(identity) = snapshot.code_identity.as_ref() {
            println!("code_identity: {}", identity.summary());
        }
        if let Some(reason) = snapshot.reason.as_deref() {
            println!("reason: {reason}");
        }
        if let Some(next_step) = snapshot.next_step.as_deref() {
            println!("next_step: {next_step}");
        }
        println!();
        println!(
            "{}:",
            language.text("Legacy broker", "兼容 broker", "互換 broker")
        );
        println!("status: {}", report.state.as_str());
        println!("hint: {}", report.hint);
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn permission_report_from_snapshot(
    config_dir: &Path,
    snapshot: &crate::tcc_auth::RuntimeTccAuthSnapshot,
) -> PermissionReport {
    let broker_path = tcc_broker::broker_path(config_dir);
    let broker_installed = tcc_broker::status(&broker_path).is_some();
    let update_available = broker_update_available(config_dir);
    let state = match snapshot.authorization_state {
        crate::single_host::TccAuthorizationState::Granted => {
            #[cfg(any(target_os = "macos", test))]
            {
                PermissionState::Granted
            }
            #[cfg(not(any(target_os = "macos", test)))]
            {
                PermissionState::NotApplicable
            }
        }
        crate::single_host::TccAuthorizationState::Required
        | crate::single_host::TccAuthorizationState::PendingVerification
        | crate::single_host::TccAuthorizationState::AuthorizationLost => {
            #[cfg(any(target_os = "macos", test))]
            {
                if snapshot.probe == "denied" {
                    PermissionState::Denied
                } else if snapshot.probe == "timeout" {
                    PermissionState::Timeout
                } else {
                    PermissionState::NeedsSetup
                }
            }
            #[cfg(not(any(target_os = "macos", test)))]
            {
                PermissionState::NotApplicable
            }
        }
        crate::single_host::TccAuthorizationState::Unknown => {
            #[cfg(any(target_os = "macos", test))]
            {
                PermissionState::Unknown
            }
            #[cfg(not(any(target_os = "macos", test)))]
            {
                PermissionState::NotApplicable
            }
        }
        crate::single_host::TccAuthorizationState::NotApplicable => {
            #[cfg(not(target_os = "macos"))]
            {
                PermissionState::NotApplicable
            }
            #[cfg(target_os = "macos")]
            {
                PermissionState::Unknown
            }
        }
    };
    let probe: &'static str = match snapshot.probe.as_str() {
        "ok" => "ok",
        "host_verified" => "host_verified",
        "denied" => "denied",
        "timeout" => "timeout",
        "pending_verification" => "pending_verification",
        "foreign_signer" => "foreign_signer",
        "host_unreachable" => "host_unreachable",
        "not_applicable" => "not_applicable",
        "probe_target_absent" => "probe_target_absent",
        _ => "unknown",
    };
    let hint = {
        #[cfg(not(any(target_os = "macos", test)))]
        {
            HINT_NOT_APPLICABLE.to_owned()
        }
        #[cfg(any(target_os = "macos", test))]
        {
            snapshot
                .next_step
                .clone()
                .or_else(|| snapshot.reason.clone())
                .unwrap_or_else(|| state.hint().to_owned())
        }
    };
    PermissionReport {
        state,
        broker_installed,
        broker_path,
        broker_update_available: update_available,
        probe,
        hint,
    }
}

pub(crate) fn documents_permission_from_snapshot(
    snapshot: &crate::tcc_auth::RuntimeTccAuthSnapshot,
) -> crate::macos_privacy::DocumentsPermission {
    match snapshot.authorization_state {
        crate::single_host::TccAuthorizationState::Granted => {
            crate::macos_privacy::DocumentsPermission::Available
        }
        crate::single_host::TccAuthorizationState::Required
        | crate::single_host::TccAuthorizationState::PendingVerification
        | crate::single_host::TccAuthorizationState::AuthorizationLost => {
            if snapshot.probe == "timeout" {
                crate::macos_privacy::DocumentsPermission::TimedOut
            } else {
                crate::macos_privacy::DocumentsPermission::Unavailable
            }
        }
        crate::single_host::TccAuthorizationState::Unknown => {
            crate::macos_privacy::DocumentsPermission::ProbeFailed(
                snapshot
                    .reason
                    .clone()
                    .unwrap_or_else(|| "host_tcc_unknown".to_owned()),
            )
        }
        crate::single_host::TccAuthorizationState::NotApplicable => {
            crate::macos_privacy::DocumentsPermission::NotApplicable
        }
    }
}

pub(crate) fn collect_status() -> Result<PermissionReport, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let config_dir = crate::paths::RuntimePaths::discover()?.config_dir;
        let path = tcc_broker::broker_path(&config_dir);
        Ok(PermissionReport {
            state: PermissionState::NotApplicable,
            broker_installed: tcc_broker::status(&path).is_some(),
            broker_path: path,
            broker_update_available: false,
            probe: "skipped",
            hint: HINT_NOT_APPLICABLE.to_owned(),
        })
    }

    #[cfg(target_os = "macos")]
    {
        let paths = crate::paths::RuntimePaths::discover()?;
        let runtime_port = read_runtime_port(&paths);
        let snapshot =
            crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, runtime_port);
        Ok(permission_report_from_snapshot(
            &paths.config_dir,
            &snapshot,
        ))
    }
}

fn run_grant(language: crate::locale::Locale) -> Result<ExitCode, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = language;
        println!("authorization_state: not_applicable");
        println!("ready: false");
        println!("scope: not_applicable");
        println!("hint: {HINT_NOT_APPLICABLE}");
        Ok(ExitCode::SUCCESS)
    }

    #[cfg(target_os = "macos")]
    {
        let _ = language;
        let paths = crate::paths::RuntimePaths::discover()?;
        let runtime_port = read_runtime_port(&paths);
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine user HOME directory".to_owned())?;
        if crate::service_manager::pending_first_app_bundle(&paths.config_dir, &home)?.is_some() {
            return crate::service_manager::grant_first_app();
        }
        let bundle_path = crate::tcc_auth::managed_host_bundle_path(&home);
        crate::tcc_auth::validate_launchservices_bundle_location(&bundle_path, &home)?;

        let current =
            crate::tcc_auth::collect_managed_host_tcc_status(&paths.config_dir, runtime_port);
        if current.authorization_state == crate::single_host::TccAuthorizationState::Granted
            && current.ready
        {
            println!("authorization_state: granted");
            println!("ready: true");
            println!("scope: {}", current.scope);
            println!("bundle_path: {}", bundle_path.display());
            println!(
                "bundle_id: {}",
                crate::macos_privacy::STABLE_CODE_IDENTIFIER
            );
            return Ok(ExitCode::SUCCESS);
        }

        let token = std::env::var("HERDR_MCP_TOKEN")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                crate::service_manager::doctor_runtime_token()
                    .ok()
                    .flatten()
            });
        let _ = crate::tcc_auth::record_pending_verification(&paths.config_dir);
        if let Some(token) = token.as_deref() {
            let _ = crate::tcc_auth::request_host_tcc_verify(runtime_port, token, "mark_pending");
        }

        let target_bin = crate::tcc_auth::active_runtime_binary_path(&paths.config_dir);
        let identity = if target_bin.is_file() {
            crate::tcc_auth::inspect_runtime_code_identity(&target_bin)
        } else {
            current
                .code_identity
                .clone()
                .unwrap_or_else(crate::tcc_auth::RuntimeCodeIdentity::unverifiable)
        };

        println!("=== Herdr MCP Full Disk Access Grant ===");
        println!(
            "why: Full Disk Access allows the managed herdr-mcp host to read and run commands in macOS protected folders (Documents, Desktop, Downloads)."
        );
        println!(
            "scope_note: Shell commands spawned by an authorized host inherit Full Disk Access beyond cwd; only authorized command callers can invoke exec."
        );
        println!("bundle_path: {}", bundle_path.display());
        println!(
            "bundle_id: {}",
            crate::macos_privacy::STABLE_CODE_IDENTIFIER
        );
        println!("code_identity: {}", identity.summary());
        if current.authorization_state
            == crate::single_host::TccAuthorizationState::AuthorizationLost
        {
            println!(
                "action_required: Previous grant was lost after a foreign-signer build used the same bundle ID. Remove the old Herdr MCP.app entry in Full Disk Access (`-`), then re-add the bundle above (`+`)."
            );
        }
        println!("steps:");
        println!(
            "  1. In System Settings -> Privacy & Security -> Full Disk Access, locate or add:"
        );
        println!("     {}", bundle_path.display());
        println!(
            "  2. Toggle the switch ON for Herdr MCP.app (macOS may prompt to quit & reopen if running)."
        );
        println!(
            "  3. Keep this terminal open while the managed host verifies access; to revoke later, toggle it OFF in Full Disk Access."
        );

        let dry_run = std::env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_some();
        let interactive = std::io::stdin().is_terminal()
            || std::io::stdout().is_terminal()
            || std::io::stderr().is_terminal();
        let ssh_only = std::env::var_os("SSH_CONNECTION").is_some()
            && std::env::var_os("TERM_PROGRAM").is_none();

        if dry_run {
            println!("opened: skipped (dry_run)");
            println!("authorization_state: pending_verification");
            println!("ready: false");
            println!("next_step: {}", crate::tcc_auth::TCC_GRANT_NEXT_STEP);
            return Ok(ExitCode::from(2));
        }

        if interactive && !ssh_only {
            match open_full_disk_access_settings() {
                Ok(()) => println!("opened: Full Disk Access"),
                Err(error) => {
                    println!("opened: false");
                    println!("settings_open_failed: {error}");
                }
            }
        } else {
            println!(
                "opened: skipped (non-interactive or SSH session; open Privacy & Security -> Full Disk Access manually)"
            );
        }

        let Some(token) = token else {
            println!("authorization_state: pending_verification");
            println!("ready: false");
            println!(
                "reason: managed host bearer token unavailable; start/install the managed host, then run `herdr-mcp permissions grant`"
            );
            return Ok(ExitCode::from(2));
        };

        if !interactive {
            match crate::tcc_auth::request_host_tcc_verify(runtime_port, &token, "verify") {
                Ok(verified)
                    if verified.authorization_state
                        == crate::single_host::TccAuthorizationState::Granted
                        && verified.ready =>
                {
                    println!("authorization_state: granted");
                    println!("ready: true");
                    println!("probe: {}", verified.probe);
                    return Ok(ExitCode::SUCCESS);
                }
                Ok(unverified) => {
                    let _ = crate::tcc_auth::request_host_tcc_verify(
                        runtime_port,
                        &token,
                        "mark_pending",
                    );
                    let _ = crate::tcc_auth::record_pending_verification(&paths.config_dir);
                    println!("authorization_state: pending_verification");
                    println!("ready: false");
                    println!("probe: {}", unverified.probe);
                    println!("next_step: {}", crate::tcc_auth::TCC_GRANT_NEXT_STEP);
                    return Ok(ExitCode::from(2));
                }
                Err(error) => {
                    println!("authorization_state: pending_verification");
                    println!("ready: false");
                    println!("reason: {error}");
                    println!("next_step: {}", crate::tcc_auth::TCC_GRANT_NEXT_STEP);
                    return Ok(ExitCode::from(2));
                }
            }
        }

        println!("Waiting up to 120s for managed host verification (Ctrl+C to cancel)...");
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            match crate::tcc_auth::request_host_tcc_verify(runtime_port, &token, "verify") {
                Ok(verified)
                    if verified.authorization_state
                        == crate::single_host::TccAuthorizationState::Granted
                        && verified.ready =>
                {
                    println!("authorization_state: granted");
                    println!("ready: true");
                    println!("probe: {}", verified.probe);
                    return Ok(ExitCode::SUCCESS);
                }
                Ok(_) => {}
                Err(error) => {
                    println!("authorization_state: pending_verification");
                    println!("ready: false");
                    println!("reason: {error}");
                    println!("next_step: {}", crate::tcc_auth::TCC_GRANT_NEXT_STEP);
                    return Ok(ExitCode::from(2));
                }
            }
            if std::time::Instant::now() >= deadline {
                let _ =
                    crate::tcc_auth::request_host_tcc_verify(runtime_port, &token, "mark_pending");
                let _ = crate::tcc_auth::record_pending_verification(&paths.config_dir);
                println!("authorization_state: pending_verification");
                println!("ready: false");
                println!("reason: timed_out_waiting_for_full_disk_access");
                println!("next_step: {}", crate::tcc_auth::TCC_GRANT_NEXT_STEP);
                return Ok(ExitCode::from(2));
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

#[cfg(target_os = "macos")]
fn collect_macos_status(force_probe: bool) -> Result<PermissionReport, String> {
    let config_dir = crate::paths::RuntimePaths::discover()?.config_dir;
    let path = tcc_broker::broker_path(&config_dir);
    let installed = tcc_broker::status(&path).is_some();
    let update_available = broker_update_available(&config_dir);
    if !installed {
        return Ok(PermissionReport {
            state: PermissionState::NeedsSetup,
            broker_installed: false,
            broker_path: path,
            broker_update_available: false,
            probe: "skipped",
            hint: HINT_SETUP.to_owned(),
        });
    }
    if !force_probe && authorization_required(&config_dir)? {
        return Ok(PermissionReport {
            state: PermissionState::NeedsSetup,
            broker_installed: true,
            broker_path: path,
            broker_update_available: update_available,
            probe: "skipped_authorization_pending",
            hint: HINT_DENIED.to_owned(),
        });
    }
    let (state, probe) = classify_probe(probe_protected_path(&path));
    let hint = state.hint().to_owned();
    Ok(PermissionReport {
        state,
        broker_installed: true,
        broker_path: path,
        broker_update_available: update_available,
        probe,
        hint,
    })
}

pub(crate) fn doctor_layer_from(report: &Result<PermissionReport, String>) -> String {
    match report {
        Ok(report) => format!(
            "LAYER macos-permissions status={} broker={} update_available={} probe={} hint={}",
            report.state.as_str(),
            if report.broker_installed {
                "installed"
            } else {
                "missing"
            },
            report.broker_update_available,
            report.probe,
            report.hint
        ),
        Err(error) => format!("LAYER macos-permissions status=unknown broker=unknown hint={error}"),
    }
}

pub(crate) fn report_doctor_pass(report: &PermissionReport) -> bool {
    #[cfg(target_os = "macos")]
    {
        report.state.doctor_pass()
    }
    #[cfg(not(target_os = "macos"))]
    {
        report.state.doctor_pass()
    }
}

#[cfg(target_os = "macos")]
fn print_status(report: &PermissionReport) {
    println!("status: {}", report.state.as_str());
    println!("broker: {}", report.broker_path.display());
    println!("broker_installed: {}", report.broker_installed);
    println!(
        "broker_update_available: {}",
        report.broker_update_available
    );
    if let Some(config_dir) = report.broker_path.parent().and_then(Path::parent) {
        let upgrade = tcc_broker::upgrade_status(config_dir);
        println!(
            "broker_installed_revision: {}",
            upgrade
                .installed_revision
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_owned())
        );
        println!("broker_candidate_revision: {}", upgrade.candidate_revision);
        println!(
            "broker_identity_compatible: {}",
            upgrade
                .identity_compatible
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        );
        println!(
            "broker_update_requires_reauthorization: {}",
            upgrade.update_requires_reauthorization
        );
    }
    println!("probe: {}", report.probe);
    println!("hint: {}", report.hint);
}

fn run_setup(upgrade_broker: bool) -> Result<ExitCode, String> {
    let config_dir = crate::paths::RuntimePaths::discover()?.config_dir;
    let upgrade = tcc_broker::upgrade_status(&config_dir);
    if upgrade_broker && upgrade.update_available {
        if upgrade.update_requires_reauthorization {
            tcc_broker::migrate_for_explicit_reauthorization(&config_dir)?;
        } else {
            tcc_broker::install(&config_dir, true)?;
        }
    }
    let sync = preserve_or_install_broker(&config_dir)?;
    let target_path = {
        let runtime_bin = crate::tcc_auth::active_runtime_binary_path(&config_dir);
        if runtime_bin.is_file() {
            runtime_bin
        } else {
            sync.path.clone()
        }
    };
    let target_identity = crate::tcc_auth::inspect_runtime_code_identity(&target_path);
    for line in crate::tcc_auth::format_permissions_setup_guidance(&target_path, &target_identity) {
        println!("{line}");
    }
    println!("broker: {}", sync.path.display());
    println!("broker_installed: {}", sync.installed);
    println!("broker_update_available: {}", sync.broker_update_available);
    #[cfg(target_os = "macos")]
    {
        mark_authorization_required(&config_dir)?;
        let _ = crate::tcc_auth::record_reauth_required_for_identity(
            &config_dir,
            target_identity,
            "permissions_setup_requested",
        );
        if std::env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_some() {
            println!("opened: skipped");
        } else {
            match open_full_disk_access_settings() {
                Ok(()) => println!("opened: Full Disk Access"),
                Err(error) => {
                    println!("opened: false");
                    println!("settings_open_failed: {error}");
                }
            }
        }
        println!(
            "hint: this does not grant permission; click Allow once for the target above, then run `herdr-mcp permissions verify`"
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("status: not_applicable");
        println!("hint: {HINT_NOT_APPLICABLE}");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy)]
struct PermissionOnboardingCopy {
    locate_error: &'static str,
    state_error: &'static str,
    required: &'static str,
    target: &'static str,
    verify: &'static str,
    setup: &'static str,
    open_error: &'static str,
}

#[cfg(any(target_os = "macos", test))]
fn permission_onboarding_copy(language: crate::locale::Locale) -> PermissionOnboardingCopy {
    PermissionOnboardingCopy {
        locate_error: language.text(
            "macOS permissions: unable to locate stable broker",
            "macOS 权限：无法定位稳定 broker",
            "macOS 権限: stable broker を特定できません",
        ),
        state_error: language.text(
            "macOS permissions: unable to read onboarding state",
            "macOS 权限：无法读取引导状态",
            "macOS 権限: onboarding 状態を読み取れません",
        ),
        required: language.text(
            "macOS permissions: Full Disk Access is required for uninterrupted access to protected project folders",
            "macOS 权限：要持续访问受保护的项目目录，需要授予“完全磁盘访问权限”",
            "macOS 権限: 保護されたプロジェクトフォルダへ継続的にアクセスするには「フルディスクアクセス」が必要です",
        ),
        target: language.text("permission target", "授权目标", "権限付与対象"),
        verify: language.text(
            "after granting access, run `herdr-mcp permissions verify`",
            "授权完成后运行 `herdr-mcp permissions verify`",
            "権限を付与した後に `herdr-mcp permissions verify` を実行してください",
        ),
        setup: language.text(
            "run `herdr-mcp permissions grant` to open Full Disk Access settings",
            "运行 `herdr-mcp permissions grant` 打开“完全磁盘访问权限”设置",
            "`herdr-mcp permissions grant` を実行して「フルディスクアクセス」設定を開いてください",
        ),
        open_error: language.text(
            "macOS permissions: could not open Full Disk Access settings",
            "macOS 权限：无法打开“完全磁盘访问权限”设置",
            "macOS 権限: 「フルディスクアクセス」設定を開けませんでした",
        ),
    }
}

/// Best-effort completion step for an interactive macOS install.
///
/// The service transaction is already committed before this runs. Failure to
/// open System Settings must therefore never roll back a healthy service. The
/// stable broker is installed separately during install preflight; this step
/// only asks the user to authorize that stable broker once.
#[cfg(target_os = "macos")]
pub(crate) fn post_service_install_onboarding(
    instance_is_named: bool,
    language: crate::locale::Locale,
) {
    if instance_is_named {
        return;
    }

    let copy = permission_onboarding_copy(language);
    let config_dir = match crate::paths::RuntimePaths::discover() {
        Ok(paths) => paths.config_dir,
        Err(error) => {
            eprintln!("{}: {error}", copy.locate_error);
            return;
        }
    };
    let pending = match authorization_required(&config_dir) {
        Ok(pending) => pending,
        Err(error) => {
            eprintln!("{}: {error}", copy.state_error);
            return;
        }
    };
    if !pending {
        return;
    }
    let broker_path = tcc_broker::broker_path(&config_dir);

    eprintln!("{}", copy.required);
    eprintln!("{}: {}", copy.target, broker_path.display());
    eprintln!("{}", copy.verify);

    let interactive = std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal();
    let dry_run = std::env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_some();
    if !should_open_full_disk_access_onboarding(PermissionState::NeedsSetup, interactive, dry_run) {
        eprintln!("{}", copy.setup);
        return;
    }

    if let Err(error) = open_full_disk_access_settings() {
        eprintln!("{}: {error}", copy.open_error);
    }
}

#[cfg(any(target_os = "macos", test))]
fn should_open_full_disk_access_onboarding(
    state: PermissionState,
    interactive: bool,
    dry_run: bool,
) -> bool {
    interactive
        && !dry_run
        && matches!(
            state,
            PermissionState::Denied
                | PermissionState::NeedsSetup
                | PermissionState::Unknown
                | PermissionState::Timeout
        )
}

fn run_verify() -> Result<ExitCode, String> {
    #[cfg(not(target_os = "macos"))]
    {
        println!("status: not_applicable");
        println!("hint: {HINT_NOT_APPLICABLE}");
        Ok(ExitCode::SUCCESS)
    }

    #[cfg(target_os = "macos")]
    {
        let report = verify_status_for_hm()?;
        print_status(&report);
        // TCC verification must not make the rotating runtime (or a git child
        // spawned by it) the responsible client. The broker probe validates
        // read_dir + W_OK on ~/Documents without mutation. `herdr_git` is
        // separately routed through the broker during real MCP use.
        println!("git_common_dir: skipped (broker-owned MCP path)");
        println!("git_status: skipped (verify with herdr_git after setup)");
        println!(
            "write_gate: {}",
            if report.state == PermissionState::Granted {
                "granted (broker probe)"
            } else {
                "skipped"
            }
        );
        Ok(if report.state == PermissionState::Granted {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        })
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn verify_status_for_hm() -> Result<PermissionReport, String> {
    let paths = crate::paths::RuntimePaths::discover()?;
    let runtime_port = read_runtime_port(&paths);
    let token = std::env::var("HERDR_MCP_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            crate::service_manager::doctor_runtime_token()
                .ok()
                .flatten()
        });
    if let Some(token) = token.as_deref()
        && let Ok(snapshot) =
            crate::tcc_auth::request_host_tcc_verify(runtime_port, token, "verify")
    {
        return Ok(permission_report_from_snapshot(
            &paths.config_dir,
            &snapshot,
        ));
    }

    let config_dir = paths.config_dir;
    let report = collect_macos_status(true)?;
    let ok = report.state == PermissionState::Granted;
    let auth_state = match report.state {
        PermissionState::Granted => crate::single_host::TccAuthorizationState::Granted,
        PermissionState::Denied | PermissionState::NeedsSetup | PermissionState::Timeout => {
            crate::single_host::TccAuthorizationState::Required
        }
        PermissionState::Unknown => crate::single_host::TccAuthorizationState::Unknown,
        #[cfg(test)]
        PermissionState::NotApplicable => crate::single_host::TccAuthorizationState::NotApplicable,
    };
    let auth_reason = (!ok).then(|| format!("permissions_verify_{}", report.state.as_str()));
    if ok {
        clear_authorization_required(&config_dir)?;
        tcc_broker::finalize_explicit_reauthorization(&config_dir)?;
    }
    let _ =
        crate::tcc_auth::record_verify_outcome(&config_dir, auth_state, report.probe, auth_reason);
    Ok(report)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn verify_status_for_hm() -> Result<PermissionReport, String> {
    collect_status()
}

/// Install the broker when missing. An existing broker is a long-lived TCC
/// identity: ordinary runtime byte changes never replace it, and update
/// availability is driven only by the broker compatibility revision.
pub fn preserve_or_install_broker(config_dir: &Path) -> Result<BrokerSync, String> {
    let path = tcc_broker::broker_path(config_dir);
    if tcc_broker::status(&path).is_none() {
        #[cfg(target_os = "macos")]
        mark_authorization_required(config_dir)?;
        tcc_broker::install(config_dir, false)?;
        let info = tcc_broker::status(&path);
        return Ok(BrokerSync {
            path,
            installed: true,
            broker_update_available: false,
            sha256: info.map(|info| info.sha256),
        });
    }
    let info = tcc_broker::status(&path);
    Ok(BrokerSync {
        path,
        installed: true,
        broker_update_available: broker_update_available(config_dir),
        sha256: info.map(|info| info.sha256),
    })
}

#[cfg(any(target_os = "macos", test))]
fn authorization_pending_path(config_dir: &Path) -> PathBuf {
    tcc_broker::broker_path(config_dir)
        .parent()
        .expect("broker path always has a parent")
        .join(AUTHORIZATION_PENDING_FILE)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn authorization_required(config_dir: &Path) -> Result<bool, String> {
    let path = authorization_pending_path(config_dir);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "macOS permission onboarding marker must not be a symlink: {}",
            path.display()
        )),
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(format!(
            "macOS permission onboarding marker must be a regular file: {}",
            path.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect macOS permission onboarding marker {}: {error}",
            path.display()
        )),
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn mark_authorization_required(config_dir: &Path) -> Result<(), String> {
    let path = authorization_pending_path(config_dir);
    if authorization_required(config_dir)? {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "macOS permission onboarding marker has no parent".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "cannot create macOS permission onboarding directory {}: {error}",
            parent.display()
        )
    })?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            format!(
                "cannot create macOS permission onboarding marker {}: {error}",
                path.display()
            )
        })?;
    file.write_all(b"v1\n").map_err(|error| {
        format!(
            "cannot write macOS permission onboarding marker {}: {error}",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn clear_authorization_required(config_dir: &Path) -> Result<(), String> {
    let path = authorization_pending_path(config_dir);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(format!(
            "refusing to remove non-regular macOS permission onboarding marker: {}",
            path.display()
        )),
        Ok(_) => std::fs::remove_file(&path).map_err(|error| {
            format!(
                "cannot clear macOS permission onboarding marker {}: {error}",
                path.display()
            )
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect macOS permission onboarding marker {}: {error}",
            path.display()
        )),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn annotate_service_result(result: &mut Value, config_dir: &Path) {
    match preserve_or_install_broker(config_dir) {
        Ok(sync) => {
            if let Some(object) = result.as_object_mut() {
                object.insert(
                    "broker_path".to_owned(),
                    json!(sync.path.to_string_lossy().into_owned()),
                );
                object.insert("broker_installed".to_owned(), json!(sync.installed));
                object.insert(
                    "broker_update_available".to_owned(),
                    json!(sync.broker_update_available),
                );
                if let Some(sha256) = sync.sha256 {
                    object.insert("broker_sha256".to_owned(), json!(sha256));
                }
            }
        }
        Err(error) => {
            if let Some(object) = result.as_object_mut() {
                object.insert(
                    "broker_path".to_owned(),
                    json!(
                        tcc_broker::broker_path(config_dir)
                            .to_string_lossy()
                            .into_owned()
                    ),
                );
                object.insert("broker_installed".to_owned(), json!(false));
                object.insert("broker_update_available".to_owned(), json!(false));
                object.insert("broker_error".to_owned(), json!(error));
            }
        }
    }
}

pub fn map_fs_git_result(mut value: Value) -> Value {
    // Batch reads carry per-entry results: map each entry so a TCC denial in
    // `reads[i]` gets the same treatment as a single-file denial.
    if let Some(reads) = value.get_mut("reads").and_then(Value::as_array_mut) {
        for entry in reads.iter_mut() {
            *entry = map_fs_git_result(entry.clone());
        }
    }
    if value.get("ok").and_then(Value::as_bool) != Some(false) {
        return value;
    }
    if value.get("code").and_then(Value::as_str) == Some("macos_tcc_access_blocked")
        || value.get("reason").and_then(Value::as_str) == Some("macos_tcc_access_blocked")
        || value.get("code").and_then(Value::as_str)
            == Some(crate::tcc_auth::TCC_AUTHORIZATION_REQUIRED_CODE)
        || value.get("reason").and_then(Value::as_str)
            == Some(crate::tcc_auth::TCC_AUTHORIZATION_REQUIRED_CODE)
    {
        return value;
    }
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("stderr").and_then(Value::as_str))
        .unwrap_or("");
    let code = value.get("code").and_then(Value::as_str).unwrap_or("");
    if (is_protected_timeout(code, message) || is_permission_denied_text(message))
        && let Some(object) = value.as_object_mut()
    {
        object.insert("ok".to_owned(), json!(false));
        object.insert("code".to_owned(), json!("macos_tcc_access_blocked"));
        object.insert("reason".to_owned(), json!("macos_tcc_access_blocked"));
        object.insert("hint".to_owned(), json!(HINT_DENIED));
    }
    value
}

pub fn io_error_to_fs_value(fallback_reason: &str, path: &Path, error: std::io::Error) -> Value {
    if is_permission_denied_io(&error) {
        tcc_blocked_value(path, error.to_string())
    } else {
        json!({
            "ok": false,
            "reason": fallback_reason,
            "path": path.to_string_lossy(),
            "message": error.to_string(),
        })
    }
}

pub fn io_message_to_fs_value(fallback_reason: &str, path: &Path, message: String) -> Value {
    if is_permission_denied_text(&message) {
        tcc_blocked_value(path, message)
    } else {
        json!({
            "ok": false,
            "reason": fallback_reason,
            "path": path.to_string_lossy(),
            "message": message,
        })
    }
}

pub fn git_failure_to_value(root: &Path, action: &str, message: String) -> Value {
    if is_protected_timeout("", &message) || is_permission_denied_text(&message) {
        let mut value = tcc_blocked_value(root, message);
        if let Some(object) = value.as_object_mut() {
            object.insert("root".to_owned(), json!(root.to_string_lossy()));
            object.insert("action".to_owned(), json!(action));
        }
        value
    } else {
        json!({
            "ok": false,
            "root": root.to_string_lossy(),
            "action": action,
            "message": message,
        })
    }
}

pub fn is_permission_denied_io(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EPERM)
        || error.raw_os_error() == Some(libc::EACCES)
}

fn is_permission_denied_text(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("eperm")
}

fn is_protected_timeout(code: &str, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    (code == "broker_failed" && lower.contains("timed out"))
        || lower.contains("broker request timed out")
        || lower.contains("protected-path probe timed out")
}

fn tcc_blocked_value(path: &Path, message: String) -> Value {
    json!({
        "ok": false,
        "code": "macos_tcc_access_blocked",
        "reason": "macos_tcc_access_blocked",
        "path": path.to_string_lossy(),
        "message": message,
        "hint": HINT_DENIED,
    })
}

fn broker_update_available(config_dir: &Path) -> bool {
    tcc_broker::upgrade_status(config_dir).update_available
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeOutcome {
    Granted,
    Denied,
    NotPresent,
    Timeout,
    Failed,
}

#[cfg(target_os = "macos")]
fn probe_protected_path(broker: &Path) -> ProbeOutcome {
    if !broker.is_file() {
        return ProbeOutcome::Failed;
    }
    // Use the same responsibility-disclaimed launch boundary as real MCP
    // broker requests. A normal Command::spawn here can inherit Full Disk
    // Access from Terminal and falsely report the broker as authorized.
    match tcc_broker::run_disclaimed_documents_probe(broker, PROBE_TIMEOUT) {
        Ok(Some(status)) if status.success() => ProbeOutcome::Granted,
        Ok(Some(status)) if status.code() == Some(77) => ProbeOutcome::Denied,
        Ok(Some(status)) if status.code() == Some(66) => ProbeOutcome::NotPresent,
        Ok(Some(_)) => ProbeOutcome::Failed,
        Ok(None) => ProbeOutcome::Timeout,
        Err(_) => ProbeOutcome::Failed,
    }
}

#[cfg(target_os = "macos")]
fn classify_probe(outcome: ProbeOutcome) -> (PermissionState, &'static str) {
    match outcome {
        ProbeOutcome::Granted => (PermissionState::Granted, "ok"),
        ProbeOutcome::Denied => (PermissionState::Denied, "denied"),
        ProbeOutcome::NotPresent => (PermissionState::Granted, "documents_absent"),
        ProbeOutcome::Timeout => (PermissionState::Timeout, "timeout"),
        ProbeOutcome::Failed => (PermissionState::Unknown, "failed"),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn open_full_disk_access_settings() -> Result<(), String> {
    let status = std::process::Command::new("/usr/bin/open")
        .arg(FULL_DISK_ACCESS_SETTINGS_URL)
        .status()
        .map_err(|error| format!("cannot open Privacy & Security: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("open exited {}", status.code().unwrap_or(-1)))
    }
}

#[cfg(test)]
mod tests {
    /// user keeps a working control path | Given a path that is lexically
    /// inside ~/Documents | When the runtime decides whether to delegate to the
    /// broker | Then the decision performs zero real-path probes, so a pending
    /// consent prompt cannot park the caller before any delegation check.
    #[test]
    fn lexical_protection_decision_never_probes_the_filesystem() {
        let home = Path::new("/Users/example");
        super::test_reset_real_path_probes();
        assert!(super::is_protected_user_path_lexical_for_home(
            Path::new("/Users/example/Documents/herdr-mcp/extension"),
            home,
        ));
        assert!(!super::is_protected_user_path_lexical_for_home(
            Path::new("/Users/example/.herdr/worktrees/herdr-mcp"),
            home,
        ));
        assert_eq!(
            super::test_real_path_probes(),
            0,
            "the lexical decision must not resolve any real path"
        );
    }

    /// user sees one machine-readable stall condition | Given a request that
    /// needs a protected path | When the runtime refuses to probe it | Then the
    /// caller gets the structured `tcc_pending` result with a retry action.
    #[test]
    fn tcc_pending_payload_is_machine_readable() {
        let payload = super::tcc_pending_payload("exec", Path::new("/Users/example/Documents/x"));
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["code"], "tcc_pending");
        assert_eq!(payload["retryable"], true);
        assert_eq!(payload["operation"], "exec");
        assert!(
            payload["next_action"]
                .as_str()
                .unwrap_or_default()
                .contains("Documents")
        );
    }

    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-macos-permissions-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn states_have_actionable_hints() {
        for state in [
            PermissionState::Granted,
            PermissionState::Denied,
            PermissionState::NeedsSetup,
            PermissionState::Unknown,
            PermissionState::Timeout,
        ] {
            assert!(!state.hint().is_empty(), "{}", state.as_str());
            assert!(!state.hint().to_ascii_lowercase().contains("granted you"));
        }
        assert!(PermissionState::Denied.hint().contains("Full Disk Access"));
        assert!(
            PermissionState::NeedsSetup
                .hint()
                .contains("permissions grant")
        );
        assert!(PermissionState::Timeout.hint().contains("2s"));
        assert!(
            !PermissionState::NeedsSetup
                .hint()
                .contains("has been granted")
        );
        assert!(PermissionState::Granted.doctor_pass());
        assert!(!PermissionState::Denied.doctor_pass());
        assert!(!PermissionState::Timeout.doctor_pass());
        assert!(!PermissionState::NeedsSetup.doctor_pass());
        assert!(!PermissionState::Unknown.doctor_pass());
        assert_eq!(PermissionState::NotApplicable.as_str(), "not_applicable");
        assert!(PermissionState::NotApplicable.doctor_pass());
    }

    #[test]
    fn non_macos_hint_is_neutral() {
        assert_eq!(
            HINT_NOT_APPLICABLE,
            "not applicable: this command manages macOS privacy/TCC permissions"
        );
        assert!(!HINT_NOT_APPLICABLE.contains("Full Disk Access"));
        assert!(!HINT_NOT_APPLICABLE.contains("permissions grant"));
        assert!(!HINT_NOT_APPLICABLE.contains("permissions verify"));
    }

    #[test]
    fn install_onboarding_copy_tracks_cli_locale() {
        use crate::locale::Locale;

        let en = permission_onboarding_copy(Locale::En);
        let zh = permission_onboarding_copy(Locale::ZhCn);
        let ja = permission_onboarding_copy(Locale::Ja);
        assert!(en.required.contains("Full Disk Access"));
        assert!(zh.required.contains("完全磁盘访问权限"));
        assert!(ja.required.contains("フルディスクアクセス"));
        for copy in [en, zh, ja] {
            assert!(!copy.locate_error.trim().is_empty());
            assert!(!copy.state_error.trim().is_empty());
            assert!(copy.verify.contains("herdr-mcp permissions verify"));
            assert!(copy.setup.contains("herdr-mcp permissions grant"));
            assert!(!copy.target.trim().is_empty());
            assert!(!copy.open_error.trim().is_empty());
        }
    }

    #[test]
    fn install_onboarding_only_opens_full_disk_access_when_interactive() {
        assert!(should_open_full_disk_access_onboarding(
            PermissionState::Denied,
            true,
            false
        ));
        assert!(!should_open_full_disk_access_onboarding(
            PermissionState::Granted,
            true,
            false
        ));
        assert!(!should_open_full_disk_access_onboarding(
            PermissionState::Denied,
            false,
            false
        ));
        assert!(!should_open_full_disk_access_onboarding(
            PermissionState::Denied,
            true,
            true
        ));
        assert!(FULL_DISK_ACCESS_SETTINGS_URL.contains("Privacy_AllFiles"));
    }

    #[cfg(unix)]
    #[test]
    fn authorization_pending_marker_round_trips_and_rejects_symlink() {
        use std::os::unix::fs::symlink;

        let config = temp_dir("authorization-pending");
        mark_authorization_required(&config).unwrap();
        assert!(authorization_required(&config).unwrap());
        clear_authorization_required(&config).unwrap();
        assert!(!authorization_required(&config).unwrap());

        let marker = authorization_pending_path(&config);
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        symlink(config.join("elsewhere"), &marker).unwrap();
        assert!(authorization_required(&config).is_err());
        assert!(clear_authorization_required(&config).is_err());

        let _ = fs::remove_file(&marker);
        let _ = fs::remove_dir_all(&config);
    }

    #[cfg(unix)]
    #[test]
    fn protected_path_detection_resolves_symlinks_into_documents() {
        use std::os::unix::fs::symlink;

        let base = temp_dir("protected-symlink");
        let home = base.join("home");
        let protected = home.join("Documents").join("project");
        let ordinary = base.join("ordinary");
        let alias = base.join("project-link");
        fs::create_dir_all(&protected).unwrap();
        fs::create_dir_all(&ordinary).unwrap();
        symlink(&protected, &alias).unwrap();

        assert!(is_protected_user_path_for_home(&alias, &home));
        assert!(!is_protected_user_path_for_home(&ordinary, &home));

        let _ = fs::remove_file(&alias);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn protected_path_detection_fails_closed_when_realpath_is_unknown() {
        let base = temp_dir("protected-realpath-fail-closed");
        let home = base.join("home");
        fs::create_dir_all(home.join("Documents")).unwrap();

        assert!(is_protected_user_path_for_home(
            &base.join("missing-project"),
            &home
        ));

        let _ = fs::remove_dir_all(&base);
    }

    /// Given a HOME that does not exist yet
    /// When an existing ordinary path outside the protected spellings is decided
    /// Then it is not classified as privacy-protected, because no protected
    /// folder can exist under a missing HOME.
    ///
    /// A caller that observed such a transient HOME (a setup step or a
    /// concurrent test pointing HOME at a not-yet-created directory) used to get
    /// the fail-closed answer and route an ordinary temp path through the
    /// protected transport.
    #[test]
    fn missing_home_keeps_an_ordinary_path_unprotected() {
        let base = temp_dir("missing-home");
        let ordinary = base.join("project");
        fs::create_dir_all(&ordinary).unwrap();
        let missing_home = base.join("home");

        assert!(
            !is_protected_user_path_for_home(&ordinary, &missing_home),
            "a missing HOME cannot contain a protected folder"
        );
        assert!(
            is_protected_user_path_lexical_for_home(
                &missing_home.join("Documents/x"),
                &missing_home
            ),
            "the lexical answer is unchanged for a missing HOME"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn protected_path_detection_is_lexical_for_home_and_firmlink_spellings() {
        let home = Path::new("/Users/example");
        for protected in [
            "/Users/example/Documents/project",
            "/Users/example/Desktop/report.md",
            "/Users/example/Downloads/artifact.zip",
            "/System/Volumes/Data/Users/example/Documents/project",
            "/System/Volumes/Data/Users/example/Desktop/report.md",
            "/System/Volumes/Data/Users/example/Downloads/artifact.zip",
        ] {
            assert!(
                is_protected_user_path_lexical_for_home(Path::new(protected), home),
                "{protected} must be classified without touching the filesystem"
            );
        }
        for ordinary in [
            "/Users/example",
            "/Users/example/code/project",
            "/Users/example/Documents2/project",
            "/Users/other/Documents/project",
            "/System/Volumes/Data/Users/example/code/project",
        ] {
            assert!(
                !is_protected_user_path_lexical_for_home(Path::new(ordinary), home),
                "{ordinary}"
            );
        }
    }

    /// Given a lexically protected path
    /// When the transport for it is decided
    /// Then the decision is made without any filesystem resolution, because a
    /// pending consent prompt would otherwise park the caller inside it.
    #[test]
    fn protected_path_decision_never_resolves_a_real_path() {
        let home = Path::new("/Users/example");
        REAL_PATH_PROBES.with(|count| count.set(0));
        assert!(is_protected_user_path_for_home(
            Path::new("/Users/example/Documents/project"),
            home
        ));
        assert_eq!(
            REAL_PATH_PROBES.with(|count| count.get()),
            0,
            "a lexically protected path must not be probed at all"
        );
    }

    /// Given a probe that cannot finish because macOS is waiting for the user
    /// When the bounded probe runs
    /// Then the caller gives up on its own budget instead of waiting for it,
    /// and the slot stays recorded as parked until the syscall returns.
    #[test]
    fn bounded_probe_returns_without_waiting_for_a_parked_syscall() {
        static SLOT: ProbeSlot = ProbeSlot::new();
        let started = std::time::Instant::now();
        let parked =
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(20), || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                7_u8
            });
        assert_eq!(parked, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "the caller must not wait for the parked worker"
        );
        assert!(
            matches!(*SLOT.lock(), ProbePhase::Parked(_)),
            "a worker that outlived its budget must be recorded as parked"
        );
        SLOT.wait_until_idle();
        assert!(
            *SLOT.lock() == ProbePhase::Idle,
            "the worker must free the slot once it returns"
        );

        // A probe that finishes inside the budget still returns its value, and
        // it releases the slot for the next caller.
        assert_eq!(
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(500), || 7_u8),
            Some(7)
        );
        SLOT.wait_until_idle();
    }

    /// Given one probe already parked in a consent-gated syscall
    /// When more probes are requested
    /// Then no second worker is started and the slot stays held until the parked
    /// syscall really returns.
    #[test]
    fn only_one_probe_worker_is_ever_parked() {
        static SLOT: ProbeSlot = ProbeSlot::new();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let parked =
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(20), move || {
                released
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("the test must release the parked probe worker");
                1_u8
            });
        assert_eq!(parked, None, "the first call times out");

        // The slot is still held by the parked worker, so repeated calls return
        // immediately instead of parking more threads. The budget is far larger
        // than the assertion, so a slow scheduler cannot satisfy the bound by
        // running out the clock.
        for _ in 0..8 {
            let started = std::time::Instant::now();
            assert_eq!(
                run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(500), || 2_u8),
                None
            );
            assert!(
                started.elapsed() < std::time::Duration::from_millis(100),
                "a held slot must answer without waiting for the budget"
            );
        }

        // Once the parked syscall returns, the slot frees itself.
        release.send(()).unwrap();
        SLOT.wait_until_idle();
        assert_eq!(
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(500), || 3_u8),
            Some(3)
        );
        SLOT.wait_until_idle();
    }

    /// Given a probe that is still inside its own budget
    /// When a second caller asks for the slot
    /// Then it waits for the healthy probe instead of failing closed, and runs
    /// its own probe once the slot is free.
    #[test]
    fn concurrent_caller_waits_for_a_running_probe_instead_of_failing_closed() {
        static SLOT: ProbeSlot = ProbeSlot::new();
        let (started, started_rx) = std::sync::mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(500), move || {
                let _ = started.send(());
                std::thread::sleep(std::time::Duration::from_millis(60));
                1_u8
            })
        });
        // The first caller claims the slot before spawning, so the slot is
        // `Running` by the time the probe body signals.
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the first probe must start");
        let waited = std::time::Instant::now();
        let second =
            run_exclusive_probe_bounded(&SLOT, std::time::Duration::from_millis(500), || 2_u8);
        assert_eq!(
            second,
            Some(2),
            "a healthy in-flight probe must not be refused"
        );
        assert!(
            waited.elapsed() >= std::time::Duration::from_millis(30),
            "the second caller must wait for the running probe"
        );
        assert_eq!(finish(first), Some(1));
        SLOT.wait_until_idle();
    }

    /// Given many threads asking for the slot at the same time
    /// When every probe is short enough to finish well inside the budget
    /// Then every call succeeds instead of being refused as a parked probe.
    ///
    /// This is the regression for the default multi-threaded `cargo test`
    /// failure, where the slot's single boolean made concurrent ordinary probes
    /// time out and made `is_protected_user_path` fail closed.
    #[test]
    fn concurrent_healthy_probes_never_report_a_timeout() {
        static SLOT: ProbeSlot = ProbeSlot::new();
        let mut threads = Vec::with_capacity(8);
        for _ in 0..8 {
            threads.push(std::thread::spawn(|| {
                let mut answered = 0;
                for _ in 0..50 {
                    if run_exclusive_probe_bounded(
                        &SLOT,
                        std::time::Duration::from_millis(500),
                        || std::thread::sleep(std::time::Duration::from_micros(200)),
                    )
                    .is_some()
                    {
                        answered += 1;
                    }
                }
                answered
            }));
        }
        for thread in threads {
            assert_eq!(finish(thread), 50, "a healthy probe must never be refused");
        }
        SLOT.wait_until_idle();
    }

    /// Given an ordinary, existing path outside the protected spellings
    /// When many threads ask whether it is privacy-protected at once
    /// Then every answer is "not protected": ordinary probes queue behind each
    /// other instead of being mistaken for a parked consent prompt.
    #[test]
    fn concurrent_protection_checks_do_not_fail_closed() {
        let home = std::env::temp_dir();
        let path = home.clone();
        let mut threads = Vec::with_capacity(8);
        for _ in 0..8 {
            let (path, home) = (path.clone(), home.clone());
            threads.push(std::thread::spawn(move || {
                (0..8)
                    .map(|_| is_protected_user_path_for_home(&path, &home))
                    .collect::<Vec<_>>()
            }));
        }
        for thread in threads {
            assert_eq!(
                finish(thread),
                vec![false; 8],
                "an ordinary path must never be classified as privacy-protected"
            );
        }
    }

    /// APFS is case-insensitive by default, so a case-variant spelling names the
    /// same protected folder and must never reach the direct-probe branch.
    #[cfg(target_os = "macos")]
    #[test]
    fn protected_path_detection_is_case_insensitive_on_macos() {
        let home = Path::new("/Users/example");
        for protected in [
            "/Users/example/documents/project",
            "/Users/example/DESKTOP/report.md",
            "/Users/example/downloads/artifact.zip",
            "/Users/example/DocuMents/project",
        ] {
            assert!(
                is_protected_user_path_lexical_for_home(Path::new(protected), home),
                "{protected} names a protected folder on a case-insensitive volume"
            );
        }
        assert!(!is_protected_user_path_lexical_for_home(
            Path::new("/Users/example/code/project"),
            home
        ));
    }

    fn finish<T>(handle: std::thread::JoinHandle<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !handle.is_finished() {
            assert!(std::time::Instant::now() < deadline, "worker stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        handle.join().unwrap()
    }

    /// Given the stable broker child that owns macOS protected-folder access
    /// When the runtime decides whether it may probe directly
    /// Then only the broker may probe; every rotating runtime generation may not.
    ///
    /// macOS-only: off macOS nothing is privacy-protected, so
    /// `runtime_must_not_probe` is false for every path by design.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_the_stable_broker_may_probe_a_protected_folder() {
        let _guard = crate::test_env::lock();
        let previous_home = std::env::var_os("HOME");
        let previous_child = std::env::var_os("HERDR_MCP_TCC_BROKER_CHILD");
        unsafe {
            std::env::set_var("HOME", "/Users/example");
            std::env::remove_var("HERDR_MCP_TCC_BROKER_CHILD");
        }
        let protected = Path::new("/Users/example/Documents/project");
        assert!(runtime_must_not_probe(protected));
        assert!(!runtime_must_not_probe(Path::new(
            "/Users/example/code/project"
        )));

        unsafe {
            std::env::set_var("HERDR_MCP_TCC_BROKER_CHILD", "1");
        }
        assert!(
            !runtime_must_not_probe(protected),
            "the stable broker is the authorized client"
        );

        unsafe {
            match previous_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match previous_child {
                Some(value) => std::env::set_var("HERDR_MCP_TCC_BROKER_CHILD", value),
                None => std::env::remove_var("HERDR_MCP_TCC_BROKER_CHILD"),
            }
        }
    }

    /// Given a non-macOS target
    /// When protected-path probing is evaluated
    /// Then nothing is classified as protected and no folder is reserved, because
    /// Documents/Desktop/Downloads privacy is a macOS-only concept.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn protected_path_probing_is_macos_only() {
        let protected = Path::new("/Users/example/Documents/project");
        assert!(!is_protected_user_path_lexical(protected));
        assert!(!runtime_must_not_probe(protected));
        assert!(!is_protected_user_path(protected));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn user_ordinary_git_markers_preserve_gitdir_routing_and_refuse_protected_aliases() {
        use std::os::unix::fs::symlink;

        // Given both an idle slot and a parked slot isolated in a child process.
        const CHILD: &str = "HERDR_TEST_GIT_MARKER_PARKED";
        let parked = std::env::var_os(CHILD).is_some();
        if !parked {
            assert!(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env(CHILD, "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let _guard = crate::test_env::lock();
        let _release = parked.then(park_path_probe);
        let base = temp_dir("ordinary-git-marker").canonicalize().unwrap();
        let checkout = base.join("checkout");
        let marker = checkout.join(".git");
        let git_dir = base.join("metadata");
        // When Git uses a directory or an ordinary gitfile.
        // Then both stay local even during a consent prompt.
        fs::create_dir_all(&marker).unwrap();
        assert!(!project_path_needs_protected_transport(&checkout));
        fs::remove_dir(&marker).unwrap();
        fs::create_dir(&git_dir).unwrap();
        for target in [Path::new("../metadata"), git_dir.as_path()] {
            fs::write(&marker, format!("gitdir: {}\n", target.display())).unwrap();
            assert!(!project_path_needs_protected_transport(&checkout));
        }
        // When a symlink precedes a parent step, then it cannot be erased lexically.
        fs::create_dir_all(base.join("Documents/sub")).unwrap();
        fs::create_dir(base.join("Documents/metadata")).unwrap();
        fs::create_dir(checkout.join("metadata")).unwrap();
        symlink("../Documents/sub", checkout.join("alias")).unwrap();
        fs::write(&marker, "gitdir: alias/../metadata\n").unwrap();
        assert!(git_marker_needs_protected_transport(&checkout, &base));
        fs::remove_file(&marker).unwrap();
        fs::write(base.join("Documents/file"), "gitdir: ../metadata\n").unwrap();
        symlink("../Documents/file", &marker).unwrap();
        assert!(git_marker_needs_protected_transport(&checkout, &base));
        fs::remove_file(&marker).unwrap();
        symlink("../Documents", &marker).unwrap();
        assert!(git_marker_needs_protected_transport(&checkout, &base));
        fs::remove_file(&marker).unwrap();
        symlink(".git", &marker).unwrap();
        assert!(project_path_needs_protected_transport(&checkout));
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn linked_worktree_with_protected_git_metadata_uses_protected_transport() {
        let base = temp_dir("protected-linked-worktree");
        let checkout = base.join("checkout");
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        fs::create_dir_all(&checkout).unwrap();
        fs::write(
            checkout.join(".git"),
            format!(
                "gitdir: {}\n",
                home.join("Documents/repo/.git/worktrees/feature").display()
            ),
        )
        .unwrap();

        assert!(project_path_needs_protected_transport(&checkout));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn doctor_permission_layer_tracks_broker_access_only() {
        let report = PermissionReport {
            state: PermissionState::Granted,
            broker_installed: true,
            broker_path: PathBuf::from("/tmp/herdr-mcp-broker"),
            broker_update_available: true,
            probe: "ok",
            hint: "protected path readable".to_owned(),
        };
        assert!(report_doctor_pass(&report));
        let layer = doctor_layer_from(&Ok(report));
        assert!(layer.contains("status=granted"));
        assert!(layer.contains("update_available=true"));
        assert!(!layer.contains("exec_host"));
    }

    #[test]
    fn maps_eperm_and_timeout_but_not_not_found() {
        let path = Path::new("/tmp/example");
        let denied = std::io::Error::from_raw_os_error(libc::EPERM);
        let value = io_error_to_fs_value("read_failed", path, denied);
        assert_eq!(value["code"], "macos_tcc_access_blocked");
        assert_eq!(value["reason"], "macos_tcc_access_blocked");

        let missing = std::io::Error::from(ErrorKind::NotFound);
        let value = io_error_to_fs_value("read_failed", path, missing);
        assert_eq!(value["reason"], "read_failed");
        assert_ne!(value["code"], "macos_tcc_access_blocked");

        let timed_out = json!({
            "ok": false,
            "code": "broker_failed",
            "message": "broker request timed out"
        });
        let mapped = map_fs_git_result(timed_out);
        assert_eq!(mapped["code"], "macos_tcc_access_blocked");

        let unrelated = json!({
            "ok": false,
            "reason": "outside_managed_roots",
            "message": "not in a project"
        });
        let mapped = map_fs_git_result(unrelated);
        assert_eq!(mapped["reason"], "outside_managed_roots");
        assert_ne!(
            mapped.get("code").and_then(Value::as_str),
            Some("macos_tcc_access_blocked")
        );
    }

    #[test]
    fn git_timeout_without_permission_text_is_not_tcc() {
        let value = git_failure_to_value(
            Path::new("/tmp/repo"),
            "status",
            "git command timed out after 15000ms".to_owned(),
        );
        assert_eq!(value["message"], "git command timed out after 15000ms");
        assert_ne!(value["code"], "macos_tcc_access_blocked");

        let value = git_failure_to_value(
            Path::new("/tmp/repo"),
            "status",
            "fatal: Operation not permitted".to_owned(),
        );
        assert_eq!(value["code"], "macos_tcc_access_blocked");
    }

    #[cfg(unix)]
    #[test]
    fn chmod_zero_file_is_permission_denied_not_not_found() {
        let dir = temp_dir("chmod");
        let file = dir.join("secret.txt");
        fs::write(&file, "hello").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o000);
        fs::set_permissions(&file, permissions).unwrap();
        let error = fs::read(&file).unwrap_err();
        assert!(is_permission_denied_io(&error) || error.kind() == ErrorKind::PermissionDenied);
        let value = io_error_to_fs_value("read_failed", &file, error);
        assert_eq!(value["code"], "macos_tcc_access_blocked");
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&file, permissions).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserve_or_install_ignores_runtime_byte_changes_at_same_broker_revision() {
        let dir = temp_dir("preserve");
        let config = dir.join("config");
        let target = tcc_broker::broker_path(&config);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"existing-stable-broker").unwrap();
        fs::write(
            tcc_broker::broker_metadata_path(&config),
            format!(
                "{{\"schema_version\":1,\"compat_revision\":{},\"preferred_signing_identifier\":\"{}\"}}",
                tcc_broker::BROKER_COMPAT_REVISION,
                tcc_broker::BROKER_SIGNING_IDENTIFIER
            ),
        )
        .unwrap();
        let sync = preserve_or_install_broker(&config).unwrap();
        assert!(!sync.broker_update_available);
        assert_eq!(
            tcc_broker::installed_compat_revision(&config),
            Some(tcc_broker::BROKER_COMPAT_REVISION)
        );
        assert_eq!(fs::read(&target).unwrap(), b"existing-stable-broker");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Given a bounded probe slot whose worker thread fails to spawn
    /// When `run_exclusive_probe_bounded_with_spawner` handles the spawn error
    /// Then it releases the slot back to `Idle`, reports `SpawnFailed`, and allows subsequent probes.
    #[test]
    fn user_exclusive_probe_spawn_failure_releases_slot_and_reports_spawn_error() {
        static SLOT: ProbeSlot = ProbeSlot::new();
        let res = run_exclusive_probe_bounded_with_spawner(
            &SLOT,
            "herdr-tcc-probe-test",
            Duration::from_secs(2),
            || 7_u8,
            |_, _| Err(std::io::Error::from(ErrorKind::WouldBlock)),
        );
        assert!(matches!(
            res,
            ExclusiveProbeResult::SpawnFailed(error) if error.kind() == ErrorKind::WouldBlock
        ));
        assert!(!SLOT.is_parked());
        assert!(*SLOT.lock() == ProbePhase::Idle);

        let next = run_exclusive_probe_bounded_named(
            &SLOT,
            "herdr-tcc-probe-test",
            Duration::from_secs(2),
            || 42_u8,
        );
        assert!(matches!(next, ExclusiveProbeResult::Completed(42)));
        SLOT.wait_until_idle();
    }

    /// user keeps protection across Data firmlink aliases | Given HOME spelled with
    /// `/System/Volumes/Data` | When checking a primary `/Users/.../Documents` path |
    /// Then lexical detection normalizes both directions and classifies it protected.
    #[test]
    fn user_protected_path_lexical_normalizes_firmlink_home_both_ways() {
        let firmlink_home = Path::new("/System/Volumes/Data/Users/example");
        let primary_home = Path::new("/Users/example");
        for (home, candidate) in [
            (firmlink_home, "/Users/example/Documents/project"),
            (firmlink_home, "/Users/example/Desktop/note.md"),
            (firmlink_home, "/Users/example/Downloads/archive.zip"),
            (
                firmlink_home,
                "/System/Volumes/Data/Users/example/Documents/project",
            ),
            (
                primary_home,
                "/System/Volumes/Data/Users/example/Documents/project",
            ),
            (primary_home, "/Users/example/Documents/project"),
        ] {
            assert!(
                is_protected_user_path_lexical_for_home(Path::new(candidate), home),
                "{candidate} must be protected for home {}",
                home.display()
            );
        }
    }

    /// user never runs ordinary path resolution past deadline | Given an already-expired
    /// probe deadline | When `bounded_real_path` is called for an existing ordinary path |
    /// Then it fails closed with `TimedOut` before attempting ordinary resolution.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_bounded_real_path_checks_expired_deadline_before_ordinary_resolution() {
        let _guard = crate::test_env::lock();
        let dir = temp_dir("expired-deadline");
        let canonical = dir.canonicalize().unwrap();
        let expired = std::time::Instant::now() - Duration::from_secs(1);
        let outcome = with_probe_deadline(expired, || bounded_real_path(&canonical));
        assert_eq!(outcome, BoundedRealPath::TimedOut);
        let _ = fs::remove_dir_all(&dir);
    }

    /// user never touches potentially TCC-protected locations synchronously | Given
    /// iCloud `~/Library/Mobile Documents`, `~/Library/*`, `~/.Trash`, another user's
    /// home under `/Users/<other>`, `/Volumes/...`, `/Network/...`, or Data-firmlink
    /// aliases | When ordinary path precheck runs before the first syscall | Then all of
    /// them are excluded to the bounded single slot while genuine ordinary paths resolve.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_ordinary_path_excludes_potentially_tcc_locations_before_first_syscall() {
        let _guard = crate::test_env::lock();
        let base = temp_dir("ordinary-exclusions").canonicalize().unwrap();
        let home = base.join("home");
        let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs/proj");
        let mail = home.join("Library/Mail");
        let trash = home.join(".Trash/old");
        let docs = home.join("Documents/proj");
        let ordinary = base.join("workspace/proj");
        let home_code = home.join("code/proj");
        for dir in [&icloud, &mail, &trash, &docs, &ordinary, &home_code] {
            fs::create_dir_all(dir).unwrap();
        }

        for excluded in [
            icloud.as_path(),
            mail.as_path(),
            trash.as_path(),
            docs.as_path(),
            Path::new("/Users/other/Documents/proj"),
            Path::new("/Users/other/code/proj"),
            Path::new("/System/Volumes/Data/Users/other/code/proj"),
            Path::new("/Volumes/External/proj"),
            Path::new("/System/Volumes/Data/Volumes/External/proj"),
            Path::new("/Network/Server/proj"),
        ] {
            assert!(
                ordinary_real_path_for_home(excluded, &home).is_none(),
                "excluded path must not enter synchronous fast-path: {}",
                excluded.display()
            );
        }

        // Bidirectional Data-firmlink HOME normalization before first syscall.
        let firmlink_home = Path::new("/System/Volumes/Data").join(home.strip_prefix("/").unwrap());
        let firmlink_icloud =
            Path::new("/System/Volumes/Data").join(icloud.strip_prefix("/").unwrap());
        assert!(ordinary_real_path_for_home(&icloud, &firmlink_home).is_none());
        assert!(ordinary_real_path_for_home(&docs, &firmlink_home).is_none());
        assert!(ordinary_real_path_for_home(&firmlink_icloud, &home).is_none());

        // `/Users` itself and direct non-home children like `/Users/.git` stay on the
        // ordinary fast path, while paths inside another user's home remain excluded.
        assert!(!is_potentially_tcc_path_lexical(Path::new("/Users"), &home));
        assert!(!is_potentially_tcc_path_lexical(
            Path::new("/Users/.git"),
            &home
        ));
        assert!(!is_potentially_tcc_path_lexical(
            Path::new("/System/Volumes/Data/Users"),
            &home
        ));
        assert!(is_potentially_tcc_path_lexical(
            Path::new("/Users/other/code/proj"),
            &home
        ));
        assert!(is_potentially_tcc_path_lexical(
            Path::new("/Users/other/Documents/proj"),
            &home
        ));
        assert!(is_potentially_tcc_path_lexical(
            Path::new("/System/Volumes/Data/Users/other/code/proj"),
            &home
        ));

        // Genuine ordinary paths still resolve synchronously via O_NOFOLLOW_ANY.
        for external_home in ["/Volumes", "/Network", "/System/Volumes/Data/Volumes"] {
            let external_home = Path::new(external_home);
            assert!(ordinary_real_path_for_home(&docs, external_home).is_none());
            assert_eq!(
                ordinary_real_path_for_home(&ordinary, external_home),
                Some(BoundedRealPath::Resolved(ordinary.clone()))
            );
        }
        assert_eq!(
            ordinary_real_path_for_home(&ordinary, &home),
            Some(BoundedRealPath::Resolved(ordinary.clone()))
        );
        assert_eq!(
            ordinary_real_path_for_home(&home_code, &home),
            Some(BoundedRealPath::Resolved(home_code.clone()))
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// user avoids HOME probe on already-resolved ordinary paths and keeps timeout distinct |
    /// Given a resolved ordinary path outside protected folders with symlinked HOME |
    /// When `check_resolved_user_path_for_home` runs | Then it returns `Ordinary` with zero
    /// `bounded_real_path` probes, and returns `TimedOut` (not `Protected`) when HOME
    /// resolution actually times out.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_ordinary_resolved_path_skips_home_probe_and_reports_home_timeout_separately() {
        use std::os::unix::fs::symlink;

        const CHILD: &str = "HERDR_TEST_RESOLVED_HOME_TIMEOUT";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let _guard = crate::test_env::lock();
        let base = temp_dir("resolved-ordinary").canonicalize().unwrap();
        let home_real = base.join("home-real");
        let home_link = base.join("home-link");
        let ordinary = base.join("ordinary-proj");
        let ordinary_with_docs = base.join("ordinary-proj/Documents");
        fs::create_dir_all(&home_real).unwrap();
        fs::create_dir_all(&ordinary_with_docs).unwrap();
        symlink(&home_real, &home_link).unwrap();

        let _release = park_path_probe();
        test_reset_real_path_probes();
        assert_eq!(
            check_resolved_user_path_for_home(&ordinary, &home_link, None),
            ProtectedPathCheck::Ordinary
        );
        assert_eq!(
            test_real_path_probes(),
            0,
            "resolved ordinary path without protected components must not probe HOME"
        );
        assert_eq!(
            check_resolved_user_path_for_home(&ordinary_with_docs, &home_link, None),
            ProtectedPathCheck::TimedOut
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// user resolves symlinked ordinary HOME without touching the parked slot |
    /// Given a parked protected probe slot and a symlinked HOME | When
    /// `bounded_real_path_for_home_ancestor` resolves an ordinary relative symlink, a
    /// symlink pointing into `Documents`, and a symlink loop | Then the ordinary symlink
    /// resolves to its real target while protected/looping targets bail out to `TimedOut`.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_home_ancestor_symlink_resolver_isolates_ordinary_and_bails_out_on_protected() {
        use std::os::unix::fs::symlink;

        const CHILD: &str = "HERDR_TEST_HOME_ANCESTOR_SYMLINK";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let _guard = crate::test_env::lock();
        let base = temp_dir("home-ancestor-symlink").canonicalize().unwrap();
        let sub = base.join("sub");
        let home_real = sub.join("home-real");
        let nested = base.join("nested");
        let home_link = nested.join("home-link");
        let docs_dir = base.join("Documents");
        let docs_link = base.join("docs-link");
        let loop_a = base.join("loop-a");
        let loop_b = base.join("loop-b");
        fs::create_dir_all(&home_real).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&docs_dir).unwrap();
        symlink(Path::new("../sub/home-real"), &home_link).unwrap();
        symlink(&docs_dir, &docs_link).unwrap();
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();

        let _release = park_path_probe();
        assert_eq!(
            bounded_real_path_for_home_ancestor(&home_link, &home_link),
            BoundedRealPath::Resolved(home_real)
        );
        assert_eq!(
            bounded_real_path_for_home_ancestor(&docs_link, &docs_link),
            BoundedRealPath::TimedOut
        );
        assert_eq!(
            bounded_real_path_for_home_ancestor(&loop_a, &loop_a),
            BoundedRealPath::TimedOut
        );

        let _ = fs::remove_dir_all(&base);
    }
}
