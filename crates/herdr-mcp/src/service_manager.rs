//! Platform service manager for the Rust local runtime.
//!
//! macOS uses launchd; Linux uses `systemd --user` when available and an
//! ownership-checked detached user-process fallback in init-less environments.
//! Windows uses a current-user Startup-folder shortcut plus ownership-checked detached user processes.
//! On macOS, the default production launchd label stays `dev.herdr-mcp.server`
//! so callers and the browser extension keep a single primary service identity.
//! Named instances (`HERDR_MCP_INSTANCE` / `--instance`) suffix labels and ports
//! for same-uid UAT and never rewrite `~/.local/bin/herdr-mcp`.
//! A Rust install is content-addressed under `runtime/generations/` and launchd
//! points at the stable `runtime/current/herdr-mcp` path. Replacing an existing
//! Node service is explicit (`service install --adopt-node`) and transactional:
//! the old server/watchdog plists and generation pointer are restored if the
//! Rust service cannot bootstrap and pass `/health`.

use crate::cli::ServiceCommand;
use serde_json::Value;
use std::process::ExitCode;

pub fn run(command: ServiceCommand) -> Result<ExitCode, String> {
    #[cfg(target_os = "linux")]
    {
        crate::linux_service_manager::run(command)
    }

    #[cfg(target_os = "windows")]
    {
        crate::windows_service_manager::run(command)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = command;
        Err("service manager is unsupported on this platform".to_owned())
    }

    #[cfg(target_os = "macos")]
    {
        macos::run(command)
    }
}

/// Service lifecycle and migration journal mutations acquire this lease.
#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
const MUTATION_LOCK_FILE: &str = "service-mutation.lock";

#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
pub(crate) fn mutation_lock_path(config_dir: &std::path::Path) -> std::path::PathBuf {
    config_dir.join(MUTATION_LOCK_FILE)
}

/// Exclusive file-backed lease on `<config_dir>/service-mutation.lock`.
///
/// Shared by the macOS service lifecycle and the single-host migration journal
/// so both serialize on the same lock file instead of keeping parallel lock
/// implementations. The lease records the canonical config directory it locked,
/// so a caller can refuse to mutate a different directory.
#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
pub(crate) struct ServiceMutationLease {
    config_dir: std::path::PathBuf,
    /// Held for its lifetime: dropping it unlocks (`flock(LOCK_UN)` on Unix
    /// unless handed to the macOS guardian; `UnlockFileEx` on Windows) and
    /// closes the descriptor/handle.
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    file: std::fs::File,
    /// Set when `fd()` hands this open file description to a macOS guardian
    /// child via `dup2(..., GUARDIAN_LOCK_FD)`. While set, `Drop` skips
    /// `LOCK_UN` and closes only the parent descriptor so the guardian retains
    /// the inherited `flock` across parent unwind/exit.
    #[cfg(target_os = "macos")]
    shared_with_guardian: std::sync::atomic::AtomicBool,
}

#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
impl ServiceMutationLease {
    #[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
    pub(crate) fn acquire(config_dir: &std::path::Path) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        macos::precheck_orphan_before_lease(config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            use std::os::unix::io::AsRawFd;

            ensure_secure_dir(config_dir)?;
            let lock_path = mutation_lock_path(config_dir);
            if let Ok(metadata) = std::fs::symlink_metadata(&lock_path)
                && metadata.file_type().is_symlink()
            {
                return Err("service mutation lock must not be a symlink".to_owned());
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|error| format!("cannot open service mutation lock: {error}"))?;
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot secure service mutation lock: {error}"))?;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(format!(
                    "another service mutation is in progress: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self {
                config_dir: canonical_config_dir(config_dir),
                file,
                #[cfg(target_os = "macos")]
                shared_with_guardian: std::sync::atomic::AtomicBool::new(false),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
            use windows_sys::Win32::Storage::FileSystem::{
                LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
            };
            use windows_sys::Win32::System::IO::OVERLAPPED;

            ensure_secure_dir(config_dir)?;
            let lock_path = mutation_lock_path(config_dir);
            if let Ok(metadata) = std::fs::symlink_metadata(&lock_path)
                && metadata.file_type().is_symlink()
            {
                return Err("service mutation lock must not be a symlink".to_owned());
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|error| format!("cannot open service mutation lock: {error}"))?;
            let mut overlapped = OVERLAPPED::default();
            let locked = unsafe {
                LockFileEx(
                    file.as_raw_handle() as HANDLE,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if locked == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
                    return Err(format!("another service mutation is in progress: {error}"));
                }
                return Err(format!("cannot lock service mutation lock: {error}"));
            }
            Ok(Self {
                // `migration_journal::executor::verify_lease` compares the
                // lease against `fs::canonicalize(config_dir)`; on Windows that
                // yields a verbatim `\\?\` path, so the lease must hold the
                // canonical form on every platform.
                config_dir: canonical_config_dir(config_dir),
                file,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = config_dir;
            Err("service mutation lock is unsupported on this platform".to_owned())
        }
    }

    /// Config directory this lease actually locked (canonicalized when possible).
    pub(crate) fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    /// Raw descriptor the leased file holds, for the macOS guardian hand-off check.
    #[cfg(target_os = "macos")]
    pub(super) fn fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;

        self.shared_with_guardian
            .store(true, std::sync::atomic::Ordering::Release);
        self.file.as_raw_fd()
    }

    /// Duplicate the underlying lock descriptor in Unix tests to deterministically
    /// simulate a concurrent `fork()->exec()` child inheriting the same OFD.
    #[cfg(all(unix, test))]
    pub(crate) fn clone_fd_for_test(&self) -> std::fs::File {
        self.file
            .try_clone()
            .expect("duplicate service mutation lease descriptor for test")
    }
}

#[cfg(unix)]
impl Drop for ServiceMutationLease {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;

        #[cfg(target_os = "macos")]
        if self
            .shared_with_guardian
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
impl Drop for ServiceMutationLease {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let mut overlapped = OVERLAPPED::default();
        unsafe {
            let _ = UnlockFileEx(
                self.file.as_raw_handle() as HANDLE,
                0,
                1,
                0,
                &mut overlapped,
            );
        }
    }
}

#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
fn canonical_config_dir(config_dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf())
}

pub(crate) fn acquire_mutation_lock() -> Result<ServiceMutationLease, String> {
    #[cfg(target_os = "macos")]
    {
        macos::acquire_mutation_lock()
    }
    #[cfg(target_os = "windows")]
    {
        let paths = crate::paths::RuntimePaths::discover()?;
        ServiceMutationLease::acquire(&paths.config_dir)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("service_manager_currently_requires_macos".to_owned())
    }
}

/// Private-directory helper: refuses a symlinked path, creates what is missing,
/// and secures the result with mode `0o700`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn ensure_secure_dir(path: &std::path::Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(format!("{} must not be a symlink", path.display()));
    }
    std::fs::create_dir_all(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot secure {}: {error}", path.display()))?;
    }
    Ok(())
}

/// `fsync` a directory so a rename or a new directory entry survives a crash.
#[cfg(unix)]
pub(crate) fn sync_dir(path: &std::path::Path) -> Result<(), String> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| format!("cannot sync directory {}: {error}", path.display()))
}

#[cfg(not(unix))]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn sync_dir(_path: &std::path::Path) -> Result<(), String> {
    Ok(())
}

/// Durable artifact write: exclusive sibling temp file, permissions and file
/// `fsync` before an atomic `rename`, then a parent-directory `fsync` where the
/// platform supports one (`sync_dir` is a no-op off Unix). Windows writes the
/// single-host migration journal through this same path.
pub(crate) fn atomic_write_fsynced(
    path: &std::path::Path,
    bytes: &[u8],
    mode: u32,
) -> Result<(), String> {
    atomic_write_fsynced_with_parent_sync(path, bytes, mode, || {}, sync_dir)
}

/// Durable artifact write that runs `on_renamed` immediately after `rename`
/// makes `path` visible on disk, before `sync_parent` completes. Callers that
/// persist recovery evidence use `on_renamed` to mark the file as durable
/// evidence so a subsequent `sync_parent` failure never deletes the snapshot.
pub(crate) fn atomic_write_fsynced_with_parent_sync(
    path: &std::path::Path,
    bytes: &[u8],
    mode: u32,
    on_renamed: impl FnOnce(),
    sync_parent: impl FnOnce(&std::path::Path) -> Result<(), String>,
) -> Result<(), String> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(format!("{} must not be a symlink", path.display()));
    }

    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|error| format!("cannot generate temp filename suffix: {error}"))?;
    let temp = parent.join(format!(
        ".{}.tmp-{}-{:x}",
        path.file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("herdr-mcp"),
        std::process::id(),
        u64::from_le_bytes(random)
    ));
    // `create_new` is the ownership claim: never remove a temp path we did not
    // create, so cleanup below only runs for a file this call produced.
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)
    };
    #[cfg(not(unix))]
    let opened = {
        let _ = mode;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
    };
    let mut file = match opened {
        Ok(file) => file,
        Err(error) => return Err(format!("cannot create {}: {error}", temp.display())),
    };
    let written = (|| -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(|error| format!("cannot chmod {}: {error}", temp.display()))?;
        }
        file.write_all(bytes)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", temp.display()))?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot replace {}: {error}", path.display()));
    }
    on_renamed();
    sync_parent(parent)
}

pub(crate) fn run_with_mutation_lock(
    command: ServiceCommand,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (command, mutation_lock);
        Err("service_manager_currently_requires_macos".to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        macos::run_with_mutation_lock(command, mutation_lock)
    }
}

/// Crate-internal install-from-payload seam: the current orchestrator owns the
/// entire service lifecycle transaction while the installed generation bytes
/// come from an explicit payload path (used by `dev rollback` to restore a
/// pinned older PROD binary without executing that older binary as the
/// orchestrator). Normal public `service install` never routes through this
/// seam; it keeps `current_exe` as both orchestrator and payload.
pub(crate) fn run_install_from_payload(
    adopt_node: bool,
    payload_binary: &std::path::Path,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (adopt_node, payload_binary, mutation_lock);
        Err("service_manager_currently_requires_macos".to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        macos::run_install_from_payload(adopt_node, payload_binary, mutation_lock)
    }
}

/// Return the managed Rust binary targeted by the current ready rollback.
/// This is read-only preflight data; `rollback()` independently revalidates the
/// ledger and target immediately before mutation.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn rollback_target_runtime_binary() -> Result<Option<std::path::PathBuf>, String> {
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }

    #[cfg(target_os = "macos")]
    {
        macos::rollback_target_runtime_binary()
    }
}

/// Versioned managed-service layout contract.
///
/// `SplitCandidateV1` is the historical four-process topology (a `candidate`
/// launchd job plus separate supervisor and production Link owners).
/// `SingleHostV1` is the single host that owns every subsystem in one process.
/// `SingleHostAppV1` runs the single host from the stable macOS
/// `~/Applications/Herdr MCP.app` bundle.
/// The layout is recorded in the managed plist so read-only inspection can
/// distinguish the shapes without guessing from process or health state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum ServiceLayout {
    SplitCandidateV1,
    SingleHostV1,
    SingleHostAppV1,
}

impl ServiceLayout {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SplitCandidateV1 => "split_candidate_v1",
            Self::SingleHostV1 => "single_host_v1",
            Self::SingleHostAppV1 => "single_host_app_v1",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "split_candidate_v1" => Some(Self::SplitCandidateV1),
            "single_host_v1" => Some(Self::SingleHostV1),
            "single_host_app_v1" => Some(Self::SingleHostAppV1),
            _ => None,
        }
    }

    pub(crate) fn is_single_host(self) -> bool {
        matches!(self, Self::SingleHostV1 | Self::SingleHostAppV1)
    }
}

/// Managed-plist environment key carrying the versioned [`ServiceLayout`].
/// Split plists stay markerless (their shape is already unambiguous from
/// `ProgramArguments`), so existing production plist bytes do not change.
pub(crate) const SERVICE_LAYOUT_ENV_KEY: &str = "HERDR_MCP_SERVICE_LAYOUT";

/// Separate supervisor and production Link sidecars belong to the split layout
/// only. An unknown/absent layout keeps the legacy behavior: the installed
/// shape today is always split.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn layout_needs_separate_sidecars(layout: Option<ServiceLayout>) -> bool {
    !layout.is_some_and(ServiceLayout::is_single_host)
}

/// Read-only layout of the installed managed service artifact. `None` means
/// absent, unparsable, unowned, or unsupported-platform; callers must then keep
/// the legacy split behavior instead of assuming a host owner.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn installed_service_layout(
    home: &std::path::Path,
    config_dir: &std::path::Path,
    instance: &crate::instance::InstanceId,
) -> Option<ServiceLayout> {
    #[cfg(target_os = "macos")]
    {
        macos::installed_service_layout(home, config_dir, instance)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (home, config_dir, instance);
        None
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{
    HostStartRecoveryAction, PrecommitHostDisposition, PrecommitPollOutcome, activate_host_update,
    activate_single_host_dev_payload, activate_staged_host_app_update,
    ensure_no_conflicting_app_transaction, grant_first_app, pending_first_app_bundle,
    poll_precommit_candidate_status, precheck_app_journal_before_host_reap_disposition,
    precheck_standalone_candidate, recover_app_transaction_on_host_start, run_host_migrate,
    should_pause_auto_update_for_pending_first_app, single_host_link_overrides,
    single_host_supervisor_ready, stage_host_app_update,
};

#[cfg(target_os = "macos")]
pub(crate) fn installed_single_host(paths: &crate::paths::RuntimePaths) -> bool {
    std::env::var_os("HOME").is_some_and(|home| {
        installed_service_layout(
            std::path::Path::new(&home),
            &paths.config_dir,
            &paths.instance,
        )
        .is_some_and(ServiceLayout::is_single_host)
    })
}

/// Read-only snapshot of on-disk service artifacts (plist + `runtime/current`).
/// Never reads or returns `HERDR_MCP_TOKEN` or other secrets, and never mutates
/// launchd, plists, or `runtime/current`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceArtifactSnapshot {
    pub(crate) label: String,
    pub(crate) implementation: &'static str,
    pub(crate) service_layout: Option<ServiceLayout>,
    pub(crate) plist_generation: Option<String>,
    pub(crate) current_generation: Option<String>,
    pub(crate) current_target_present: bool,
    pub(crate) current_target_error: Option<String>,
    pub(crate) plist_error: Option<String>,
    /// Set on platforms where macOS LaunchAgent plist inspection does not apply.
    pub(crate) platform_unsupported_reason: Option<String>,
}

impl ServiceArtifactSnapshot {
    #[cfg(any(not(target_os = "macos"), test))]
    pub(crate) fn unsupported_platform(instance: &crate::instance::InstanceId, os: &str) -> Self {
        let reason = format!("service_artifact_inspection_not_supported_on_{os}");
        Self {
            label: instance.service_label(),
            implementation: "unsupported",
            service_layout: None,
            plist_generation: None,
            current_generation: None,
            current_target_present: false,
            current_target_error: Some(reason.clone()),
            plist_error: None,
            platform_unsupported_reason: Some(reason),
        }
    }
}

/// Read-only inspection of on-disk service artifacts for a given `(home, config_dir, instance)`.
pub(crate) fn inspect_service_artifacts(
    home: &std::path::Path,
    config_dir: &std::path::Path,
    instance: &crate::instance::InstanceId,
) -> ServiceArtifactSnapshot {
    #[cfg(target_os = "macos")]
    {
        macos::inspect_service_artifacts(home, config_dir, instance)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (home, config_dir);
        ServiceArtifactSnapshot::unsupported_platform(instance, std::env::consts::OS)
    }
}

/// Read-only legacy-CLI diagnosis for `doctor` on Windows. Named instances
/// skip it, matching `service install`. Kept out of `doctor_status()` so its
/// many callers do not re-scan PATH and re-hash the runtime binary.
#[cfg(target_os = "windows")]
pub fn user_cli_diagnosis() -> Option<crate::user_cli::UserCliDiagnosis> {
    crate::windows_service_manager::user_cli_diagnosis()
}

/// Read-only service ownership snapshot for `doctor`. Never mutates launchd.
pub fn doctor_status() -> Result<serde_json::Value, String> {
    #[cfg(target_os = "linux")]
    {
        crate::linux_service_manager::doctor_status()
    }

    #[cfg(target_os = "windows")]
    {
        crate::windows_service_manager::doctor_status()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(serde_json::json!({
            "ok": false,
            "implementation": "unsupported",
            "detail": "service manager is unsupported on this platform",
        }))
    }

    #[cfg(target_os = "macos")]
    {
        macos::doctor_status()
    }
}

/// Return the active local runtime bearer only for an in-process doctor probe.
/// The caller must never print, serialize, or otherwise expose this value.
pub(crate) fn doctor_runtime_token() -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    let managed_token = macos::doctor_runtime_token();

    #[cfg(target_os = "linux")]
    let managed_token = crate::linux_service_manager::doctor_runtime_token();

    #[cfg(target_os = "windows")]
    let managed_token = crate::windows_service_manager::doctor_runtime_token();

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if let Ok(Some(token)) = &managed_token {
        return Ok(Some(token.clone()));
    }

    if let Ok(token) = std::env::var("HERDR_MCP_TOKEN")
        && !token.trim().is_empty()
    {
        return Ok(Some(token));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(None)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        managed_token
    }
}

/// How to compensate a committed service install when a post-commit step fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
enum InstallPostCommitRecovery {
    /// The install was a no-op (already active); nothing to compensate.
    None,
    /// The install replaced a prior service; roll back to the previous generation.
    Rollback,
    /// The install created a fresh service; uninstall it.
    Uninstall,
}

/// Decide the compensation for a committed install from its result alone.
///
/// A no-op install (`already_active`) changed nothing and needs no recovery. A
/// real install that produced a `rollback_id` replaced a prior service and is
/// recovered by rollback; a real install with no `rollback_id` was a fresh
/// install and is recovered by uninstall.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn install_post_commit_recovery(result: &Value) -> InstallPostCommitRecovery {
    if result.get("already_active").and_then(Value::as_bool) == Some(true) {
        return InstallPostCommitRecovery::None;
    }
    if result.get("rollback_id").is_some_and(Value::is_null) {
        InstallPostCommitRecovery::Uninstall
    } else {
        InstallPostCommitRecovery::Rollback
    }
}

/// Run the fail-fast post-commit sequence for a committed service install.
///
/// Order is fixed: product identity persistence, then update-uninstall fence
/// clearing, then checked auto-update scheduler setup. Any failure is
/// propagated (never silently swallowed). When the install actually changed the
/// service, the committed service change is compensated via rollback or
/// uninstall first; only after that compensation succeeds are the pre-install
/// integration snapshots (identity marker, service-uninstall fence, auto-update
/// scheduler) restored, so a failed post-commit step can never leave an
/// unfenced scheduler able to resurrect a service that compensation just
/// uninstalled. Any compensation or restore failure is reported alongside the
/// original error.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn install_post_commit<Identity, Fence, Scheduler, Rollback, Uninstall, Restore>(
    result: &Value,
    identity: Identity,
    fence: Fence,
    scheduler: Scheduler,
    rollback: Rollback,
    uninstall: Uninstall,
    restore_integrations: Restore,
) -> Result<Value, String>
where
    Identity: FnOnce() -> Result<(), String>,
    Fence: FnOnce() -> Result<(), String>,
    Scheduler: FnOnce() -> Result<Value, String>,
    Rollback: FnOnce() -> Result<(), String>,
    Uninstall: FnOnce() -> Result<(), String>,
    Restore: FnOnce() -> Result<(), String>,
{
    let recovery = install_post_commit_recovery(result);
    let post_commit = (|| -> Result<Value, String> {
        if result.get("ok").and_then(Value::as_bool) == Some(true) {
            identity()?;
        }
        fence()?;
        scheduler()
    })();
    match post_commit {
        Ok(scheduler) => Ok(scheduler),
        Err(error) => {
            let compensation = match recovery {
                InstallPostCommitRecovery::None => Ok(()),
                InstallPostCommitRecovery::Rollback => rollback(),
                InstallPostCommitRecovery::Uninstall => uninstall(),
            };
            // Restore integrations only after service compensation succeeded.
            let restore = match compensation {
                Ok(()) => restore_integrations(),
                Err(compensation_error) => Err(format!(
                    "compensating service recovery failed: {compensation_error}"
                )),
            };
            Err(match restore {
                Ok(()) => format!(
                    "service install committed but a post-commit step failed and the service change was recovered ({recovery:?}): {error}"
                ),
                Err(restore_error) => format!(
                    "service install committed but a post-commit step failed: {error}; compensating service recovery and integration restore also failed: {restore_error}"
                ),
            })
        }
    }
}

#[cfg(test)]
mod post_commit_tests {
    use super::*;
    use serde_json::json;

    fn fresh_install_result() -> Value {
        json!({
            "ok": true,
            "implementation": "rust",
            "generation": "rust-abc",
            "rollback_id": Value::Null,
            "already_active": false,
        })
    }

    fn upgrade_install_result() -> Value {
        json!({
            "ok": true,
            "implementation": "rust",
            "generation": "rust-abc",
            "rollback_id": "rb-123-rust-abc",
        })
    }

    fn noop_install_result() -> Value {
        json!({
            "ok": true,
            "implementation": "rust",
            "already_active": true,
            "rollback_id": Value::Null,
        })
    }

    #[test]
    fn recovery_decision_matches_install_shape() {
        assert_eq!(
            install_post_commit_recovery(&noop_install_result()),
            InstallPostCommitRecovery::None
        );
        assert_eq!(
            install_post_commit_recovery(&fresh_install_result()),
            InstallPostCommitRecovery::Uninstall
        );
        assert_eq!(
            install_post_commit_recovery(&upgrade_install_result()),
            InstallPostCommitRecovery::Rollback
        );
    }

    #[test]
    fn identity_failure_propagates_and_compensates_upgrade_with_rollback() {
        let mut rolled_back = false;
        let mut uninstalled = false;
        let mut restored = false;
        let err = install_post_commit(
            &upgrade_install_result(),
            || Err("identity boom".to_owned()),
            || Ok(()),
            || Ok(json!({ "ok": true })),
            || {
                rolled_back = true;
                Ok(())
            },
            || {
                uninstalled = true;
                Ok(())
            },
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("identity boom"));
        assert!(err.contains("Rollback"));
        assert!(rolled_back);
        assert!(!uninstalled);
        assert!(restored, "integrations must be restored after compensation");
    }

    #[test]
    fn identity_failure_propagates_and_compensates_fresh_with_uninstall() {
        let mut rolled_back = false;
        let mut uninstalled = false;
        let mut restored = false;
        let err = install_post_commit(
            &fresh_install_result(),
            || Err("identity boom".to_owned()),
            || Ok(()),
            || Ok(json!({ "ok": true })),
            || {
                rolled_back = true;
                Ok(())
            },
            || {
                uninstalled = true;
                Ok(())
            },
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("identity boom"));
        assert!(err.contains("Uninstall"));
        assert!(!rolled_back);
        assert!(uninstalled);
        assert!(restored);
    }

    #[test]
    fn fence_failure_propagates_and_compensates() {
        let mut rolled_back = false;
        let mut restored = false;
        let err = install_post_commit(
            &upgrade_install_result(),
            || Ok(()),
            || Err("fence boom".to_owned()),
            || Ok(json!({ "ok": true })),
            || {
                rolled_back = true;
                Ok(())
            },
            || unreachable!("fresh install must not be chosen for upgrade"),
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("fence boom"));
        assert!(rolled_back);
        assert!(restored);
    }

    #[test]
    fn scheduler_failure_propagates_and_compensates() {
        let mut uninstalled = false;
        let mut restored = false;
        let err = install_post_commit(
            &fresh_install_result(),
            || Ok(()),
            || Ok(()),
            || Err("scheduler boom".to_owned()),
            || unreachable!("upgrade must not be chosen for fresh install"),
            || {
                uninstalled = true;
                Ok(())
            },
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("scheduler boom"));
        assert!(uninstalled);
        assert!(restored);
    }

    #[test]
    fn noop_failure_propagates_without_service_compensation_but_restores_integrations() {
        let compensated = std::cell::Cell::new(false);
        let restored = std::cell::Cell::new(false);
        let err = install_post_commit(
            &noop_install_result(),
            || Err("identity boom".to_owned()),
            || Ok(()),
            || Ok(json!({ "ok": true })),
            || {
                compensated.set(true);
                Ok(())
            },
            || {
                compensated.set(true);
                Ok(())
            },
            || {
                restored.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("identity boom"));
        assert!(
            !compensated.get(),
            "a no-op install must not compensate the service"
        );
        assert!(
            restored.get(),
            "a no-op install must still restore prior integration state"
        );
    }

    #[test]
    fn success_returns_scheduler_without_compensation_or_restore() {
        let compensated = std::cell::Cell::new(false);
        let restored = std::cell::Cell::new(false);
        let scheduler = install_post_commit(
            &upgrade_install_result(),
            || Ok(()),
            || Ok(()),
            || Ok(json!({ "ok": true, "installed": true })),
            || {
                compensated.set(true);
                Ok(())
            },
            || {
                compensated.set(true);
                Ok(())
            },
            || {
                restored.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            scheduler.get("installed").and_then(Value::as_bool),
            Some(true)
        );
        assert!(!compensated.get());
        assert!(!restored.get());
    }

    #[test]
    fn compensation_failure_is_reported_alongside_original_error() {
        let err = install_post_commit(
            &upgrade_install_result(),
            || Ok(()),
            || Err("fence boom".to_owned()),
            || Ok(json!({ "ok": true })),
            || Err("rollback boom".to_owned()),
            || unreachable!(),
            || unreachable!("restore must not run when compensation failed"),
        )
        .unwrap_err();
        assert!(err.contains("fence boom"));
        assert!(err.contains("rollback boom"));
    }

    #[test]
    fn restore_failure_is_reported_alongside_original_error() {
        let err = install_post_commit(
            &upgrade_install_result(),
            || Ok(()),
            || Err("fence boom".to_owned()),
            || Ok(json!({ "ok": true })),
            || Ok(()),
            || unreachable!(),
            || Err("restore boom".to_owned()),
        )
        .unwrap_err();
        assert!(err.contains("fence boom"));
        assert!(err.contains("restore boom"));
    }

    #[test]
    fn identity_success_then_fence_failure_restores_integrations() {
        let mut identity_called = false;
        let mut restored = false;
        let err = install_post_commit(
            &upgrade_install_result(),
            || {
                identity_called = true;
                Ok(())
            },
            || Err("fence boom".to_owned()),
            || Ok(json!({ "ok": true })),
            || Ok(()),
            || unreachable!(),
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(identity_called, "identity must run before the fence step");
        assert!(err.contains("fence boom"));
        assert!(restored);
    }

    #[test]
    fn identity_and_fence_success_then_scheduler_failure_restores_integrations() {
        let mut identity_called = false;
        let mut fence_called = false;
        let mut restored = false;
        let err = install_post_commit(
            &fresh_install_result(),
            || {
                identity_called = true;
                Ok(())
            },
            || {
                fence_called = true;
                Ok(())
            },
            || Err("scheduler boom".to_owned()),
            || unreachable!(),
            || Ok(()),
            || {
                restored = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(identity_called);
        assert!(fence_called);
        assert!(err.contains("scheduler boom"));
        assert!(restored);
    }
}

#[cfg(test)]
mod mutation_lease_tests {
    use super::*;

    fn unique_lease_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-mcp-lease-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mutation_lock_path_joins_expected_filename() {
        let dir = std::path::Path::new("/tmp/example-config");
        assert_eq!(mutation_lock_path(dir), dir.join("service-mutation.lock"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn service_mutation_lease_records_canonical_config_dir_and_blocks_concurrent_holder() {
        let root = unique_lease_dir("concurrent");
        let dir_a = root.join("cfg-a");
        let dir_b = root.join("cfg-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let lease_a = ServiceMutationLease::acquire(&dir_a).unwrap();
        assert_eq!(lease_a.config_dir(), canonical_config_dir(&dir_a).as_path());

        let err = ServiceMutationLease::acquire(&dir_a)
            .err()
            .expect("second holder on same config dir must fail");
        assert!(
            err.contains("another service mutation is in progress"),
            "unexpected error: {err}"
        );

        let lease_b = ServiceMutationLease::acquire(&dir_b).unwrap();
        drop(lease_b);
        drop(lease_a);

        // On macOS flock state follows the open file description across fork(2).
        // Parallel tests can inherit this unique fixture lock for the short
        // fork-to-exec window even after the parent File has been dropped.
        // Wait only for that bounded CLOEXEC handoff; a persistent lock leak
        // must still fail this test.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let reacquired = loop {
            match ServiceMutationLease::acquire(&dir_a) {
                Ok(lock) => break lock,
                Err(error)
                    if error.starts_with("another service mutation is in progress:")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("service mutation lock was not released: {error}"),
            }
        };
        drop(reacquired);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn service_mutation_lease_drop_unlocks_even_with_duplicated_fd() {
        let root = unique_lease_dir("drop-unlock-dup");
        let lease = ServiceMutationLease::acquire(&root).unwrap();
        let dup_fd = lease.clone_fd_for_test();

        let err = ServiceMutationLease::acquire(&root)
            .err()
            .expect("second holder on same config dir must fail while lease is active");
        assert!(
            err.contains("another service mutation is in progress"),
            "unexpected error: {err}"
        );

        drop(lease);
        let reacquired = ServiceMutationLease::acquire(&root)
            .expect("drop must release flock even when a duplicated FD remains open");
        drop(reacquired);
        drop(dup_fd);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn service_mutation_lease_preserves_flock_after_guardian_fd_handoff() {
        use std::os::unix::io::{AsRawFd, FromRawFd};

        let root = unique_lease_dir("guardian-handoff");
        let lease = ServiceMutationLease::acquire(&root).unwrap();
        let raw_fd = lease.fd();
        let guardian_fd = unsafe {
            let dup = libc::dup(raw_fd);
            assert!(dup >= 0, "dup failed: {}", std::io::Error::last_os_error());
            std::fs::File::from_raw_fd(dup)
        };

        drop(lease);
        let err = ServiceMutationLease::acquire(&root)
            .err()
            .expect("flock must stay held for macOS guardian after parent lease drops");
        assert!(
            err.contains("another service mutation is in progress"),
            "unexpected error: {err}"
        );

        unsafe {
            let _ = libc::flock(guardian_fd.as_raw_fd(), libc::LOCK_UN);
        }
        drop(guardian_fd);

        let reacquired = ServiceMutationLease::acquire(&root)
            .expect("lock must be acquirable once guardian exits");
        drop(reacquired);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn service_mutation_lease_rejects_symlink_lock_file() {
        let root = unique_lease_dir("symlink");
        let cfg = root.join("cfg");
        let target = root.join("target");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, mutation_lock_path(&cfg)).unwrap();

        let err = ServiceMutationLease::acquire(&cfg)
            .err()
            .expect("symlink lock file must be rejected");
        assert!(
            err.contains("must not be a symlink"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_service_mutation_lease_enforces_exclusive_lock_file_ex() {
        let root = unique_lease_dir("win-lockfileex");
        let dir_a = root.join("cfg-a");
        let dir_b = root.join("cfg-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let lease_a = ServiceMutationLease::acquire(&dir_a).unwrap();
        assert!(mutation_lock_path(&dir_a).is_file());
        assert_eq!(lease_a.config_dir(), canonical_config_dir(&dir_a).as_path());

        let err = ServiceMutationLease::acquire(&dir_a)
            .err()
            .expect("two concurrent Windows lease holders on same dir must fail");
        assert!(
            err.contains("another service mutation is in progress"),
            "unexpected error: {err}"
        );

        let lease_b = ServiceMutationLease::acquire(&dir_b).unwrap();
        drop(lease_b);
        drop(lease_a);

        let reacquired = ServiceMutationLease::acquire(&dir_a).unwrap();
        drop(reacquired);
        let _ = std::fs::remove_dir_all(&root);
    }
}

pub(crate) mod lifecycle_probe;
#[cfg(target_os = "macos")]
mod macos;
