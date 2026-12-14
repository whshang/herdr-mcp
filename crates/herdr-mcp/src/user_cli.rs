//! Stable user CLI entrypoints (`~/.local/bin/herdr-mcp` and `~/.local/bin/hm`).
//!
//! Target architecture: the PATH entries resolve the installed active runtime
//! (`runtime/current/herdr-mcp`), never a git checkout, `target/` artifact, or
//! a fixed generation. `service install` / update activation maintains both
//! entries.
//!
//! Ownership is per-platform:
//! - Unix: `~/.local/bin/herdr-mcp` and `~/.local/bin/hm` are symlinks to the
//!   active runtime binary (`argv[0]` selects the `hm` command tree).
//! - Windows: `%USERPROFILE%\.local\bin\herdr-mcp.cmd` (and `hm.cmd`) forward
//!   to `runtime\current\herdr-mcp.exe`, and `%USERPROFILE%\.local\bin`
//!   is registered in the current user's PATH (HKCU `Environment`, idempotent).
//!   No admin elevation and no system-wide PATH mutation is used.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserCliLink {
    pub path: PathBuf,
    pub target: PathBuf,
    pub changed: bool,
    /// Verified legacy copies renamed aside so the managed shim wins.
    pub shadow_repairs: Vec<ShadowMove>,
    /// Unprovable or out-of-directory shadowing: diagnosed, never touched.
    pub shadow_warnings: Vec<ShadowWarning>,
}

/// `~/.local/bin/herdr-mcp[.cmd]` path under the given home.
/// On Windows the stable entry is a forwarding batch file.
pub fn user_cli_path(home: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "herdr-mcp.cmd"
    } else {
        "herdr-mcp"
    };
    home.join(".local").join("bin").join(name)
}

/// `~/.local/bin/hm[.cmd]` path under the given home.
pub fn hm_cli_path(home: &Path) -> PathBuf {
    let name = if cfg!(windows) { "hm.cmd" } else { "hm" };
    home.join(".local").join("bin").join(name)
}

/// Ensure the stable user CLI entries (`herdr-mcp` and `hm`) resolve to the
/// active runtime binary (`…/runtime/current/herdr-mcp[.exe]`). Replaces a
/// missing path, a prior entry, or a regular-file bootstrap copy.
///
/// On Windows also registers the entry directory in the current user PATH in an
/// idempotent, case-insensitive way.
///
/// Refuses directories, non-file/non-symlink nodes, and targets that do not
/// resolve to `runtime/current/herdr-mcp[.exe]`.
pub fn ensure_link(home: &Path, current_binary: &Path) -> Result<UserCliLink, String> {
    #[cfg(target_os = "windows")]
    {
        ensure_windows_cmd(home, current_binary)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let target = active_runtime_target(current_binary)?;
        let herdr_path = user_cli_path(home);
        let hm_path = hm_cli_path(home);

        // Validate both destinations before mutating either so a failure on one
        // entry never leaves the pair half-updated.
        validate_symlink_destination(&herdr_path)?;
        validate_symlink_destination(&hm_path)?;

        let herdr_changed = install_symlink_entry(&herdr_path, &target, "herdr-mcp")?;
        let hm_changed = install_symlink_entry(&hm_path, &target, "hm")?;

        Ok(UserCliLink {
            path: herdr_path,
            target,
            changed: herdr_changed || hm_changed,
            shadow_repairs: Vec::new(),
            shadow_warnings: Vec::new(),
        })
    }
}

/// Remove the stable user CLI entries (`herdr-mcp` and `hm`) only when each is
/// our managed entry to `current_binary`. Foreign binaries and unrelated
/// symlinks/entries are left alone. On Windows also removes only our PATH
/// directory entry.
pub fn remove_link_if_owned(home: &Path, current_binary: &Path) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        remove_windows_cmd_if_owned(home, current_binary)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let target = active_runtime_target(current_binary)?;
        let herdr_removed = remove_symlink_entry_if_owned(&user_cli_path(home), &target)?;
        let hm_removed = remove_symlink_entry_if_owned(&hm_cli_path(home), &target)?;
        Ok(herdr_removed || hm_removed)
    }
}

#[cfg(not(target_os = "windows"))]
fn validate_symlink_destination(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => Ok(()),
        Ok(_) => Err(format!(
            "refusing to replace non-file user CLI path {}",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect user CLI path {}: {error}",
            path.display()
        )),
    }
}

#[cfg(not(target_os = "windows"))]
fn install_symlink_entry(path: &Path, target: &Path, entry_name: &str) -> Result<bool, String> {
    if let Some(existing) = read_existing_symlink(path)?
        && existing == target
    {
        return Ok(false);
    }

    let bin_dir = path
        .parent()
        .ok_or_else(|| "user CLI path has no parent directory".to_owned())?;
    fs::create_dir_all(bin_dir).map_err(|error| {
        format!(
            "cannot create user CLI directory {}: {error}",
            bin_dir.display()
        )
    })?;

    let temp = bin_dir.join(format!(
        ".{entry_name}-link-{}-{}",
        std::process::id(),
        now_ms()
    ));
    if temp.exists() || fs::symlink_metadata(&temp).is_ok() {
        return Err(format!(
            "temporary user CLI link already exists: {}",
            temp.display()
        ));
    }

    {
        use std::os::unix::fs::symlink;
        symlink(target, &temp).map_err(|error| {
            format!(
                "cannot create temporary user CLI symlink {}: {error}",
                temp.display()
            )
        })?;
    }

    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot activate user CLI symlink {}: {error}",
            path.display()
        ));
    }

    Ok(true)
}

#[cfg(not(target_os = "windows"))]
fn remove_symlink_entry_if_owned(path: &Path, target: &Path) -> Result<bool, String> {
    match read_existing_symlink(path)? {
        Some(existing) if existing == target => {
            fs::remove_file(path).map_err(|error| {
                format!(
                    "cannot remove owned user CLI symlink {}: {error}",
                    path.display()
                )
            })?;
            Ok(true)
        }
        Some(_) | None => Ok(false),
    }
}

fn active_runtime_target(current_binary: &Path) -> Result<PathBuf, String> {
    if !current_binary.is_absolute() {
        return Err(format!(
            "user CLI target must be absolute: {}",
            current_binary.display()
        ));
    }
    if current_binary
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "user CLI target must not contain parent-directory traversal: {}",
            current_binary.display()
        ));
    }
    let expected_bin = if cfg!(windows) {
        "herdr-mcp.exe"
    } else {
        "herdr-mcp"
    };
    let tail = current_binary
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    let valid_runtime_current = tail.len() >= 3
        && tail[tail.len() - 3] == "runtime"
        && tail[tail.len() - 2] == "current"
        && tail[tail.len() - 1] == expected_bin;
    if !valid_runtime_current {
        return Err(format!(
            "user CLI target must point to runtime/current/{expected_bin}, not a checkout, worktree, target, or fixed generation: {}",
            current_binary.display()
        ));
    }
    Ok(current_binary.to_path_buf())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn read_existing_symlink(path: &Path) -> Result<Option<PathBuf>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(path).map_err(|error| {
                format!("cannot read user CLI symlink {}: {error}", path.display())
            })?;
            Ok(Some(target))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "cannot inspect user CLI path {}: {error}",
            path.display()
        )),
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Windows stable user CLI ownership
// ---------------------------------------------------------------------------
//
// Windows has no unprivileged symlink guarantee, so the stable entry is a
// forwarding batch file that resolves `runtime\current\herdr-mcp.exe` and a
// current-user PATH registration (HKCU `Environment`, no admin elevation).
// Ownership is scoped: `ensure_windows_cmd` creates/registers, and
// `remove_windows_cmd_if_owned` removes only the entry and PATH segment that
// match our runtime/current target.

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW,
};

#[cfg(target_os = "windows")]
const ENVIRONMENT_REGISTRY_KEY: &str = r"Environment";
#[cfg(target_os = "windows")]
const PATH_VALUE_NAME: &str = "Path";

#[cfg(target_os = "windows")]
fn wide_z(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The batch payload that forwards all arguments to `runtime\current\herdr-mcp.exe`.
/// The `hm` entry prepends the internal dispatch marker so the exe selects the
/// `hm` command tree; the public `herdr-mcp` entry forwards arguments verbatim.
#[cfg(any(target_os = "windows", test))]
fn cmd_payload(target: &Path, hm: bool) -> String {
    let dispatch = if hm {
        format!("{} ", crate::hm::HM_CMD_DISPATCH_ARG)
    } else {
        String::new()
    };
    format!(
        "@echo off\r\n\"{}\" {dispatch}%*\r\n",
        target.to_string_lossy()
    )
}

#[cfg(target_os = "windows")]
fn ensure_windows_cmd(home: &Path, current_binary: &Path) -> Result<UserCliLink, String> {
    let path = user_cli_path(home);
    let hm_path = hm_cli_path(home);
    let target = active_runtime_target(current_binary)?;
    let public_payload = cmd_payload(&target, false);
    let hm_payload = cmd_payload(&target, true);
    let bin_dir = path
        .parent()
        .ok_or_else(|| "user CLI path has no parent directory".to_owned())?;

    // Reject directories occupying either entry path before writing.
    for candidate in [&path, &hm_path] {
        match fs::symlink_metadata(candidate) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(format!(
                    "refusing to replace non-file user CLI path {}",
                    candidate.display()
                ));
            }
            Ok(_) | Err(_) => {}
        }
    }

    let mut changed = false;
    for (entry, stem, payload) in [
        (&path, "herdr-mcp", &public_payload),
        (&hm_path, "hm", &hm_payload),
    ] {
        match fs::read_to_string(entry) {
            Ok(existing) if existing == *payload => {}
            Ok(_) | Err(_) => {
                fs::create_dir_all(bin_dir).map_err(|error| {
                    format!(
                        "cannot create user CLI directory {}: {error}",
                        bin_dir.display()
                    )
                })?;
                let temp = bin_dir.join(format!(".{stem}-cmd-{}-{}", std::process::id(), now_ms()));
                fs::write(&temp, payload.as_bytes()).map_err(|error| {
                    format!(
                        "cannot write temporary user CLI entry {}: {error}",
                        temp.display()
                    )
                })?;
                if let Err(error) = fs::rename(&temp, entry) {
                    let _ = fs::remove_file(&temp);
                    return Err(format!(
                        "cannot activate user CLI entry {}: {error}",
                        entry.display()
                    ));
                }
                changed = true;
            }
        }
    }

    if register_user_path(bin_dir, home)? {
        changed = true;
    }

    // The shims and the PATH registration are in place before a verified
    // legacy copy is moved aside, so the managed `.cmd` wins the whole time.
    let (shadow_repairs, shadow_warnings) = scan_and_repair_shadow(home, &target, true);

    Ok(UserCliLink {
        path,
        target,
        changed,
        shadow_repairs,
        shadow_warnings,
    })
}

#[cfg(target_os = "windows")]
fn remove_windows_cmd_if_owned(home: &Path, current_binary: &Path) -> Result<bool, String> {
    let path = user_cli_path(home);
    let hm_path = hm_cli_path(home);
    let target = active_runtime_target(current_binary)?;
    let public_payload = cmd_payload(&target, false);
    let hm_payload = cmd_payload(&target, true);

    let mut removed_any = false;
    // An hm.cmd written before the dispatch marker carried the public payload;
    // uninstall still owns it so an old install leaves no stray `hm`.
    let owned_payloads: [(&PathBuf, &[&String]); 2] = [
        (&path, &[&public_payload]),
        (&hm_path, &[&hm_payload, &public_payload]),
    ];
    for (entry, payloads) in owned_payloads {
        let owned = match fs::read_to_string(entry) {
            Ok(existing) => payloads.iter().any(|payload| existing == **payload),
            Err(_) => false,
        };
        if owned {
            fs::remove_file(entry).map_err(|error| {
                format!(
                    "cannot remove owned user CLI entry {}: {error}",
                    entry.display()
                )
            })?;
            removed_any = true;
        }
    }
    if !removed_any {
        return Ok(false);
    }

    let bin_dir = path
        .parent()
        .ok_or_else(|| "user CLI path has no parent directory".to_owned())?;
    unregister_user_path(bin_dir, home)?;
    Ok(true)
}

/// Append the entry directory to the current user PATH if not already present.
/// Returns true when a new PATH segment was added. Idempotent and
/// case-insensitive (matching both a literal and `%USERPROFILE%`-expandable
/// form); never mutates the system PATH.
#[cfg(target_os = "windows")]
fn register_user_path(bin_dir: &Path, home: &Path) -> Result<bool, String> {
    let current = read_environment_string(PATH_VALUE_NAME)?;
    let candidate = normalized_segment(bin_dir);
    let profile_form = normalized_profile_form(bin_dir, home);
    if path_segment_present(&current, &candidate, &profile_form) {
        return Ok(false);
    }
    let updated = if current.trim().is_empty() {
        format!("{};", candidate)
    } else {
        let mut value = current.trim().to_owned();
        if !value.ends_with(';') {
            value.push(';');
        }
        value.push_str(&candidate);
        value.push(';');
        value
    };
    write_environment_string(PATH_VALUE_NAME, &updated)?;
    Ok(true)
}

/// Remove only our managed PATH segment. Foreign segments are preserved; a
/// PATH that did not contain our directory is left unchanged.
#[cfg(target_os = "windows")]
fn unregister_user_path(bin_dir: &Path, home: &Path) -> Result<(), String> {
    let current = read_environment_string(PATH_VALUE_NAME)?;
    let candidate = normalized_segment(bin_dir);
    let profile_form = normalized_profile_form(bin_dir, home);
    if !path_segment_present(&current, &candidate, &profile_form) {
        return Ok(());
    }
    let updated = current
        .split(';')
        .filter(|segment| !segment_eq(segment, &candidate, &profile_form))
        .collect::<Vec<_>>()
        .join(";");
    write_environment_string(PATH_VALUE_NAME, &updated)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn normalized_segment(bin_dir: &Path) -> String {
    // Trim a trailing separator and normalize case-insensitive comparisons.
    bin_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_owned()
}

/// The `%USERPROFILE%`-expandable spelling of the same directory, so a PATH
/// previously written with the environment variable form is still treated as
/// already-present (idempotent against repeat installs).
#[cfg(target_os = "windows")]
fn normalized_profile_form(bin_dir: &Path, home: &Path) -> Option<String> {
    let literal = bin_dir.to_string_lossy();
    let home_literal = home.to_string_lossy();
    literal
        .strip_prefix(home_literal.as_ref())
        .map(|suffix| format!("%USERPROFILE%{}", suffix))
}

#[cfg(target_os = "windows")]
fn segment_eq(segment: &str, candidate: &str, profile_form: &Option<String>) -> bool {
    let trimmed = segment.trim().trim_end_matches(['\\', '/']);
    if trimmed.eq_ignore_ascii_case(candidate) {
        return true;
    }
    profile_form
        .as_deref()
        .map(|form| trimmed.eq_ignore_ascii_case(form))
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn path_segment_present(path_value: &str, candidate: &str, profile_form: &Option<String>) -> bool {
    path_value
        .split(';')
        .any(|segment| segment_eq(segment, candidate, profile_form))
}

#[cfg(target_os = "windows")]
fn read_environment_string(name: &str) -> Result<String, String> {
    let subkey = wide_z(ENVIRONMENT_REGISTRY_KEY);
    let name_w = wide_z(name);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(format!(
            "cannot open HKCU Environment key for read: Win32 error {status}"
        ));
    }
    let mut value_type = 0u32;
    let mut byte_len = 0u32;
    let query_status = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if query_status == ERROR_FILE_NOT_FOUND {
        unsafe { RegCloseKey(key) };
        return Ok(String::new());
    }
    if query_status != 0 || byte_len == 0 || byte_len > 32 * 1024 || !byte_len.is_multiple_of(2) {
        unsafe { RegCloseKey(key) };
        return Err(format!(
            "cannot query HKCU Environment value '{name}': Win32 error {query_status}"
        ));
    }
    let mut data = vec![0u16; byte_len as usize / 2];
    let mut actual_len = byte_len;
    let read_status = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            data.as_mut_ptr().cast::<u8>(),
            &mut actual_len,
        )
    };
    unsafe { RegCloseKey(key) };
    if read_status != 0 {
        return Err(format!(
            "cannot read HKCU Environment value '{name}': Win32 error {read_status}"
        ));
    }
    if !actual_len.is_multiple_of(2) || actual_len as usize > data.len() * 2 {
        return Err(format!(
            "HKCU Environment value '{name}' returned an invalid length"
        ));
    }
    data.truncate(actual_len as usize / 2);
    while data.last() == Some(&0) {
        data.pop();
    }
    String::from_utf16(&data)
        .map_err(|_| format!("HKCU Environment value '{name}' is not valid UTF-16"))
}

#[cfg(target_os = "windows")]
fn write_environment_string(name: &str, value: &str) -> Result<(), String> {
    let subkey = wide_z(ENVIRONMENT_REGISTRY_KEY);
    let name_w = wide_z(name);
    let value_w = wide_z(value);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(format!(
            "cannot open HKCU Environment key for write: Win32 error {status}"
        ));
    }
    let bytes = value_w
        .len()
        .checked_mul(2)
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| "HKCU Environment value is too large".to_owned())?;
    let write_status = unsafe {
        RegSetValueExW(
            key,
            name_w.as_ptr(),
            0,
            REG_EXPAND_SZ,
            value_w.as_ptr().cast::<u8>(),
            bytes,
        )
    };
    unsafe { RegCloseKey(key) };
    if write_status != 0 {
        return Err(format!(
            "cannot set HKCU Environment value '{name}': Win32 error {write_status}"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Legacy stable-entry shadowing
// ---------------------------------------------------------------------------
//
// Windows resolves a bare command through `PATHEXT` inside each PATH directory,
// so a plain `herdr-mcp.exe` sitting next to our managed `herdr-mcp.cmd`
// forwarding shim always wins and keeps printing the old version after an
// upgrade. Earlier releases never wrote such an `.exe` themselves: the documented
// manual install protocol told operators to download the release binary and put
// it on the user PATH (`~/.local/bin/herdr-mcp`, i.e. `.local\bin\herdr-mcp.exe`
// on Windows). Ownership is therefore only provable when the copy is a regular
// file at our managed entry and its full SHA-256 equals the binary of an
// immutable generation we installed (`runtime\generations\rust-<prefix>`).
// Verified copies are renamed aside (never deleted); everything else is
// diagnosed and left untouched, including PATH entries outside our directory.

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod shadow {
    use super::*;

    /// Facts about one file that may shadow a managed shim.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ShadowCandidate {
        pub path: PathBuf,
        /// True when the candidate is in the managed `.local\bin` directory.
        /// Candidates from earlier PATH directories are diagnosed, never moved.
        pub in_managed_dir: bool,
        /// True only for a plain regular file that is not the active runtime binary.
        pub regular_file: bool,
        pub sha256: Option<String>,
        /// Digest of the installed generation binary named by `sha256`, when readable.
        pub generation_sha256: Option<String>,
        /// Real-path membership in the managed runtime tree: `Some(true)`
        /// inside it, `Some(false)` outside, `None` when identity is unprovable.
        /// A candidate inside the runtime tree is never auto-renamed.
        pub inside_managed_runtime: Option<bool>,
        /// Set when this file's own metadata read failed; the sibling file's
        /// scan still proceeds and is kept.
        pub read_error: Option<String>,
    }

    /// Input of the pure shadow decision: file facts only.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ShadowScan {
        pub managed_bin_dir: PathBuf,
        /// Effective `PATHEXT` of the resolving shell (empty means the default).
        pub pathext: String,
        pub candidates: Vec<ShadowCandidate>,
    }

    /// A verified managed legacy copy and the backup name it is renamed to.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ShadowMove {
        pub from: PathBuf,
        pub backup: PathBuf,
        pub generation: String,
    }

    /// Why a shadowing file is diagnosed instead of repaired.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ShadowWarningCode {
        UnprovenManagedEntry,
        EarlierPathEntry,
        MoveFailed,
        ScanFailed,
        HmEntryKept,
        InsideManagedRuntime,
        PathIdentityUnknown,
    }

    impl ShadowWarningCode {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::UnprovenManagedEntry => "unproven_managed_entry",
                Self::EarlierPathEntry => "earlier_path_entry",
                Self::MoveFailed => "move_failed",
                Self::ScanFailed => "scan_failed",
                Self::HmEntryKept => "hm_entry_kept",
                Self::InsideManagedRuntime => "inside_managed_runtime",
                Self::PathIdentityUnknown => "path_identity_unknown",
            }
        }
    }

    /// Operator-visible diagnosis for a shadowing file left in place.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ShadowWarning {
        pub code: ShadowWarningCode,
        pub path: PathBuf,
        /// Exact PowerShell command that stops the shadowing without deleting data.
        pub command: String,
        pub detail: String,
    }

    impl ShadowWarning {
        pub fn json(&self) -> serde_json::Value {
            serde_json::json!({
                "code": self.code.as_str(),
                "path": self.path.to_string_lossy(),
                "command": self.command,
                "detail": self.detail,
            })
        }

        /// One verbose doctor line; the repair command is omitted when empty.
        pub fn doctor_line(&self) -> String {
            format!(
                "WARN user_cli_shadow code={} path={} detail={} command={}",
                self.code.as_str(),
                self.path.display(),
                self.detail,
                if self.command.is_empty() {
                    "none"
                } else {
                    &self.command
                },
            )
        }
    }

    impl ShadowMove {
        pub fn json(&self) -> serde_json::Value {
            serde_json::json!({
                "path": self.from.to_string_lossy(),
                "backup": self.backup.to_string_lossy(),
                "generation": self.generation,
            })
        }
    }

    /// The decision for one scan: verified repairs plus every diagnosis.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct ShadowPlan {
        pub moves: Vec<ShadowMove>,
        pub warnings: Vec<ShadowWarning>,
    }

    /// Read-only doctor diagnosis of legacy CLI entries. A failed scan is
    /// reported as a `scan_failed` warning instead of an error field.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct UserCliDiagnosis {
        pub path: PathBuf,
        pub shadowed: bool,
        pub pending_moves: Vec<ShadowMove>,
        pub warnings: Vec<ShadowWarning>,
    }

    impl UserCliDiagnosis {
        pub fn json(&self) -> serde_json::Value {
            serde_json::json!({
                "path": self.path.to_string_lossy(),
                "shadowed": self.shadowed,
                "pending_moves": self.pending_moves.iter().map(ShadowMove::json).collect::<Vec<_>>(),
                "warnings": self.warnings.iter().map(ShadowWarning::json).collect::<Vec<_>>(),
            })
        }
    }

    /// Decide what to do about files that can shadow the managed `.cmd` shims.
    /// Pure: no filesystem, registry or process access, so every platform can
    /// test the Windows policy. Only a regular file in the managed directory
    /// whose full SHA-256 equals an installed generation is moved aside; an
    /// earlier PATH entry is diagnosed even when `.cmd` resolves first.
    pub fn decide_shadow_repair(scan: &ShadowScan) -> ShadowPlan {
        let mut plan = ShadowPlan::default();
        let exe_first = pathext_prefers_exe(&scan.pathext);
        for candidate in &scan.candidates {
            if let Some(error) = &candidate.read_error {
                plan.warnings
                    .push(scan_failed_warning(&candidate.path, error));
                continue;
            }
            // A `.cmd`-first shell lets the managed shim win inside its own
            // directory, so nothing there shadows it.
            if candidate.in_managed_dir && !exe_first {
                continue;
            }
            // These guards apply to every PATH directory, before the managed
            // and earlier-directory branches. Renaming `hm.exe` changes the
            // `argv[0]` its shim forwards; a generation file reached through a
            // junction is still needed for rollback.
            if is_hm_entry(&candidate.path) {
                plan.warnings.push(kept_warning(
                    ShadowWarningCode::HmEntryKept,
                    &candidate.path,
                    format!(
                        "hm.exe is kept in place: hm.cmd forwards to herdr-mcp.exe, so renaming it would change argv[0] and break hm commands (regular_file={})",
                        candidate.regular_file
                    ),
                ));
                continue;
            }
            if candidate.inside_managed_runtime == Some(true) {
                plan.warnings.push(kept_warning(
                    ShadowWarningCode::InsideManagedRuntime,
                    &candidate.path,
                    format!(
                        "real path is inside the managed runtime directory; this immutable generation file is never renamed (regular_file={})",
                        candidate.regular_file
                    ),
                ));
                continue;
            }
            if candidate.in_managed_dir {
                if candidate.inside_managed_runtime == Some(false) {
                    match managed_copy_generation(candidate) {
                        Some(generation) => plan.moves.push(ShadowMove {
                            from: candidate.path.clone(),
                            backup: shadow_backup_path(&candidate.path, 0),
                            generation,
                        }),
                        None => plan.warnings.push(unproven_warning(candidate)),
                    }
                } else if managed_copy_generation(candidate).is_some() {
                    // Provable copy with an unprovable real path: keep it.
                    plan.warnings.push(kept_warning(
                        ShadowWarningCode::PathIdentityUnknown,
                        &candidate.path,
                        format!(
                            "cannot establish the real path relative to the managed runtime directory; leaving it untouched (regular_file={})",
                            candidate.regular_file
                        ),
                    ));
                } else {
                    // Unprovable digest gets the usual manual-rename diagnosis.
                    plan.warnings.push(unproven_warning(candidate));
                }
            } else {
                plan.warnings.push(ShadowWarning {
                    code: ShadowWarningCode::EarlierPathEntry,
                    command: rename_command(
                        &candidate.path,
                        &shadow_backup_path(&candidate.path, 0),
                    ),
                    path: candidate.path.clone(),
                    detail: earlier_path_detail(scan, candidate),
                });
            }
        }
        plan
    }

    /// A file we deliberately leave in place, so no repair command is shown.
    fn kept_warning(code: ShadowWarningCode, path: &Path, detail: String) -> ShadowWarning {
        ShadowWarning {
            code,
            command: String::new(),
            path: path.to_path_buf(),
            detail,
        }
    }

    /// An ownership-unproven entry still gets the exact manual rename command.
    fn unproven_warning(candidate: &ShadowCandidate) -> ShadowWarning {
        ShadowWarning {
            code: ShadowWarningCode::UnprovenManagedEntry,
            command: rename_command(&candidate.path, &shadow_backup_path(&candidate.path, 0)),
            path: candidate.path.clone(),
            detail: unproven_detail(candidate),
        }
    }

    /// True for the `hm` executable entry, which is diagnosed but never moved.
    fn is_hm_entry(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("hm.exe"))
    }

    /// Backup naming: the first attempt appends `.shadowed`, the next appends
    /// `-2`, then `-3`, so an existing backup is never overwritten.
    pub fn shadow_backup_path(path: &Path, attempt: usize) -> PathBuf {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let backup = if attempt == 0 {
            format!("{name}.shadowed")
        } else {
            format!("{name}.shadowed-{}", attempt + 1)
        };
        path.with_file_name(backup)
    }

    /// First backup name from `start_attempt` that the predicate says is free.
    /// Used after every numbered name was proven taken, so the suggested
    /// recovery command never points at an occupied file.
    pub fn next_free_backup(
        from: &Path,
        start_attempt: usize,
        mut is_taken: impl FnMut(&Path) -> bool,
    ) -> PathBuf {
        const MAX_ATTEMPTS: usize = 1024;
        let mut attempt = start_attempt;
        while attempt < MAX_ATTEMPTS {
            let backup = shadow_backup_path(from, attempt);
            if !is_taken(&backup) {
                return backup;
            }
            attempt += 1;
        }
        shadow_backup_path(from, MAX_ATTEMPTS)
    }

    /// Move within a directory without replacing an existing name. Thin on
    /// Windows (`MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`); the
    /// non-Windows branch lets CI test the no-overwrite contract.
    pub fn move_file_no_replace(from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

            let wide = |path: &Path| {
                path.as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect::<Vec<u16>>()
            };
            let moved = unsafe {
                MoveFileExW(
                    wide(from).as_ptr(),
                    wide(to).as_ptr(),
                    MOVEFILE_WRITE_THROUGH,
                )
            };
            if moved == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            // `hard_link` fails when the target name exists, so the taken
            // backup is kept byte-for-byte; unlinking the legacy name completes
            // the move.
            fs::hard_link(from, to)?;
            fs::remove_file(from)
        }
    }

    /// Case-insensitive directory comparison with a trailing separator trimmed.
    fn same_dir(left: &Path, right: &Path) -> bool {
        let normalize = |path: &Path| {
            path.to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_owned()
        };
        normalize(left).eq_ignore_ascii_case(&normalize(right))
    }

    /// True when `.exe` is listed before `.cmd` in `PATHEXT`.
    fn pathext_prefers_exe(pathext: &str) -> bool {
        let rank = |wanted: &str| {
            pathext
                .split(';')
                .position(|extension| extension.trim().eq_ignore_ascii_case(wanted))
        };
        match (rank(".exe"), rank(".cmd")) {
            (Some(exe), Some(cmd)) => exe < cmd,
            _ => false,
        }
    }

    /// The immutable generation id derived from a digest prefix.
    fn generation_id_for(sha256: &str) -> String {
        let prefix: String = sha256.chars().take(16).collect();
        format!("rust-{prefix}")
    }

    /// A move is proven only by a full digest match against our installed
    /// generation. This is the single comparison that gates every rename.
    fn managed_copy_generation(candidate: &ShadowCandidate) -> Option<String> {
        if !candidate.regular_file {
            return None;
        }
        let sha256 = candidate.sha256.as_deref()?;
        let generation_sha256 = candidate.generation_sha256.as_deref()?;
        if sha256.len() != 64 || !sha256.eq_ignore_ascii_case(generation_sha256) {
            return None;
        }
        Some(generation_id_for(sha256))
    }

    fn unproven_detail(candidate: &ShadowCandidate) -> String {
        let digest = candidate.sha256.as_deref().unwrap_or("unreadable");
        format!(
            "sha256={digest} does not match an installed herdr-mcp generation, so ownership is unproven; this copy still pre-empts the managed shim (regular_file={})",
            candidate.regular_file
        )
    }

    fn earlier_path_detail(scan: &ShadowScan, candidate: &ShadowCandidate) -> String {
        let managed_copy = managed_copy_generation(candidate).is_some();
        let parent = candidate
            .path
            .parent()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        format!(
            "PATH entry {} resolves before {}; copy_of_installed_generation={managed_copy} sha256={}; herdr-mcp never modifies files outside {}",
            parent,
            scan.managed_bin_dir.display(),
            candidate.sha256.as_deref().unwrap_or("unreadable"),
            scan.managed_bin_dir.display(),
        )
    }

    /// PowerShell single-quoted literal: a quote is escaped by doubling it.
    pub fn ps_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    /// The exact command a user can run to stop the shadowing themselves.
    fn rename_command(path: &Path, backup: &Path) -> String {
        let backup_name = backup
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        format!(
            "Rename-Item -LiteralPath {} {}",
            ps_literal(&path.to_string_lossy()),
            ps_literal(&backup_name)
        )
    }

    #[cfg(target_os = "windows")]
    const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

    #[cfg(target_os = "windows")]
    fn effective_pathext() -> String {
        std::env::var("PATHEXT")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PATHEXT.to_owned())
    }

    pub fn scan_failed_warning(path: &Path, error: &str) -> ShadowWarning {
        ShadowWarning {
            code: ShadowWarningCode::ScanFailed,
            path: path.to_path_buf(),
            command: String::new(),
            detail: format!("cannot scan for a shadowing legacy copy: {error}"),
        }
    }

    /// One Windows scan for both install and doctor. `apply` renames proven
    /// managed copies before earlier PATH directories are read, so no other
    /// directory I/O sits between hash and rename. `read_shadow_dir` cannot
    /// fail, so this has no unreachable `Result`/`Err` path.
    #[cfg(target_os = "windows")]
    pub fn scan_and_repair_shadow(
        home: &Path,
        current_binary: &Path,
        apply: bool,
    ) -> (Vec<ShadowMove>, Vec<ShadowWarning>) {
        let bin_dir = user_cli_path(home)
            .parent()
            .expect("user CLI path has a parent directory")
            .to_path_buf();
        let generations = current_binary
            .parent()
            .and_then(Path::parent)
            .map(|runtime| runtime.join("generations"));
        let pathext = effective_pathext();
        let managed = read_shadow_dir(&bin_dir, true, current_binary, generations.as_deref());
        let plan = decide_shadow_repair(&ShadowScan {
            managed_bin_dir: bin_dir.clone(),
            pathext: pathext.clone(),
            candidates: managed,
        });
        let (moves, mut warnings) = if apply {
            apply_shadow_plan(plan)
        } else {
            (plan.moves, plan.warnings)
        };
        for dir in earlier_path_dirs(&bin_dir) {
            let early = read_shadow_dir(&dir, false, current_binary, generations.as_deref());
            let early_plan = decide_shadow_repair(&ShadowScan {
                managed_bin_dir: bin_dir.clone(),
                pathext: pathext.clone(),
                candidates: early,
            });
            warnings.extend(early_plan.warnings);
        }
        (moves, warnings)
    }

    /// Read-only diagnosis for `doctor`: same scan and decision as an install,
    /// but nothing is renamed and no PATH/registry value is written.
    #[cfg(target_os = "windows")]
    pub fn diagnose_windows_user_cli(home: &Path, current_binary: &Path) -> UserCliDiagnosis {
        let path = user_cli_path(home);
        let (moves, warnings) = scan_and_repair_shadow(home, current_binary, false);
        UserCliDiagnosis {
            path,
            shadowed: !moves.is_empty()
                || warnings
                    .iter()
                    .any(|warning| warning.code != ShadowWarningCode::ScanFailed),
            pending_moves: moves,
            warnings,
        }
    }

    #[cfg(target_os = "windows")]
    fn read_shadow_dir(
        dir: &Path,
        in_managed_dir: bool,
        current_binary: &Path,
        generations: Option<&Path>,
    ) -> Vec<ShadowCandidate> {
        let mut candidates = Vec::new();
        for name in ["herdr-mcp.exe", "hm.exe"] {
            let path = dir.join(name);
            // An unreadable file becomes a `scan_failed` candidate; it never
            // discards the sibling file's successful scan or aborts the dir.
            match read_shadow_candidate(path.clone(), in_managed_dir, current_binary, generations) {
                Ok(Some(candidate)) => candidates.push(candidate),
                Ok(None) => {}
                Err(error) => candidates.push(ShadowCandidate {
                    path,
                    in_managed_dir,
                    regular_file: false,
                    sha256: None,
                    generation_sha256: None,
                    inside_managed_runtime: None,
                    read_error: Some(error),
                }),
            }
        }
        candidates
    }

    #[cfg(target_os = "windows")]
    fn read_shadow_candidate(
        path: PathBuf,
        in_managed_dir: bool,
        current_binary: &Path,
        generations: Option<&Path>,
    ) -> Result<Option<ShadowCandidate>, String> {
        use std::os::windows::fs::MetadataExt;

        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        };
        let reparse_point = metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0;
        let regular_file = metadata.is_file() && !reparse_point;
        if !regular_file {
            return Ok(Some(ShadowCandidate {
                path,
                in_managed_dir,
                regular_file: false,
                sha256: None,
                generation_sha256: None,
                inside_managed_runtime: None,
                read_error: None,
            }));
        }
        // A junction from `.local\bin` to `runtime\current` would make the
        // candidate the active binary itself. Never rename that.
        if fs::canonicalize(&path)
            .ok()
            .zip(fs::canonicalize(current_binary).ok())
            .is_some_and(|(candidate, current)| candidate == current)
        {
            return Ok(None);
        }
        // A junction into `runtime\generations` makes the candidate the
        // immutable generation file itself; its digest matches by construction
        // and rollback still needs it. Compare real paths to the runtime tree:
        // `None` means identity cannot be established (warn only, never rename).
        let inside_managed_runtime = current_binary
            .parent()
            .and_then(Path::parent)
            .and_then(|runtime| {
                fs::canonicalize(runtime)
                    .ok()
                    .zip(fs::canonicalize(&path).ok())
            })
            .map(|(runtime, real_candidate)| real_candidate.starts_with(&runtime));
        let sha256 = crate::windows_service_manager::file_sha256(&path).ok();
        // The comparison itself lives in `managed_copy_generation`; here we
        // only read the generation binary named by the digest prefix.
        let generation_sha256 = match sha256.as_deref().zip(generations) {
            Some((sha256, generations)) => crate::windows_service_manager::file_sha256(
                &generations
                    .join(generation_id_for(sha256))
                    .join("herdr-mcp.exe"),
            )
            .ok(),
            None => None,
        };
        Ok(Some(ShadowCandidate {
            path,
            in_managed_dir,
            regular_file: true,
            sha256,
            generation_sha256,
            inside_managed_runtime,
            read_error: None,
        }))
    }

    /// Executable directories that resolve before the managed directory in
    /// this process's effective PATH.
    #[cfg(target_os = "windows")]
    fn earlier_path_dirs(bin_dir: &Path) -> Vec<PathBuf> {
        let mut directories: Vec<PathBuf> = Vec::new();
        let Some(value) = std::env::var_os("PATH") else {
            return directories;
        };
        for dir in std::env::split_paths(&value) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if same_dir(&dir, bin_dir) {
                return directories;
            }
            if !directories.iter().any(|existing| same_dir(existing, &dir)) {
                directories.push(dir);
            }
        }
        directories
    }

    /// Rename every verified copy aside, never overwriting an existing backup.
    #[cfg(target_os = "windows")]
    fn apply_shadow_plan(plan: ShadowPlan) -> (Vec<ShadowMove>, Vec<ShadowWarning>) {
        const MAX_BACKUP_ATTEMPTS: usize = 8;

        let mut repaired = Vec::new();
        let mut warnings = plan.warnings;
        for move_out in plan.moves {
            let mut attempt = 0;
            loop {
                let backup = shadow_backup_path(&move_out.from, attempt);
                match move_file_no_replace(&move_out.from, &backup) {
                    Ok(()) => {
                        repaired.push(ShadowMove {
                            from: move_out.from,
                            backup,
                            generation: move_out.generation,
                        });
                        break;
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::AlreadyExists
                            && attempt < MAX_BACKUP_ATTEMPTS =>
                    {
                        attempt += 1;
                    }
                    Err(error) => {
                        // When every numbered name was taken, suggest the next
                        // free one instead of the name just proven occupied.
                        let suggested = if error.kind() == io::ErrorKind::AlreadyExists {
                            next_free_backup(&move_out.from, attempt + 1, |path| {
                                fs::symlink_metadata(path).is_ok()
                            })
                        } else {
                            shadow_backup_path(&move_out.from, attempt)
                        };
                        warnings.push(ShadowWarning {
                            code: ShadowWarningCode::MoveFailed,
                            command: rename_command(&move_out.from, &suggested),
                            path: move_out.from,
                            detail: format!(
                                "verified managed copy could not be renamed aside ({error}); it still pre-empts the managed shim"
                            ),
                        });
                        break;
                    }
                }
            }
        }
        (repaired, warnings)
    }
}

pub use shadow::*;

/// Note: we deliberately do not broadcast the user-environment change from
/// the install/upgrade path. Broadcasting `WM_SETTINGCHANGE` synchronously (or
/// from a process whose parent is waiting on it) can deadlock the install. New
/// shells inherit the PATH straight from the persisted HKCU `Environment`
/// value, which is what the UAT requires.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn home(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-user-cli-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn current_binary(home: &Path) -> PathBuf {
        let binary = home
            .join(".config")
            .join("herdr-mcp")
            .join("runtime")
            .join("current")
            .join("herdr-mcp");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, b"runtime-binary").unwrap();
        binary
    }

    /// user hm shim | Given the generated Windows batch shims for one runtime | When payloads are generated for hm and herdr-mcp | Then only hm.cmd carries the internal marker and herdr-mcp.cmd stays unchanged.
    #[test]
    fn user_windows_cmd_payloads_mark_only_hm_entry() {
        let target = PathBuf::from(
            "C:\\Users\\example\\.config\\herdr-mcp\\runtime\\current\\herdr-mcp.exe",
        );
        let public = cmd_payload(&target, false);
        let hm = cmd_payload(&target, true);

        assert_eq!(
            public,
            format!("@echo off\r\n\"{}\" %*\r\n", target.to_string_lossy())
        );
        assert_eq!(
            hm,
            format!(
                "@echo off\r\n\"{}\" {} %*\r\n",
                target.to_string_lossy(),
                crate::hm::HM_CMD_DISPATCH_ARG
            )
        );
        assert!(!public.contains(crate::hm::HM_CMD_DISPATCH_ARG));
        assert!(hm.contains(crate::hm::HM_CMD_DISPATCH_ARG));
    }

    #[test]
    fn creates_symlink_to_runtime_current_when_missing() {
        let home = home("create");
        let target = current_binary(&home);

        let result = ensure_link(&home, &target).unwrap();
        assert!(result.changed);
        assert_eq!(result.path, user_cli_path(&home));
        assert_eq!(result.target, target);
        assert_eq!(fs::read_link(&result.path).unwrap(), target);

        let again = ensure_link(&home, &target).unwrap();
        assert!(!again.changed);
        assert_eq!(fs::read_link(&again.path).unwrap(), target);
    }

    #[test]
    fn replaces_repo_bash_bridge_symlink() {
        let home = home("repo-bridge");
        let target = current_binary(&home);
        let path = user_cli_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let repo_bridge = home.join("Documents/herdr-mcp/bin/herdr-mcp");
        fs::create_dir_all(repo_bridge.parent().unwrap()).unwrap();
        fs::write(&repo_bridge, b"#!/bin/bash\n").unwrap();
        symlink(&repo_bridge, &path).unwrap();

        let result = ensure_link(&home, &target).unwrap();
        assert!(result.changed);
        assert_eq!(fs::read_link(&path).unwrap(), target);
    }

    #[test]
    fn replaces_bootstrap_regular_file_copy() {
        let home = home("regular-file");
        let target = current_binary(&home);
        let path = user_cli_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"bootstrap-binary-copy").unwrap();

        let result = ensure_link(&home, &target).unwrap();
        assert!(result.changed);
        assert_eq!(fs::read_link(&path).unwrap(), target);
    }

    #[test]
    fn refuses_directory_at_user_cli_path() {
        let home = home("directory");
        let target = current_binary(&home);
        let path = user_cli_path(&home);
        fs::create_dir_all(&path).unwrap();

        let error = ensure_link(&home, &target).unwrap_err();
        assert!(error.contains("refusing to replace non-file"));
        assert!(path.is_dir());
    }

    #[test]
    fn remove_only_owned_symlink() {
        let owned_home = home("remove-owned");
        let target = current_binary(&owned_home);
        ensure_link(&owned_home, &target).unwrap();
        assert!(remove_link_if_owned(&owned_home, &target).unwrap());
        assert!(fs::symlink_metadata(user_cli_path(&owned_home)).is_err());

        let foreign_home = home("remove-foreign");
        let target = current_binary(&foreign_home);
        let path = user_cli_path(&foreign_home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let foreign = foreign_home.join("other-bin");
        fs::write(&foreign, b"other").unwrap();
        symlink(&foreign, &path).unwrap();
        assert!(!remove_link_if_owned(&foreign_home, &target).unwrap());
        assert_eq!(fs::read_link(&path).unwrap(), foreign);
    }

    #[test]
    fn rejects_relative_target() {
        let home = home("relative");
        let error = ensure_link(&home, Path::new("runtime/current/herdr-mcp")).unwrap_err();
        assert!(error.contains("must be absolute"));
    }

    #[test]
    fn maintains_and_removes_hm_symlink_only_when_owned() {
        let owned_home = home("hm-owned");
        let target = current_binary(&owned_home);

        // Rejects checkout/worktree/target/fixed-generation paths before creating any link.
        for disallowed in [
            owned_home.join("repo/target/debug/herdr-mcp"),
            owned_home.join(".config/herdr-mcp/runtime/generations/rust-abc/herdr-mcp"),
        ] {
            let err = ensure_link(&owned_home, &disallowed).unwrap_err();
            assert!(
                err.contains("runtime/current/herdr-mcp"),
                "unexpected error: {err}"
            );
            assert!(fs::symlink_metadata(hm_cli_path(&owned_home)).is_err());
        }

        // Install creates both `herdr-mcp` and `hm` pointing to runtime/current/herdr-mcp.
        let first = ensure_link(&owned_home, &target).unwrap();
        assert!(first.changed);
        assert_eq!(fs::read_link(user_cli_path(&owned_home)).unwrap(), target);
        assert_eq!(fs::read_link(hm_cli_path(&owned_home)).unwrap(), target);

        let second = ensure_link(&owned_home, &target).unwrap();
        assert!(!second.changed);

        // Uninstall removes both owned symlinks.
        assert!(remove_link_if_owned(&owned_home, &target).unwrap());
        assert!(fs::symlink_metadata(user_cli_path(&owned_home)).is_err());
        assert!(fs::symlink_metadata(hm_cli_path(&owned_home)).is_err());

        // Foreign `hm` symlink is left untouched on uninstall even when `herdr-mcp` is owned.
        let mixed_home = home("hm-foreign");
        let mixed_target = current_binary(&mixed_home);
        ensure_link(&mixed_home, &mixed_target).unwrap();
        let foreign_hm = mixed_home.join("other-hm");
        fs::write(&foreign_hm, b"foreign").unwrap();
        fs::remove_file(hm_cli_path(&mixed_home)).unwrap();
        symlink(&foreign_hm, hm_cli_path(&mixed_home)).unwrap();

        assert!(remove_link_if_owned(&mixed_home, &mixed_target).unwrap());
        assert!(fs::symlink_metadata(user_cli_path(&mixed_home)).is_err());
        assert_eq!(fs::read_link(hm_cli_path(&mixed_home)).unwrap(), foreign_hm);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn path_registration_is_idempotent_literal_and_profile_form() {
        let home = Path::new("C:\\Users\\example");
        let bin_dir = home.join(".local").join("bin");
        let candidate = normalized_segment(&bin_dir);
        let profile_form = normalized_profile_form(&bin_dir, home);

        // Fresh PATH: not present.
        assert!(!path_segment_present(
            "C:\\Windows;C:\\Tools",
            &candidate,
            &profile_form
        ));
        // Literal already present (repeat install must not append again).
        assert!(path_segment_present(
            "C:\\Windows;C:\\USERS\\EXAMPLE\\.local\\bin;C:\\Tools",
            &candidate,
            &profile_form
        ));
        // %USERPROFILE% expandable form already present: also idempotent.
        assert!(path_segment_present(
            "C:\\Windows;%USERPROFILE%\\.local\\bin;C:\\Tools",
            &candidate,
            &profile_form
        ));
    }

    #[test]
    fn unregistration_removes_only_our_segment() {
        let home = Path::new("C:\\Users\\example");
        let bin_dir = home.join(".local").join("bin");
        let candidate = normalized_segment(&bin_dir);
        let profile_form = normalized_profile_form(&bin_dir, home);
        let current = "C:\\Windows;c:\\users\\example\\.local\\bin;C:\\Tools";
        assert!(path_segment_present(current, &candidate, &profile_form));
        let updated = current
            .split(';')
            .filter(|segment| !segment_eq(segment, &candidate, &profile_form))
            .collect::<Vec<_>>()
            .join(";");
        assert_eq!(updated, "C:\\Windows;C:\\Tools");
    }
}

/// Shadowing of the managed Windows shim by a legacy `herdr-mcp.exe` / `hm.exe`.
///
/// A real device reported that after an upgrade `herdr-mcp --version` still
/// printed the old version: `%USERPROFILE%\.local\bin\herdr-mcp.exe` (a copy the
/// operator placed there following the documented "download the binary, put it
/// on the user PATH" install protocol) wins PATHEXT resolution over the managed
/// `herdr-mcp.cmd` shim in the same directory. The decision below is pure so
/// every platform can test it; only the scan/rename I/O is Windows-specific.
#[cfg(test)]
mod shadow_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

    fn managed_dir() -> PathBuf {
        PathBuf::from(r"C:\Users\example\.local\bin")
    }

    fn candidate(
        name: &str,
        dir: &Path,
        in_managed_dir: bool,
        sha256: Option<&str>,
        generation_sha256: Option<&str>,
    ) -> ShadowCandidate {
        ShadowCandidate {
            path: dir.join(name),
            in_managed_dir,
            regular_file: true,
            sha256: sha256.map(str::to_owned),
            generation_sha256: generation_sha256.map(str::to_owned),
            inside_managed_runtime: Some(false),
            read_error: None,
        }
    }

    fn scan(pathext: &str, candidates: Vec<ShadowCandidate>) -> ShadowScan {
        ShadowScan {
            managed_bin_dir: managed_dir(),
            pathext: pathext.to_owned(),
            candidates,
        }
    }

    fn digest(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-mcp-shadow-{label}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// user keeps hm subcommands working | Given verified legacy copies of both
    /// commands in the managed bin directory | When the shadow decision runs
    /// | Then only herdr-mcp.exe is renamed and hm.exe is diagnosed in place.
    #[test]
    fn user_upgrade_given_verified_managed_copies_when_decided_then_only_renames_herdr_mcp() {
        let sha = digest('a');
        let plan = decide_shadow_repair(&scan(
            DEFAULT_PATHEXT,
            vec![
                candidate(
                    "herdr-mcp.exe",
                    &managed_dir(),
                    true,
                    Some(&sha),
                    Some(&sha),
                ),
                candidate("hm.exe", &managed_dir(), true, Some(&sha), Some(&sha)),
            ],
        ));

        assert_eq!(
            plan.moves,
            vec![ShadowMove {
                from: managed_dir().join("herdr-mcp.exe"),
                backup: managed_dir().join("herdr-mcp.exe.shadowed"),
                generation: "rust-aaaaaaaaaaaaaaaa".to_owned(),
            }]
        );
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        let warning = &plan.warnings[0];
        assert_eq!(warning.code, ShadowWarningCode::HmEntryKept);
        assert_eq!(warning.path, managed_dir().join("hm.exe"));
        assert!(warning.command.is_empty());
        assert!(warning.detail.contains("argv[0]"));
    }

    /// user keeps the immutable generation intact | Given a digest-matching
    /// candidate whose real path is inside the managed runtime tree and one
    /// whose identity cannot be established | When the shadow decision runs
    /// | Then neither is renamed and both are diagnosed.
    #[test]
    fn user_upgrade_given_runtime_tree_candidate_when_decided_then_warns_without_renaming() {
        let sha = digest('d');
        let mut inside = candidate(
            "herdr-mcp.exe",
            &managed_dir(),
            true,
            Some(&sha),
            Some(&sha),
        );
        inside.inside_managed_runtime = Some(true);
        let mut unknown = candidate(
            "herdr-mcp.exe",
            &managed_dir(),
            true,
            Some(&sha),
            Some(&sha),
        );
        unknown.inside_managed_runtime = None;
        let outside = candidate(
            "herdr-mcp.exe",
            &managed_dir(),
            true,
            Some(&sha),
            Some(&sha),
        );

        let plan = decide_shadow_repair(&scan(DEFAULT_PATHEXT, vec![inside, unknown, outside]));
        assert_eq!(plan.moves.len(), 1, "{:?}", plan.moves);
        assert_eq!(plan.moves[0].from, managed_dir().join("herdr-mcp.exe"));
        assert_eq!(plan.warnings.len(), 2, "{:?}", plan.warnings);
        assert_eq!(
            plan.warnings
                .iter()
                .map(|warning| warning.code)
                .collect::<Vec<_>>(),
            vec![
                ShadowWarningCode::InsideManagedRuntime,
                ShadowWarningCode::PathIdentityUnknown,
            ]
        );
        assert!(
            plan.warnings
                .iter()
                .all(|warning| warning.command.is_empty())
        );
        assert!(
            plan.warnings[0]
                .detail
                .contains("inside the managed runtime directory")
        );
        assert!(
            plan.warnings[1]
                .detail
                .contains("cannot establish the real path")
        );
    }

    /// user keeps a successful scan when a sibling file is unreadable | Given
    /// one candidate with a read error and a verified candidate in the same
    /// directory | When the shadow decision runs | Then the verified copy is
    /// still renamed and the failure is a separate scan_failed warning.
    #[test]
    fn user_doctor_given_one_unreadable_file_when_decided_then_keeps_sibling_result() {
        let sha = digest('e');
        let mut failed = candidate("hm.exe", &managed_dir(), true, None, None);
        failed.read_error = Some("cannot inspect hm.exe: access denied".to_owned());
        let good = candidate(
            "herdr-mcp.exe",
            &managed_dir(),
            true,
            Some(&sha),
            Some(&sha),
        );

        let plan = decide_shadow_repair(&scan(DEFAULT_PATHEXT, vec![failed, good]));
        assert_eq!(plan.moves.len(), 1, "{:?}", plan.moves);
        assert_eq!(plan.moves[0].from, managed_dir().join("herdr-mcp.exe"));
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        let warning = &plan.warnings[0];
        assert_eq!(warning.code, ShadowWarningCode::ScanFailed);
        assert!(warning.command.is_empty());
        assert!(warning.detail.contains("access denied"));
    }

    /// user reads stable doctor JSON keys | Given a Windows diagnosis in a
    /// warning state | When its JSON payload is built | Then the documented
    /// key names stay stable for consumers.
    #[test]
    fn user_doctor_given_warning_state_when_json_built_then_keys_are_stable() {
        use crate::user_cli::UserCliDiagnosis;
        let diagnosis = UserCliDiagnosis {
            path: managed_dir().join("herdr-mcp.cmd"),
            shadowed: true,
            pending_moves: Vec::new(),
            warnings: vec![ShadowWarning {
                code: ShadowWarningCode::HmEntryKept,
                path: managed_dir().join("hm.exe"),
                command: String::new(),
                detail: "argv[0] would change".to_owned(),
            }],
        };
        let payload = serde_json::json!({ "user_cli": diagnosis.json() });
        let mut keys = payload["user_cli"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, vec!["path", "pending_moves", "shadowed", "warnings"]);
    }

    /// user gets an accurate diagnosis instead of a deletion | Given an
    /// unproven copy, a reparse point, a `.cmd`-first PATHEXT and no candidates
    /// | When the shadow decision runs | Then only the unproven managed file is
    /// diagnosed with its path, reason and exact PowerShell rename command.
    #[test]
    fn user_upgrade_given_unproven_or_reparse_managed_copy_when_decided_then_warns_only() {
        let sha = digest('b');
        let cased = PathBuf::from(r"C:\Users\Example\.local\bin");
        let unproven = candidate("herdr-mcp.exe", &cased, true, Some(&sha), None);

        let plan = decide_shadow_repair(&scan(DEFAULT_PATHEXT, vec![unproven]));
        assert!(plan.moves.is_empty(), "{:?}", plan.moves);
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        let warning = &plan.warnings[0];
        assert_eq!(warning.code, ShadowWarningCode::UnprovenManagedEntry);
        assert_eq!(warning.path, cased.join("herdr-mcp.exe"));
        assert!(
            warning.detail.contains("ownership is unproven"),
            "{}",
            warning.detail
        );
        assert_eq!(
            warning.command,
            format!(
                "Rename-Item -LiteralPath '{}' 'herdr-mcp.exe.shadowed'",
                warning.path.display()
            )
        );

        let mut reparse = candidate("herdr-mcp.exe", &managed_dir(), true, None, None);
        reparse.regular_file = false;
        reparse.inside_managed_runtime = None;
        let plan = decide_shadow_repair(&scan(DEFAULT_PATHEXT, vec![reparse]));
        assert!(plan.moves.is_empty());
        assert_eq!(
            plan.warnings[0].code,
            ShadowWarningCode::UnprovenManagedEntry
        );

        // A `.cmd`-first shell lets the shim win in the managed directory, and
        // an empty candidate set needs no repair.
        let probe = candidate(
            "herdr-mcp.exe",
            &managed_dir(),
            true,
            Some(&sha),
            Some(&sha),
        );
        let hm = candidate("hm.exe", &managed_dir(), true, Some(&sha), Some(&sha));
        let plan = decide_shadow_repair(&scan(".COM;.CMD;.BAT;.EXE", vec![probe, hm]));
        assert!(
            plan.moves.is_empty() && plan.warnings.is_empty(),
            "{:?}",
            plan.warnings
        );
        let plan = decide_shadow_repair(&scan(DEFAULT_PATHEXT, Vec::new()));
        assert!(plan.moves.is_empty() && plan.warnings.is_empty());
    }

    /// user can fix a PATH-order problem themselves | Given a byte-identical
    /// copy in an earlier PATH entry with a `.cmd`-first PATHEXT | When the
    /// shadow decision runs | Then it is diagnosed without touching it, even
    /// though the managed shim wins within its own directory, and a quote in
    /// the path is doubled in the PowerShell literal.
    #[test]
    fn user_upgrade_given_earlier_path_copy_when_decided_then_warns_without_touching() {
        let tools = PathBuf::from(r"C:\Tools");
        let sha = digest('c');
        let copy = candidate("herdr-mcp.exe", &tools, false, Some(&sha), Some(&sha));

        let plan = decide_shadow_repair(&scan(".COM;.CMD;.BAT;.EXE", vec![copy]));
        assert!(plan.moves.is_empty(), "{:?}", plan.moves);
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        let warning = &plan.warnings[0];
        assert_eq!(warning.code, ShadowWarningCode::EarlierPathEntry);
        assert!(
            warning.detail.contains("resolves before"),
            "{}",
            warning.detail
        );
        assert!(
            warning.detail.contains("copy_of_installed_generation=true"),
            "{}",
            warning.detail
        );
        assert_eq!(
            warning.command,
            format!(
                "Rename-Item -LiteralPath '{}' 'herdr-mcp.exe.shadowed'",
                warning.path.display()
            )
        );

        assert_eq!(ps_literal("plain"), "'plain'");
        assert_eq!(ps_literal("C:\\a'b"), "'C:\\a''b'");
    }

    /// user keeps every earlier backup | Given a taken backup name | When the
    /// backup is planned and the legacy file is moved aside | Then the next
    /// numbered name receives the identical bytes and the taken backup is kept.
    #[test]
    fn user_upgrade_given_taken_backup_when_moving_aside_then_preserves_both() {
        let path = managed_dir().join("herdr-mcp.exe");
        assert_eq!(
            shadow_backup_path(&path, 0),
            managed_dir().join("herdr-mcp.exe.shadowed")
        );
        assert_eq!(
            shadow_backup_path(&path, 1),
            managed_dir().join("herdr-mcp.exe.shadowed-2")
        );
        assert_eq!(
            shadow_backup_path(&path, 2),
            managed_dir().join("herdr-mcp.exe.shadowed-3")
        );
        assert_eq!(
            shadow_backup_path(&path, 8),
            managed_dir().join("herdr-mcp.exe.shadowed-9")
        );
        assert_eq!(
            shadow_backup_path(&path, 9),
            managed_dir().join("herdr-mcp.exe.shadowed-10")
        );
        let taken = (0..9)
            .map(|attempt| shadow_backup_path(&path, attempt))
            .collect::<Vec<_>>();
        assert_eq!(
            next_free_backup(&path, 9, |backup| taken.iter().any(|taken| taken == backup)),
            managed_dir().join("herdr-mcp.exe.shadowed-10")
        );

        let dir = temp_dir("move-aside");
        let legacy = dir.join("herdr-mcp.exe");
        let taken = dir.join("herdr-mcp.exe.shadowed");
        fs::write(&legacy, b"legacy-1.4.1-bytes").unwrap();
        fs::write(&taken, b"previous-backup").unwrap();

        let error = move_file_no_replace(&legacy, &taken).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(legacy.exists());
        assert_eq!(fs::read(&taken).unwrap(), b"previous-backup");

        let free = shadow_backup_path(&legacy, 1);
        move_file_no_replace(&legacy, &free).unwrap();
        assert!(!legacy.exists());
        assert_eq!(fs::read(&free).unwrap(), b"legacy-1.4.1-bytes");
        assert_eq!(fs::read(&taken).unwrap(), b"previous-backup");
        let _ = fs::remove_dir_all(&dir);
    }
}
