#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::cli::ServiceCommand;
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::service_manager::{SERVICE_LAYOUT_ENV_KEY, ServiceLayout, ServiceMutationLease};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod migration;

const SERVICE_UNIT: &str = "herdr-mcp.service";
const LINK_UNIT: &str = "herdr-mcp-link.service";
const HEALTH_BUDGET: Duration = Duration::from_secs(12);
const BACKEND_FILE: &str = "linux-service-backend";
const SERVICE_PROCESS_FILE: &str = "service-process.json";
const LINK_PROCESS_FILE: &str = "link-process.json";
const SYSTEMD_BACKEND: &str = "rust-systemd-user";
const PROCESS_BACKEND: &str = "rust-process-user";
const WSL_UNSUPPORTED_IMPLEMENTATION: &str = "unsupported-wsl";
const CGROUP_ESCAPED_ENV: &str = "HERDR_MCP_CGROUP_ESCAPED";
const LINUX_GUARDIAN_IMMEDIATE_ENV: &str = "HERDR_MCP_LINUX_GUARDIAN_IMMEDIATE";
const SYSTEMD_RUN_BIN: &str = "systemd-run";
const LINUX_GUARDIAN_PIPE_FD: i32 = 3;
const GUARDIAN_LEASE_WAIT_BUDGET: Duration = Duration::from_secs(2);

pub(crate) fn cgroup_membership_contains_managed_service(proc_cgroup: &str) -> bool {
    proc_cgroup.lines().any(|line| {
        let Some(path) = line.splitn(3, ':').nth(2) else {
            return false;
        };
        path.split('/')
            .any(|segment| segment == SERVICE_UNIT || segment == LINK_UNIT)
    })
}

pub(crate) fn current_process_in_managed_service_cgroup() -> bool {
    fs::read_to_string("/proc/self/cgroup")
        .map(|contents| cgroup_membership_contains_managed_service(&contents))
        .unwrap_or(false)
}

pub(crate) fn build_systemd_run_scope_command(
    program: &Path,
    args: &[std::ffi::OsString],
    description: &str,
) -> Command {
    let mut command = Command::new(SYSTEMD_RUN_BIN);
    command
        .arg("--user")
        .arg("--scope")
        .arg("--quiet")
        .arg("--collect")
        .arg(format!("--description={description}"))
        .arg("--")
        .arg(program)
        .args(args)
        .env(CGROUP_ESCAPED_ENV, "1");
    command
}

fn escape_managed_service_cgroup_for(
    operation: &str,
    in_service_cgroup: bool,
    already_escaped: bool,
) -> Result<bool, String> {
    if !in_service_cgroup {
        return Ok(false);
    }
    if already_escaped {
        return Err(format!(
            "refusing recursive systemd cgroup escape for {operation}: process is still inside managed service cgroup"
        ));
    }
    Ok(true)
}

pub(crate) fn escape_managed_service_cgroup_if_needed(operation: &str) -> Result<(), String> {
    if !escape_managed_service_cgroup_for(
        operation,
        current_process_in_managed_service_cgroup(),
        env::var_os(CGROUP_ESCAPED_ENV).is_some(),
    )? {
        return Ok(());
    }
    let exe = env::current_exe().map_err(|error| {
        format!("cannot resolve executable for cgroup escape during {operation}: {error}")
    })?;
    let args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    let mut command =
        build_systemd_run_scope_command(&exe, &args, "Herdr MCP detached service operation");
    let error = command.exec();
    Err(format!(
        "cannot escape managed systemd service cgroup for {operation} via systemd-run --user --scope: {error}"
    ))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxHostStartAction {
    Proceed,
    ConvergedToBaseline,
}

fn set_cloexec(fd: i32) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(format!(
            "cannot inspect pipe descriptor flags: {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(format!(
            "cannot mark pipe descriptor close-on-exec: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn relocate_pipe_fd_above(fd: i32, min_fd: i32) -> Result<i32, String> {
    if fd != LINUX_GUARDIAN_PIPE_FD {
        return Ok(fd);
    }
    let relocated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, min_fd) };
    let error = std::io::Error::last_os_error();
    unsafe {
        libc::close(fd);
    }
    if relocated == -1 {
        return Err(format!("cannot relocate guardian pipe descriptor: {error}"));
    }
    Ok(relocated)
}

#[cfg(not(test))]
fn arm_real_cutover_guardian(migration_id: &str) -> Result<CutoverGuardianHandle, String> {
    let exe = env::current_exe().map_err(|error| {
        format!("cannot resolve executable for Linux cutover guardian: {error}")
    })?;
    let parent_pid = std::process::id().to_string();
    let mut command = Command::new(&exe);
    command
        .args([
            "service",
            "__guardian",
            "--transaction",
            migration_id,
            "--parent-pid",
            &parent_pid,
        ])
        .env_remove("HERDR_MCP_EXEC_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_guardian_with_pipe(&mut command)
}

fn spawn_guardian_with_pipe(command: &mut Command) -> Result<CutoverGuardianHandle, String> {
    let mut fds = [0_i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!(
            "cannot create Linux cutover guardian pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    if let Err(error) = set_cloexec(fds[0]).and_then(|()| set_cloexec(fds[1])) {
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(error);
    }
    let read_fd = match relocate_pipe_fd_above(fds[0], LINUX_GUARDIAN_PIPE_FD + 1) {
        Ok(fd) => fd,
        Err(error) => {
            unsafe {
                libc::close(fds[1]);
            }
            return Err(error);
        }
    };
    let write_fd = match relocate_pipe_fd_above(fds[1], LINUX_GUARDIAN_PIPE_FD + 1) {
        Ok(fd) => fd,
        Err(error) => {
            unsafe {
                libc::close(read_fd);
            }
            return Err(error);
        }
    };
    let read_file = unsafe { File::from_raw_fd(read_fd) };
    let write_file = unsafe { File::from_raw_fd(write_fd) };

    let child_read_fd = read_file.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            loop {
                if libc::dup2(child_read_fd, LINUX_GUARDIAN_PIPE_FD) != -1 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            }
            libc::close(child_read_fd);
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|error| format!("cannot spawn Linux cutover guardian: {error}"))?;
    drop(read_file);
    Ok(CutoverGuardianHandle {
        write_end: Some(write_file),
        child: Some(child),
    })
}

fn wait_for_pipe_eof(fd: i32) -> Result<(), String> {
    let mut buf = [0_u8; 64];
    loop {
        let read = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if read == 0 {
            return Ok(());
        }
        if read < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!(
                "Linux cutover guardian parent-death pipe failed: {error}"
            ));
        }
    }
}

fn acquire_lease_for_guardian(
    config_dir: &Path,
    budget: Duration,
) -> Result<ServiceMutationLease, String> {
    let deadline = Instant::now() + budget;
    loop {
        match ServiceMutationLease::acquire(config_dir) {
            Ok(lease) => return Ok(lease),
            Err(error)
                if error.contains("another service mutation is in progress")
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
}

fn run_cutover_guardian(
    paths: &LinuxPaths,
    transaction_id: &str,
    _parent_pid: u32,
) -> Result<(), String> {
    if env::var_os(LINUX_GUARDIAN_IMMEDIATE_ENV).is_none() {
        wait_for_pipe_eof(LINUX_GUARDIAN_PIPE_FD)?;
    }
    run_cutover_guardian_with(paths, transaction_id, &RealLinuxServiceOps)
}

pub(super) fn run_cutover_guardian_with(
    paths: &LinuxPaths,
    transaction_id: &str,
    ops: &dyn LinuxServiceOps,
) -> Result<(), String> {
    use crate::migration_journal::{self, ResumeOutcome};

    let initial = migration_journal::inspect_resume_state(&paths.config_dir);
    if matches!(
        initial.outcome,
        ResumeOutcome::None | ResumeOutcome::RolledBack | ResumeOutcome::AlreadyCommitted
    ) {
        return Ok(());
    }
    if initial
        .journal
        .as_ref()
        .is_some_and(|persisted| persisted.journal.migration_id != transaction_id)
    {
        return Ok(());
    }

    let lease = acquire_lease_for_guardian(&paths.config_dir, GUARDIAN_LEASE_WAIT_BUDGET)?;
    let under_lease = migration_journal::inspect_resume_state(&paths.config_dir);
    if matches!(
        under_lease.outcome,
        ResumeOutcome::None | ResumeOutcome::RolledBack | ResumeOutcome::AlreadyCommitted
    ) {
        return Ok(());
    }
    if under_lease
        .journal
        .as_ref()
        .is_some_and(|persisted| persisted.journal.migration_id != transaction_id)
    {
        return Ok(());
    }

    migration::recover_interrupted_with(paths, &lease, ops)
}

fn spawn_real_out_of_cgroup_recovery(migration_id: &str) -> Result<(), String> {
    let exe = env::current_exe().map_err(|error| {
        format!("cannot resolve executable for Linux out-of-cgroup recovery: {error}")
    })?;
    let self_pid = std::process::id().to_string();
    let args = [
        std::ffi::OsString::from("service"),
        std::ffi::OsString::from("__guardian"),
        std::ffi::OsString::from("--transaction"),
        std::ffi::OsString::from(migration_id),
        std::ffi::OsString::from("--parent-pid"),
        std::ffi::OsString::from(self_pid),
    ];
    let mut command = build_systemd_run_scope_command(&exe, &args, "Herdr MCP cutover recovery");
    command
        .env(LINUX_GUARDIAN_IMMEDIATE_ENV, "1")
        .env_remove("HERDR_MCP_EXEC_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = command
        .status()
        .map_err(|error| format!("cannot launch out-of-cgroup Linux cutover recovery: {error}"))?;
    if !status.success() {
        return Err(format!(
            "out-of-cgroup Linux cutover recovery exited with {status}"
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn recover_interrupted_on_host_start() -> Result<LinuxHostStartAction, String> {
    let paths = LinuxPaths::discover()?;
    let managed_single_host = env::var(SERVICE_LAYOUT_ENV_KEY)
        .ok()
        .as_deref()
        .and_then(ServiceLayout::parse)
        == Some(ServiceLayout::SingleHostV1);
    recover_interrupted_on_host_start_with(&paths, managed_single_host, &RealLinuxServiceOps)
}

pub(super) fn recover_interrupted_on_host_start_with(
    paths: &LinuxPaths,
    managed_single_host: bool,
    ops: &dyn LinuxServiceOps,
) -> Result<LinuxHostStartAction, String> {
    use crate::migration_journal::{self, ResumeOutcome};
    use crate::single_host::{HostOwnerMode, MigrationJournalState};

    if !managed_single_host {
        return Ok(LinuxHostStartAction::Proceed);
    }
    let initial = migration_journal::inspect_resume_state(&paths.config_dir);
    if matches!(
        initial.outcome,
        ResumeOutcome::None | ResumeOutcome::RolledBack | ResumeOutcome::AlreadyCommitted
    ) {
        return Ok(LinuxHostStartAction::Proceed);
    }
    let lease = match ServiceMutationLease::acquire(&paths.config_dir) {
        Ok(lease) => lease,
        Err(error) if error.contains("another service mutation is in progress") => {
            if initial
                .journal
                .as_ref()
                .is_some_and(|p| p.journal.state == MigrationJournalState::RollingBack)
            {
                return Ok(LinuxHostStartAction::ConvergedToBaseline);
            }
            return Ok(LinuxHostStartAction::Proceed);
        }
        Err(error) => return Err(error),
    };
    let state = migration_journal::inspect_resume_state(&paths.config_dir);
    if matches!(
        state.outcome,
        ResumeOutcome::None | ResumeOutcome::RolledBack | ResumeOutcome::AlreadyCommitted
    ) {
        return Ok(LinuxHostStartAction::Proceed);
    }
    let journal = state
        .journal
        .ok_or("Linux migration journal is unreadable; refusing to start half-migrated host")?
        .journal;
    if !matches!(journal.from_mode, HostOwnerMode::SeparateLinuxOwners)
        && journal.to_mode != HostOwnerMode::SeparateLinuxOwners
    {
        return Err("active migration journal does not belong to the Linux service manager".into());
    }
    if ops.current_in_managed_service_cgroup() {
        let migration_id = journal.migration_id;
        drop(lease);
        ops.spawn_out_of_cgroup_recovery(paths, &migration_id)?;
    } else {
        migration::recover_interrupted_with(paths, &lease, ops)?;
    }
    Ok(LinuxHostStartAction::ConvergedToBaseline)
}

pub(super) struct CutoverGuardianHandle {
    write_end: Option<File>,
    child: Option<std::process::Child>,
}

impl CutoverGuardianHandle {
    #[cfg(test)]
    pub(super) fn noop() -> Self {
        Self {
            write_end: None,
            child: None,
        }
    }

    pub(super) fn disarm_and_reap(mut self) {
        self.write_end.take();
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) | Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

pub(super) trait LinuxServiceOps {
    fn systemctl(&self, args: &[&str]) -> Result<(), String>;
    fn unit_owner(&self, paths: &LinuxPaths, link: bool) -> Result<(Option<u32>, bool), String>;
    fn owner_pid(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<Option<u32>, String>;
    fn stop_owner(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<(), String>;
    fn start_owner(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<(), String>;
    fn wait_for_health(&self, paths: &LinuxPaths) -> Result<(), String>;
    fn wait_for_unit_active(&self, unit: &str, budget: Duration) -> Result<(), String>;
    fn verified_host(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        generation: &str,
    ) -> Option<Value>;
    fn wait_for_host(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        generation: &str,
        link_required: bool,
    ) -> Result<(), String>;
    fn prove_external_link_absent(&self, paths: &LinuxPaths) -> Result<(), String>;
    fn arm_cutover_guardian(
        &self,
        paths: &LinuxPaths,
        migration_id: &str,
    ) -> Result<CutoverGuardianHandle, String>;
    fn current_in_managed_service_cgroup(&self) -> bool;
    fn spawn_out_of_cgroup_recovery(
        &self,
        paths: &LinuxPaths,
        migration_id: &str,
    ) -> Result<(), String>;
    #[cfg(test)]
    fn simulated_crash(&self) -> bool {
        false
    }
}

pub(super) struct RealLinuxServiceOps;

impl LinuxServiceOps for RealLinuxServiceOps {
    fn systemctl(&self, args: &[&str]) -> Result<(), String> {
        systemctl(args)
    }

    fn unit_owner(&self, paths: &LinuxPaths, link: bool) -> Result<(Option<u32>, bool), String> {
        unit_owner(paths, link)
    }

    fn owner_pid(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<Option<u32>, String> {
        owner_pid(paths, backend, link)
    }

    fn stop_owner(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<(), String> {
        stop_owner(paths, backend, link)
    }

    fn start_owner(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        link: bool,
    ) -> Result<(), String> {
        start_owner(paths, backend, link)
    }

    fn wait_for_health(&self, paths: &LinuxPaths) -> Result<(), String> {
        wait_for_health(paths)
    }

    fn wait_for_unit_active(&self, unit: &str, budget: Duration) -> Result<(), String> {
        wait_for_unit_active(unit, budget)
    }

    fn verified_host(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        generation: &str,
    ) -> Option<Value> {
        verified_host(paths, backend, generation)
    }

    fn wait_for_host(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        generation: &str,
        link_required: bool,
    ) -> Result<(), String> {
        wait_for_host(paths, backend, generation, link_required)
    }

    fn prove_external_link_absent(&self, paths: &LinuxPaths) -> Result<(), String> {
        prove_external_link_absent(paths)
    }

    fn arm_cutover_guardian(
        &self,
        _paths: &LinuxPaths,
        migration_id: &str,
    ) -> Result<CutoverGuardianHandle, String> {
        #[cfg(not(test))]
        {
            arm_real_cutover_guardian(migration_id)
        }
        #[cfg(test)]
        {
            let _ = migration_id;
            Ok(CutoverGuardianHandle::noop())
        }
    }

    fn current_in_managed_service_cgroup(&self) -> bool {
        current_process_in_managed_service_cgroup()
    }

    fn spawn_out_of_cgroup_recovery(
        &self,
        _paths: &LinuxPaths,
        migration_id: &str,
    ) -> Result<(), String> {
        spawn_real_out_of_cgroup_recovery(migration_id)
    }
}

fn detect_wsl_environment(
    distro_name: Option<&str>,
    interop: Option<&str>,
    kernel_release: Option<&str>,
) -> bool {
    distro_name.is_some_and(|value| !value.trim().is_empty())
        || interop.is_some_and(|value| !value.trim().is_empty())
        || kernel_release.is_some_and(|value| value.to_ascii_lowercase().contains("microsoft"))
}

fn wsl_environment_detected() -> bool {
    let distro_name = env::var("WSL_DISTRO_NAME").ok();
    let interop = env::var("WSL_INTEROP").ok();
    let kernel_release = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    detect_wsl_environment(
        distro_name.as_deref(),
        interop.as_deref(),
        kernel_release.as_deref(),
    )
}

fn unsupported_wsl_error(operation: &str) -> String {
    format!(
        "unsupported_platform_wsl: {operation} is not supported in WSL; use a qualified native Linux or macOS workstation"
    )
}

fn ensure_supported_linux_workstation_for(operation: &str, is_wsl: bool) -> Result<(), String> {
    if is_wsl {
        return Err(unsupported_wsl_error(operation));
    }
    Ok(())
}

pub(crate) fn ensure_supported_linux_workstation(operation: &str) -> Result<(), String> {
    ensure_supported_linux_workstation_for(operation, wsl_environment_detected())
}

fn unsupported_wsl_status_value() -> Value {
    json!({
        "ok": false,
        "supported": false,
        "implementation": WSL_UNSUPPORTED_IMPLEMENTATION,
        "platform": "wsl",
        "detail": "WSL is not a qualified Herdr-MCP production workstation target; use native Linux or macOS",
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinuxBackend {
    SystemdUser,
    DetachedProcess,
}

impl LinuxBackend {
    fn implementation(self) -> &'static str {
        match self {
            Self::SystemdUser => SYSTEMD_BACKEND,
            Self::DetachedProcess => PROCESS_BACKEND,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct LinuxPaths {
    home: PathBuf,
    config_dir: PathBuf,
    runtime_root: PathBuf,
    generations_dir: PathBuf,
    current_link: PathBuf,
    current_binary: PathBuf,
    runtime_env: PathBuf,
    backend_file: PathBuf,
    service_process: PathBuf,
    link_process: PathBuf,
    systemd_dir: PathBuf,
    service_unit: PathBuf,
    link_unit: PathBuf,
    port: u16,
    herdr_socket: PathBuf,
}

impl LinuxPaths {
    fn layout_file(&self) -> PathBuf {
        self.runtime_root.join(SERVICE_LAYOUT_ENV_KEY)
    }

    fn rollback_file(&self) -> PathBuf {
        self.runtime_root.join("linux-rollback-generation")
    }

    fn discover() -> Result<Self, String> {
        let runtime = RuntimePaths::discover()?;
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is required for Linux installation".to_owned())?;
        let systemd_root = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let runtime_root = runtime.config_dir.join("runtime");
        let current_link = runtime_root.join("current");
        Ok(Self {
            home: home.clone(),
            config_dir: runtime.config_dir.clone(),
            generations_dir: runtime_root.join("generations"),
            current_binary: current_link.join("herdr-mcp"),
            current_link,
            runtime_env: runtime.config_dir.join("runtime.env"),
            backend_file: runtime_root.join(BACKEND_FILE),
            service_process: runtime_root.join(SERVICE_PROCESS_FILE),
            link_process: runtime_root.join(LINK_PROCESS_FILE),
            systemd_dir: systemd_root.join("systemd").join("user"),
            service_unit: systemd_root.join("systemd").join("user").join(SERVICE_UNIT),
            link_unit: systemd_root.join("systemd").join("user").join(LINK_UNIT),
            port: runtime.instance.default_port(),
            herdr_socket: runtime
                .herdr_socket
                .unwrap_or_else(|| home.join(".config/herdr/herdr.sock")),
            runtime_root,
        })
    }
}

pub fn run(command: ServiceCommand) -> Result<ExitCode, String> {
    match command {
        ServiceCommand::Install { adopt_node } => {
            if adopt_node {
                return Err("service install --adopt-node is only supported on macOS".to_owned());
            }
            ensure_supported_linux_workstation("service install")?;
            escape_managed_service_cgroup_if_needed("service install")?;
            install()?;
        }
        ServiceCommand::Status => print_json(&status_value()?)?,
        ServiceCommand::Start => {
            ensure_supported_linux_workstation("service start")?;
            escape_managed_service_cgroup_if_needed("service start")?;
            let paths = LinuxPaths::discover()?;
            let _lease = control_lease(&paths)?;
            let layout = installed_layout(&paths)?;
            if layout == ServiceLayout::SingleHostV1 {
                prove_external_link_absent(&paths)?;
            }
            let backend = backend_for_control(&paths)?;
            start_owner(&paths, backend, false)?;
            // Init-less hosts (containers, sandboxes) lose detached processes on
            // host restart. `service start` is the single idempotent recovery
            // command: it also brings an enrolled device's Link back.
            if layout == ServiceLayout::SplitCandidateV1 {
                ensure_enrolled_link_running(&paths)?;
            } else if let Some(generation) = current_generation(&paths) {
                wait_for_host(&paths, backend, &generation, false)?;
            }
            print_json(&status_value()?)?;
        }
        ServiceCommand::Stop => {
            escape_managed_service_cgroup_if_needed("service stop")?;
            let paths = LinuxPaths::discover()?;
            let _lease = control_lease(&paths)?;
            let backend = backend_for_control(&paths)?;
            stop_owner(&paths, backend, true)?;
            stop_owner(&paths, backend, false)?;
            print_json(&status_value()?)?;
        }
        ServiceCommand::Restart => {
            ensure_supported_linux_workstation("service restart")?;
            escape_managed_service_cgroup_if_needed("service restart")?;
            let paths = LinuxPaths::discover()?;
            let _lease = control_lease(&paths)?;
            let backend = backend_for_control(&paths)?;
            if installed_layout(&paths)? == ServiceLayout::SingleHostV1 {
                prove_external_link_absent(&paths)?;
                stop_owner(&paths, backend, false)?;
                start_owner(&paths, backend, false)?;
                let generation =
                    current_generation(&paths).ok_or("Linux host generation is missing")?;
                wait_for_host(&paths, backend, &generation, false)?;
            } else {
                match backend {
                    LinuxBackend::SystemdUser => systemctl(&["restart", SERVICE_UNIT])?,
                    LinuxBackend::DetachedProcess => {
                        stop_owner(&paths, backend, false)?;
                        start_owner(&paths, backend, false)?;
                    }
                }
                wait_for_health(&paths)?;
            }
            print_json(&status_value()?)?;
        }
        ServiceCommand::Uninstall => {
            escape_managed_service_cgroup_if_needed("service uninstall")?;
            uninstall()?;
        }
        ServiceCommand::Rollback => {
            ensure_supported_linux_workstation("service rollback")?;
            escape_managed_service_cgroup_if_needed("service rollback")?;
            rollback()?;
        }
        #[cfg(target_os = "linux")]
        ServiceCommand::RestoreSplit => {
            ensure_supported_linux_workstation("service rollback --restore-split")?;
            escape_managed_service_cgroup_if_needed("service rollback --restore-split")?;
            let paths = LinuxPaths::discover()?;
            let lease = control_lease(&paths)?;
            migration::reverse(&paths, &lease)?;
            print_json(&status_value()?)?;
        }
        ServiceCommand::Guardian {
            transaction_id,
            parent_pid,
        } => {
            let paths = LinuxPaths::discover()?;
            run_cutover_guardian(&paths, &transaction_id, parent_pid)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn control_lease(paths: &LinuxPaths) -> Result<ServiceMutationLease, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    migration::recover_interrupted(paths, &lease)?;
    Ok(lease)
}

pub fn doctor_status() -> Result<Value, String> {
    let mut value = status_value()?;
    value["ok"] = json!(value["loaded"] == true && value["healthy"] == true);
    Ok(value)
}

pub fn doctor_runtime_token() -> Result<Option<String>, String> {
    let paths = LinuxPaths::discover()?;
    match read_runtime_token(&paths.runtime_env) {
        Ok(token) => Ok(Some(token)),
        Err(error) if error.contains("not found") => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn print_link_status() -> Result<ExitCode, String> {
    print_json(&link_status_report()?)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn link_status_report() -> Result<Value, String> {
    if wsl_environment_detected() {
        return Ok(unsupported_wsl_status_value());
    }
    let paths = LinuxPaths::discover()?;
    let backend = backend_for_control(&paths)?;
    let single = installed_layout(&paths)? == ServiceLayout::SingleHostV1;
    let current_generation = current_generation(&paths);
    let host_health = single
        .then(|| verified_host(&paths, backend, current_generation.as_deref()?))
        .flatten();
    let link_loaded = if single {
        host_health
            .as_ref()
            .is_some_and(|health| health["single_host"]["subsystems"]["link"]["state"] == "ready")
    } else {
        owner_pid(&paths, backend, true)?.is_some()
    };
    let active_generation = if single {
        host_health
            .as_ref()
            .and_then(|health| health["runtime_generation"].as_str().map(str::to_owned))
    } else {
        crate::link::ownership::read_status_active_generation(
            &paths.config_dir.join("runtime-status.json"),
        )
    };
    let runtime_current_exists = paths.current_binary.is_file();

    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load(&runtime_paths.config_file)?;
    let relay_pool = crate::link::relay_manifest::load_cached_pool_from_config_dir(
        &paths.config_dir,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0),
    );
    let transport = crate::link::collect_transport_evidence_with_pool(
        config.edge_public_origin.as_deref(),
        config.edge_link_upstream_origin.as_deref(),
        &relay_pool.relays,
        relay_pool.source,
    );

    let mut report = linux_link_status_from_evidence(
        backend,
        link_loaded,
        runtime_current_exists,
        current_generation,
        active_generation,
        transport,
        &paths,
    );
    if single {
        report["production_owner"] = json!("single_host");
        report["link_unit"] = Value::Null;
        report["link_process"] = Value::Null;
        report["gates"][0]["detail"] = json!("Link readiness is reported by the managed host");
        report["gates"][2]["id"] = json!("host_generation_current");
    }
    Ok(report)
}

fn linux_link_status_from_evidence(
    backend: LinuxBackend,
    link_loaded: bool,
    runtime_current_exists: bool,
    current_generation: Option<String>,
    active_generation: Option<String>,
    transport: crate::link::TransportEvidence,
    paths: &LinuxPaths,
) -> Value {
    let runtime_generation_current = matches!(
        (current_generation.as_deref(), active_generation.as_deref()),
        (Some(current), Some(active)) if current == active
    );
    let operational_ready = link_loaded && runtime_current_exists && runtime_generation_current;
    let owner = if link_loaded { "rust" } else { "absent" };
    let link_owner_detail = if link_loaded {
        format!("{LINK_UNIT} is active under {}", backend.implementation())
    } else {
        format!(
            "{LINK_UNIT} is not active under {}",
            backend.implementation()
        )
    };
    let generation_detail = match (current_generation.as_deref(), active_generation.as_deref()) {
        (Some(current), Some(active)) if current == active => {
            format!("runtime/current and Link runtime status both report {current}")
        }
        (Some(current), Some(active)) => {
            format!("runtime/current is {current}, but Link runtime status reports {active}")
        }
        (Some(current), None) => {
            format!(
                "runtime/current is {current}, but Link runtime status has no active generation"
            )
        }
        (None, Some(active)) => {
            format!(
                "runtime/current generation is missing, but Link runtime status reports {active}"
            )
        }
        (None, None) => {
            "runtime/current and Link runtime status generations are missing".to_owned()
        }
    };

    json!({
        "ok": true,
        "platform": "linux",
        "supported": true,
        "implementation": backend.implementation(),
        "production_owner": owner,
        "production_ready_eligible": operational_ready,
        "operational_ready": operational_ready,
        "cutover_applicable": false,
        "cutover_sealed": false,
        "cutover_pending": false,
        "runtime_current": paths.current_binary,
        "link_unit": if backend == LinuxBackend::SystemdUser { Some(paths.link_unit.clone()) } else { None },
        "link_process": if backend == LinuxBackend::DetachedProcess { Some(paths.link_process.clone()) } else { None },
        "link_loaded": link_loaded,
        "gates": [
            {
                "id": "linux_link_owner_active",
                "category": "data_plane",
                "ok": link_loaded,
                "detail": link_owner_detail,
            },
            {
                "id": "runtime_current_exists",
                "category": "data_plane",
                "ok": runtime_current_exists,
                "detail": if runtime_current_exists {
                    "runtime/current resolves to an installed runtime binary"
                } else {
                    "runtime/current does not resolve to an installed runtime binary"
                },
            },
            {
                "id": "runtime_control_generation_current",
                "category": "data_plane",
                "ok": runtime_generation_current,
                "detail": generation_detail.clone(),
            },
        ],
        "production_runtime_alignment": {
            "current_generation": current_generation,
            "active_generation": active_generation,
            "runtime_control_active_matches_current": runtime_generation_current,
            "detail": generation_detail,
        },
        "transport": {
            "mcp_origin": transport.mcp_origin,
            "link_upstream": transport.link_upstream,
            "live_transport": transport.live_transport,
            "configured_preferred_transport": transport.configured_preferred_transport,
            "proxy_source": transport.proxy_source,
            "relay": transport.relay,
            "relay_policy": transport.relay_policy,
            "relay_selection": transport.relay_selection,
            "pool_source": transport.pool_source,
            "failover_ready": transport.failover_ready,
            "candidate_count": transport.candidate_count,
        },
        "next_action": if operational_ready {
            "Linux Link is operationally ready"
        } else {
            "Linux Link is not operationally ready; review the failing data-plane gates above"
        },
    })
}

pub fn ensure_link_installed() -> Result<(), String> {
    ensure_supported_linux_workstation("Link activation")?;
    escape_managed_service_cgroup_if_needed("link install")?;
    let paths = LinuxPaths::discover()?;
    let _lease = control_lease(&paths)?;
    if installed_layout(&paths)? == ServiceLayout::SingleHostV1 {
        return prove_external_link_absent(&paths);
    }
    ensure_link_installed_with_restart(false)
}

fn ensure_link_installed_with_restart(restart_existing: bool) -> Result<(), String> {
    ensure_supported_linux_workstation("Link activation")?;
    let paths = LinuxPaths::discover()?;
    if !paths.current_binary.exists() {
        return Err(
            "Linux runtime is not installed; run `herdr-mcp install` before activating the Link"
                .to_owned(),
        );
    }
    let generation = current_generation(&paths)
        .ok_or_else(|| "Linux runtime/current is missing before Link activation".to_owned())?;
    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime_paths.config_file, &runtime_paths.instance)?;
    let device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "Linux Link activation requires an enrolled edge.device_id".to_owned())?;
    let service = config.edge_link_keychain_service().ok_or_else(|| {
        "Linux Link activation cannot derive the device credential key".to_owned()
    })?;
    let account = current_account()?;
    crate::device_auth::DeviceCredentialStore::load_default(&service, &account).map_err(
        |error| format!("Linux Link activation cannot load credential for {device_id}: {error}"),
    )?;
    read_runtime_token(&paths.runtime_env)?;
    match backend_for_control(&paths)? {
        LinuxBackend::SystemdUser => {
            ensure_secure_dir(&paths.systemd_dir, 0o700)?;
            atomic_write(
                &paths.link_unit,
                link_unit_contents(&paths, &generation)?.as_bytes(),
                0o600,
            )?;
            systemctl(&["daemon-reload"])?;
            if restart_existing {
                systemctl(&["enable", LINK_UNIT])?;
                systemctl(&["restart", LINK_UNIT])?;
            } else {
                systemctl(&["enable", "--now", LINK_UNIT])?;
            }
            wait_for_unit_active(LINK_UNIT, Duration::from_secs(10)).map_err(|error| {
                let detail = journal_tail(LINK_UNIT);
                format!("{error}; recent journal: {detail}")
            })?;
        }
        LinuxBackend::DetachedProcess => {
            if restart_existing {
                stop_managed_process(&paths.link_process, "link")?;
            }
            start_link_process(&paths)?;
        }
    }
    Ok(())
}

pub fn install_link() -> Result<(), String> {
    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime_paths.config_file, &runtime_paths.instance)?;
    require_link_enrollment(&config)?;
    reconcile_link()
}

fn require_link_enrollment(config: &Config) -> Result<(), String> {
    if config.edge_device_id.is_some() {
        Ok(())
    } else {
        Err("Linux Link install requires an enrolled edge.device_id; run `herdr-mcp worker connect` first".to_owned())
    }
}

pub fn reconcile_link() -> Result<(), String> {
    ensure_supported_linux_workstation("Link reconcile")?;
    escape_managed_service_cgroup_if_needed("link reconcile")?;
    let paths = LinuxPaths::discover()?;
    let _lease = control_lease(&paths)?;
    reconcile_link_inner(&paths)
}

fn reconcile_link_inner(paths: &LinuxPaths) -> Result<(), String> {
    if installed_layout(paths)? == ServiceLayout::SingleHostV1 {
        prove_external_link_absent(paths)?;
        let backend = backend_for_control(paths)?;
        stop_owner(paths, backend, false)?;
        return start_owner(paths, backend, false);
    }
    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime_paths.config_file, &runtime_paths.instance)?;
    if config.edge_device_id.is_none() {
        return Ok(());
    }
    // A service install can move runtime/current while both the durable
    // runtime-control document and an already-running Link still point at the
    // previous generation. Reconcile the control document first: otherwise a
    // freshly restarted Link consumes the stale desired_active value and
    // advertises the superseded generation back to Edge again.
    reconcile_runtime_control(paths, &runtime_paths)?;
    ensure_link_installed_with_restart(true)
}

fn reconcile_runtime_control(
    paths: &LinuxPaths,
    runtime_paths: &RuntimePaths,
) -> Result<(), String> {
    crate::link::migrate_runtime_control::reconcile_current_generation_at(
        &paths.home,
        &runtime_paths.config_dir,
        &runtime_paths.config_dir.join("runtime-control.json"),
        &runtime_paths.config_dir.join("runtime-status.json"),
    )
    .map(|_| ())
}

pub fn runtime_token_for_link() -> Result<String, String> {
    ensure_supported_linux_workstation("Link runtime credential access")?;
    read_runtime_token(&LinuxPaths::discover()?.runtime_env)
}

fn install() -> Result<(), String> {
    let source = env::current_exe()
        .map_err(|error| format!("cannot resolve current herdr-mcp binary: {error}"))?;
    install_from(&source)
}

/// Install-from-payload seam used by `dev rollback`: the running binary
/// orchestrates the transaction while the installed generation bytes come from
/// an explicit (pinned) payload path that is never executed as orchestrator.
pub(crate) fn install_from_payload(payload: &Path) -> Result<ExitCode, String> {
    ensure_supported_linux_workstation("service install")?;
    escape_managed_service_cgroup_if_needed("service install")?;
    install_from(payload)?;
    Ok(ExitCode::SUCCESS)
}

fn install_from(source: &Path) -> Result<(), String> {
    ensure_supported_linux_workstation("service install")?;
    let paths = LinuxPaths::discover()?;
    let lease = control_lease(&paths)?;
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        "service_install",
    )?;
    let backend = backend_for_control(&paths)?;
    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime_paths.config_file, &runtime_paths.instance)?;
    ensure_secure_dir(&paths.config_dir, 0o700)?;
    ensure_secure_dir(&paths.runtime_root, 0o700)?;
    ensure_secure_dir(&paths.generations_dir, 0o700)?;
    if backend == LinuxBackend::SystemdUser {
        ensure_secure_dir(&paths.systemd_dir, 0o700)?;
    }

    let sha = file_sha256(source)?;
    let generation_id = format!("rust-{}", &sha[..16]);
    let generation_dir = paths.generations_dir.join(&generation_id);
    let generation_binary = generation_dir.join("herdr-mcp");
    if generation_binary.exists() {
        let existing = file_sha256(&generation_binary)?;
        if existing != sha {
            return Err(format!(
                "immutable Linux generation {generation_id} has unexpected content"
            ));
        }
    } else {
        ensure_secure_dir(&generation_dir, 0o700)?;
        let temp = generation_dir.join(format!(".herdr-mcp-{}", std::process::id()));
        fs::copy(source, &temp)
            .map_err(|error| format!("cannot stage Linux runtime generation: {error}"))?;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot secure Linux runtime generation: {error}"))?;
        let staged_sha = file_sha256(&temp)?;
        if staged_sha != sha {
            let _ = fs::remove_file(&temp);
            return Err("Linux runtime generation hash changed while copying".to_owned());
        }
        fs::rename(&temp, &generation_binary).map_err(|error| {
            format!("cannot activate immutable Linux runtime generation: {error}")
        })?;
    }

    if !paths.runtime_env.exists() {
        let token = secure_token_hex()?;
        atomic_write(
            &paths.runtime_env,
            format!("HERDR_MCP_TOKEN={token}\n").as_bytes(),
            0o600,
        )?;
    } else {
        read_runtime_token(&paths.runtime_env)?;
    }

    let link_report =
        migration::activate(&paths, &lease, backend, &generation_id, &config, || {
            // Keep an already-owned Native Host binary on the generation that just
            // became current. A machine with no managed host returns skipped and
            // does not create browser manifests. The sync helper resolves the
            // default ~/.config/herdr-mcp runtime; a custom config root keeps
            // service install independent of that path.
            let link_report = crate::user_cli::ensure_link(&paths.home, &paths.current_binary)?;
            if paths.config_dir == paths.home.join(".config").join("herdr-mcp") {
                crate::native_host_install::sync_owned_runtime_from_active()?;
            }
            Ok(link_report)
        })?;

    let service_unit = if backend == LinuxBackend::SystemdUser {
        Some(paths.service_unit.clone())
    } else {
        None
    };
    print_json(&json!({
        "ok": true,
        "action": "service_install",
        "implementation": backend.implementation(),
        "generation": generation_id,
        "runtime_current": paths.current_binary,
        "service_unit": service_unit,
        "user_cli": link_report.path,
        "user_cli_changed": link_report.changed,
        "service_layout": ServiceLayout::SingleHostV1.as_str(),
        "link_reconciled": config.edge_device_id.is_some(),
        "runtime_token_printed": false,
    }))
}

/// Generation id recorded as the rollback target after an install moved
/// `runtime/current` from `previous_current` to `installed`. Reinstalling the
/// same generation keeps the existing rollback target.
fn rollback_generation_after_install(
    previous_current: Option<&Path>,
    installed: &str,
) -> Option<String> {
    let previous = previous_current?.file_name()?.to_str()?;
    (valid_generation_id(previous) && previous != installed).then(|| previous.to_owned())
}

fn valid_generation_id(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with("rust-")
        && value[5..].chars().all(|ch| ch.is_ascii_alphanumeric())
        && value.len() > 5
}

fn read_rollback_generation(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|_| {
        "Linux service rollback has no recorded previous generation; install a generation first"
            .to_owned()
    })?;
    let value = String::from_utf8_lossy(&bytes).trim().to_owned();
    if !valid_generation_id(&value) {
        return Err(format!(
            "Linux rollback record holds an invalid generation id: {value:?}"
        ));
    }
    Ok(value)
}

/// Reactivate the previously installed generation (recorded by the last
/// install) and restart the service and, when enrolled, the Link on it. On
/// failure the generation that was current before the rollback is restored.
fn rollback() -> Result<(), String> {
    let paths = LinuxPaths::discover()?;
    let lease = control_lease(&paths)?;
    let backend = backend_for_control(&paths)?;
    let target = read_rollback_generation(&paths.rollback_file())?;
    if installed_layout(&paths)? == ServiceLayout::SingleHostV1 {
        let runtime = RuntimePaths::discover()?;
        let config = Config::load_for_instance(&runtime.config_file, &runtime.instance)?;
        migration::activate(&paths, &lease, backend, &target, &config, || Ok(()))?;
        return print_json(&status_value()?);
    }
    let target_dir = paths.generations_dir.join(&target);
    if !target_dir.join("herdr-mcp").is_file() {
        return Err(format!(
            "Linux rollback target generation {target} is not installed under runtime/generations"
        ));
    }
    let previous_current = fs::read_link(&paths.current_link).ok();
    let previous_generation = current_generation(&paths);
    if previous_generation.as_deref() == Some(target.as_str()) {
        return Err(format!(
            "Linux rollback target {target} is already runtime/current"
        ));
    }
    let previous_unit = read_optional(&paths.service_unit)?;

    let activate = |paths: &LinuxPaths, generation: &str| -> Result<(), String> {
        match backend {
            LinuxBackend::SystemdUser => {
                atomic_write(
                    &paths.service_unit,
                    service_unit_contents(paths, generation, ServiceLayout::SplitCandidateV1)?
                        .as_bytes(),
                    0o600,
                )?;
                systemctl(&["daemon-reload"])?;
                systemctl(&["restart", SERVICE_UNIT])?;
            }
            LinuxBackend::DetachedProcess => {
                stop_managed_process(&paths.service_process, "service")?;
                start_service_process(paths)?;
            }
        }
        wait_for_health(paths)?;
        reconcile_link_inner(paths)
    };

    switch_current(&paths.current_link, &target_dir)?;
    if let Err(error) = activate(&paths, &target) {
        restore_current(&paths.current_link, previous_current.as_deref());
        restore_optional_file(&paths.service_unit, previous_unit.as_deref(), 0o600);
        let restore_error = previous_generation
            .as_deref()
            .map(|generation| activate(&paths, generation).err())
            .unwrap_or(None);
        return Err(format!(
            "Linux service rollback to {target} failed and runtime/current was restored: {error}; restore_error={}",
            restore_error.as_deref().unwrap_or("none")
        ));
    }
    if let Some(previous) = previous_generation
        .as_deref()
        .filter(|value| valid_generation_id(value))
    {
        let _ = atomic_write(
            &paths.rollback_file(),
            format!("{previous}\n").as_bytes(),
            0o600,
        );
    }
    print_json(&json!({
        "ok": true,
        "action": "service_rollback",
        "implementation": backend.implementation(),
        "generation": target,
        "previous_generation": previous_generation,
    }))
}

fn ensure_enrolled_link_running(paths: &LinuxPaths) -> Result<(), String> {
    let runtime_paths = RuntimePaths::discover()?;
    let config = Config::load(&runtime_paths.config_file)?;
    if config.edge_device_id.is_none() {
        return Ok(());
    }
    let loaded = match backend_for_control(paths)? {
        LinuxBackend::SystemdUser => unit_active(LINK_UNIT),
        LinuxBackend::DetachedProcess => managed_process_active(&paths.link_process, "link"),
    };
    if loaded {
        Ok(())
    } else {
        ensure_link_installed_with_restart(false)
    }
}

fn uninstall() -> Result<(), String> {
    let paths = LinuxPaths::discover()?;
    let _lease = control_lease(&paths)?;
    let backend = backend_for_control(&paths)?;
    match backend {
        LinuxBackend::SystemdUser => {
            let _ = systemctl(&["disable", "--now", LINK_UNIT]);
            let _ = systemctl(&["disable", "--now", SERVICE_UNIT]);
        }
        LinuxBackend::DetachedProcess => {
            stop_managed_process(&paths.link_process, "link")?;
            stop_managed_process(&paths.service_process, "service")?;
        }
    }
    remove_regular_if_exists(&paths.link_unit)?;
    remove_regular_if_exists(&paths.service_unit)?;
    remove_regular_if_exists(&paths.backend_file)?;
    remove_regular_if_exists(&paths.layout_file())?;
    remove_regular_if_exists(&paths.link_process)?;
    remove_regular_if_exists(&paths.service_process)?;
    if backend == LinuxBackend::SystemdUser {
        let _ = systemctl(&["daemon-reload"]);
    }
    let cli_removed = crate::user_cli::remove_link_if_owned(&paths.home, &paths.current_binary)?;
    print_json(&json!({
        "ok": true,
        "action": "service_uninstall",
        "implementation": backend.implementation(),
        "service_unit_removed": true,
        "link_unit_removed": true,
        "user_cli_removed": cli_removed,
        "credentials_preserved": true,
        "runtime_generations_preserved": true,
    }))
}

fn status_value() -> Result<Value, String> {
    if wsl_environment_detected() {
        return Ok(unsupported_wsl_status_value());
    }
    let paths = LinuxPaths::discover()?;
    let backend = backend_for_control(&paths)?;
    let layout = installed_layout(&paths)?;
    let single = layout == ServiceLayout::SingleHostV1;
    let pid = owner_pid(&paths, backend, false)?;
    let external_link_pid = owner_pid(&paths, backend, true)?;
    let generation = current_generation(&paths);
    let host = single
        .then(|| verified_host(&paths, backend, generation.as_deref()?))
        .flatten();
    let journal = crate::migration_journal::probe_doctor_summary(&paths.config_dir);
    let healthy = if single {
        host.is_some()
    } else {
        pid.is_some() && health_once(paths.port)
    };
    Ok(json!({
        "ok": true,
        "implementation": backend.implementation(),
        "label": SERVICE_UNIT,
        "loaded": pid.is_some(),
        "healthy": healthy,
        "generation": generation,
        "service_layout": generation.as_ref().map(|_| layout.as_str()),
        "platform_owner": {"backend": backend.implementation(), "pid": pid, "external_link_pid": external_link_pid},
        "migration_journal": journal,
        "generation_rollback_available": paths.rollback_file().is_file(),
        "split_restore_available": single && crate::migration_journal::executor::latest_linux_cutover(&paths.config_dir).ok().flatten().is_some_and(|journal| journal.from_mode == crate::single_host::HostOwnerMode::SeparateLinuxOwners),
        "authorization": "not_applicable",
        "unit_path": paths.service_unit,
        "runtime_current": paths.current_binary,
        "service_unit": if backend == LinuxBackend::SystemdUser { Some(paths.service_unit) } else { None },
        "link_loaded": external_link_pid.is_some() || host.as_ref().is_some_and(|health| health["single_host"]["subsystems"]["link"]["running"] == true),
        "link_unit": if !single && backend == LinuxBackend::SystemdUser { Some(paths.link_unit) } else { None },
        "service_process": if backend == LinuxBackend::DetachedProcess { Some(paths.service_process) } else { None },
        "link_process": if !single && backend == LinuxBackend::DetachedProcess { Some(paths.link_process) } else { None },
    }))
}

fn extension_ipc_socket(config_dir: &Path) -> PathBuf {
    config_dir.join("extension.sock")
}

fn service_unit_contents(
    paths: &LinuxPaths,
    generation_id: &str,
    layout: ServiceLayout,
) -> Result<String, String> {
    let current = quote(&paths.current_binary)?;
    let (command, marker) = service_shape(layout)?;
    let env_file = systemd_env_value(&paths.runtime_env)?;
    let extension_socket = systemd_env_value(&extension_ipc_socket(&paths.config_dir))?;
    // D11A: no `HERDR_MCP_CONTRACT_PROFILE` / `HERDR_SKILL_NETWORK` pin. The
    // runtime already reports `contract_profile: "current"` and allows the
    // skill network when neither variable is set (`skill.rs`), so writing a
    // manufacturer default into every unit only froze a stale epoch.
    Ok(format!(
        "[Unit]\nDescription=Herdr MCP Runtime\nAfter=network.target\n\n[Service]\nType=simple\nExecStart={current} {command} --port {}\n{marker}EnvironmentFile={env_file}\nEnvironment=\"HOME={}\"\nEnvironment=\"XDG_RUNTIME_DIR=%t\"\nEnvironment=\"HERDR_MCP_HOST=127.0.0.1\"\nEnvironment=\"HERDR_MCP_PORT={}\"\nEnvironment=\"HERDR_MCP_STATE_DIR={}\"\nEnvironment=\"HERDR_MCP_CONFIG_DIR={}\"\nEnvironment=\"HERDR_SOCKET_PATH={}\"\nEnvironment=\"HERDR_EXTENSION_IPC_SOCKET={extension_socket}\"\nEnvironment=\"HERDR_MCP_RUNTIME_GENERATION={}\"\nEnvironment=\"HERDR_MCP_SERVICE_IMPL=rust-systemd-user\"\nEnvironment=\"PATH={}/.local/bin:/usr/local/bin:/usr/bin:/bin\"\nRestart=always\nRestartSec=3\nUMask=0077\n\n[Install]\nWantedBy=default.target\n",
        paths.port,
        systemd_env_value(&paths.home)?,
        paths.port,
        systemd_env_value(&paths.config_dir)?,
        systemd_env_value(&paths.config_dir)?,
        systemd_env_value(&paths.herdr_socket)?,
        generation_id,
        systemd_env_value(&paths.home)?,
    ))
}

fn installed_layout(paths: &LinuxPaths) -> Result<ServiceLayout, String> {
    match migration::read_artifact(&paths.layout_file())? {
        None => Ok(ServiceLayout::SplitCandidateV1),
        Some(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|value| ServiceLayout::parse(value.trim()))
            .filter(|layout| *layout != ServiceLayout::SingleHostAppV1)
            .ok_or_else(|| "invalid Linux service layout marker".into()),
    }
}

fn service_shape(layout: ServiceLayout) -> Result<(&'static str, String), String> {
    match layout {
        ServiceLayout::SplitCandidateV1 => Ok(("candidate", String::new())),
        ServiceLayout::SingleHostV1 => Ok((
            "host run",
            format!(
                "Environment=\"{SERVICE_LAYOUT_ENV_KEY}={}\"\n",
                layout.as_str()
            ),
        )),
        ServiceLayout::SingleHostAppV1 => {
            Err("single_host_app_v1 is unsupported on Linux".to_owned())
        }
    }
}

fn link_unit_contents(paths: &LinuxPaths, generation_id: &str) -> Result<String, String> {
    let current = quote(&paths.current_binary)?;
    Ok(format!(
        "[Unit]\nDescription=Herdr MCP Edge Link\nAfter=network-online.target {SERVICE_UNIT}\nWants=network-online.target\nRequires={SERVICE_UNIT}\n\n[Service]\nType=simple\nExecStart={current} link run\nEnvironment=\"HOME={}\"\nEnvironment=\"HERDR_MCP_CONFIG_DIR={}\"\nEnvironment=\"HERDR_MCP_STATE_DIR={}\"\nEnvironment=\"HERDR_SOCKET_PATH={}\"\nEnvironment=\"HERDR_RUNTIME_GENERATION={}\"\nEnvironment=\"PATH={}/.local/bin:/usr/local/bin:/usr/bin:/bin\"\nRestart=always\nRestartSec=5\nUMask=0077\n\n[Install]\nWantedBy=default.target\n",
        systemd_env_value(&paths.home)?,
        systemd_env_value(&paths.config_dir)?,
        systemd_env_value(&paths.config_dir)?,
        systemd_env_value(&paths.herdr_socket)?,
        generation_id,
        systemd_env_value(&paths.home)?,
    ))
}

fn backend_for_control(paths: &LinuxPaths) -> Result<LinuxBackend, String> {
    if let Some(backend) = read_backend(paths)? {
        return Ok(backend);
    }
    if paths.service_process.exists() {
        return Ok(LinuxBackend::DetachedProcess);
    }
    if paths.service_unit.exists() {
        return Ok(LinuxBackend::SystemdUser);
    }
    Ok(preferred_backend())
}

fn preferred_backend() -> LinuxBackend {
    if systemd_user_available() {
        LinuxBackend::SystemdUser
    } else {
        LinuxBackend::DetachedProcess
    }
}

fn read_backend(paths: &LinuxPaths) -> Result<Option<LinuxBackend>, String> {
    let Some(bytes) = migration::read_artifact(&paths.backend_file)? else {
        return Ok(None);
    };
    let value = std::str::from_utf8(&bytes)
        .map_err(|_| "Linux service backend marker is not UTF-8".to_owned())?
        .trim();
    match value {
        SYSTEMD_BACKEND => Ok(Some(LinuxBackend::SystemdUser)),
        PROCESS_BACKEND => Ok(Some(LinuxBackend::DetachedProcess)),
        _ => Err(format!(
            "unknown Linux service backend marker '{value}' in {}",
            paths.backend_file.display()
        )),
    }
}

fn systemd_user_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn start_service_process(paths: &LinuxPaths) -> Result<(), String> {
    match read_process_record(&paths.service_process, "service")? {
        Some((pid, start_time)) if process_is_same_alive(pid, start_time) => {
            if health_once(paths.port) {
                return Ok(());
            }
            stop_managed_process(&paths.service_process, "service")?;
        }
        Some(_) => {
            remove_regular_if_exists(&paths.service_process)?;
        }
        None => {}
    }
    if health_once(paths.port) {
        return Err(format!(
            "127.0.0.1:{} is already healthy but is not owned by the managed Linux process backend",
            paths.port
        ));
    }

    let token = read_runtime_token(&paths.runtime_env)?;
    let generation = current_generation(paths)
        .ok_or_else(|| "Linux runtime/current is missing before process activation".to_owned())?;
    let layout = installed_layout(paths)?;
    let mut command = service_process_command(paths, &generation, &token, layout)?;
    let mut child = spawn_managed_process(&mut command, &paths.service_process, "service")?;
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        if health_once(paths.port) {
            return Ok(());
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("cannot inspect detached Linux service process: {error}"))?
        {
            let _ = fs::remove_file(&paths.service_process);
            return Err(format!(
                "detached Linux service process exited before health became ready: {status}"
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
    crate::child_process::terminate_and_reap(&mut child);
    let _ = fs::remove_file(&paths.service_process);
    Err(format!(
        "detached Linux service process did not become healthy on 127.0.0.1:{}",
        paths.port
    ))
}

fn start_link_process(paths: &LinuxPaths) -> Result<(), String> {
    match read_process_record(&paths.link_process, "link")? {
        Some((pid, start_time)) if process_is_same_alive(pid, start_time) => return Ok(()),
        Some(_) => remove_regular_if_exists(&paths.link_process)?,
        None => {}
    }
    if !health_once(paths.port) {
        return Err("Linux Link process requires a healthy local herdr-mcp service".to_owned());
    }
    let generation = current_generation(paths)
        .ok_or_else(|| "Linux runtime/current is missing before Link activation".to_owned())?;
    let mut command = link_process_command(paths, &generation);
    let mut child = spawn_managed_process(&mut command, &paths.link_process, "link")?;
    let deadline = Instant::now() + Duration::from_millis(750);
    while Instant::now() < deadline {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("cannot inspect detached Linux Link process: {error}"))?
        {
            let _ = fs::remove_file(&paths.link_process);
            return Err(format!(
                "detached Linux Link process exited during activation: {status}"
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Environment for the detached (no user systemd) service backend.
///
/// Mirrors [`service_unit_contents`]: it deliberately leaves
/// `HERDR_MCP_CONTRACT_PROFILE` and `HERDR_SKILL_NETWORK` unset so the runtime
/// defaults (`current`, network allowed) apply instead of a pinned epoch
/// (D11A), and keeps the runtime token on the command line only.
fn service_process_command(
    paths: &LinuxPaths,
    generation: &str,
    token: &str,
    layout: ServiceLayout,
) -> Result<Command, String> {
    let (command_args, _) = service_shape(layout)?;
    let mut command = Command::new(&paths.current_binary);
    command
        .args(command_args.split_ascii_whitespace())
        .arg("--port")
        .arg(paths.port.to_string())
        .current_dir(&paths.config_dir)
        .env("HOME", &paths.home)
        .env("HERDR_MCP_HOST", "127.0.0.1")
        .env("HERDR_MCP_PORT", paths.port.to_string())
        .env("HERDR_MCP_STATE_DIR", &paths.config_dir)
        .env("HERDR_MCP_CONFIG_DIR", &paths.config_dir)
        .env("HERDR_SOCKET_PATH", &paths.herdr_socket)
        .env(
            "HERDR_EXTENSION_IPC_SOCKET",
            extension_ipc_socket(&paths.config_dir),
        )
        .env("HERDR_MCP_RUNTIME_GENERATION", generation)
        .env("HERDR_MCP_SERVICE_IMPL", PROCESS_BACKEND)
        .env("HERDR_MCP_TOKEN", token)
        .env(
            "PATH",
            format!(
                "{}/.local/bin:/usr/local/bin:/usr/bin:/bin",
                paths.home.to_string_lossy()
            ),
        );
    if layout == ServiceLayout::SingleHostV1 {
        command.env(SERVICE_LAYOUT_ENV_KEY, layout.as_str());
    } else {
        command.env_remove(SERVICE_LAYOUT_ENV_KEY);
    }
    Ok(command)
}

fn link_process_command(paths: &LinuxPaths, generation: &str) -> Command {
    let mut command = Command::new(&paths.current_binary);
    command
        .arg("link")
        .arg("run")
        .current_dir(&paths.config_dir)
        .env("HOME", &paths.home)
        .env("HERDR_MCP_CONFIG_DIR", &paths.config_dir)
        .env("HERDR_MCP_STATE_DIR", &paths.config_dir)
        .env("HERDR_SOCKET_PATH", &paths.herdr_socket)
        .env("HERDR_RUNTIME_GENERATION", generation)
        .env("HERDR_MCP_SERVICE_IMPL", PROCESS_BACKEND)
        .env(
            "PATH",
            format!(
                "{}/.local/bin:/usr/local/bin:/usr/bin:/bin",
                paths.home.to_string_lossy()
            ),
        );
    command
}

fn spawn_managed_process(
    command: &mut Command,
    record_path: &Path,
    kind: &str,
) -> Result<std::process::Child, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot spawn detached Linux {kind} process: {error}"))?;
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_millis(250);
    let start_time = loop {
        match process_start_time(pid) {
            Ok(value) => break value,
            Err(error) => {
                if let Some(status) = child.try_wait().map_err(|wait_error| {
                    format!("cannot inspect detached Linux {kind} process: {wait_error}")
                })? {
                    return Err(format!(
                        "detached Linux {kind} process exited before it could be recorded: {status}; {error}"
                    ));
                }
                if Instant::now() >= deadline {
                    crate::child_process::terminate_and_reap(&mut child);
                    return Err(format!(
                        "cannot identify detached Linux {kind} process {pid}: {error}"
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    };
    if let Err(error) = write_process_record(record_path, kind, pid, start_time) {
        crate::child_process::terminate_and_reap(&mut child);
        return Err(error);
    }
    Ok(child)
}

fn write_process_record(path: &Path, kind: &str, pid: u32, start_time: u64) -> Result<(), String> {
    let bytes = serde_json::to_vec(&json!({
        "schema": 1,
        "kind": kind,
        "pid": pid,
        "start_time": start_time,
    }))
    .map_err(|error| format!("cannot encode Linux {kind} process record: {error}"))?;
    atomic_write(path, &bytes, 0o600)
}

fn read_process_record(path: &Path, expected_kind: &str) -> Result<Option<(u32, u64)>, String> {
    let Some(bytes) = migration::read_artifact(path)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("cannot decode Linux {expected_kind} process record: {error}"))?;
    if value.get("schema").and_then(Value::as_u64) != Some(1)
        || value.get("kind").and_then(Value::as_str) != Some(expected_kind)
    {
        return Err(format!(
            "Linux process record {} has the wrong schema or kind",
            path.display()
        ));
    }
    let pid = value
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 1 && *value <= i32::MAX as u32)
        .ok_or_else(|| format!("Linux process record {} has an invalid pid", path.display()))?;
    let start_time = value
        .get("start_time")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            format!(
                "Linux process record {} is missing start_time",
                path.display()
            )
        })?;
    Ok(Some((pid, start_time)))
}

fn managed_process_active(path: &Path, kind: &str) -> bool {
    read_process_record(path, kind)
        .ok()
        .flatten()
        .is_some_and(|(pid, start_time)| process_is_same_alive(pid, start_time))
}

fn stop_managed_process(path: &Path, kind: &str) -> Result<(), String> {
    let Some((pid, start_time)) = read_process_record(path, kind)? else {
        return Ok(());
    };
    if pid == std::process::id() {
        return remove_regular_if_exists(path);
    }
    if !process_alive_checked(pid, start_time)? {
        remove_regular_if_exists(path)?;
        return Ok(());
    }
    let pgid = -(pid as i32);
    let result = unsafe { libc::kill(pgid, libc::SIGTERM) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(format!(
                "cannot stop managed Linux {kind} process {pid}: {error}"
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !process_alive_checked(pid, start_time)? {
            remove_regular_if_exists(path)?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    let result = unsafe { libc::kill(pgid, libc::SIGKILL) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(format!(
                "cannot force-stop managed Linux {kind} process {pid}: {error}"
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if !process_alive_checked(pid, start_time)? {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if process_alive_checked(pid, start_time)? {
        return Err(format!(
            "managed Linux {kind} process {pid} did not exit after SIGKILL"
        ));
    }
    remove_regular_if_exists(path)
}

fn process_start_time(pid: u32) -> Result<u64, String> {
    process_identity(pid).map(|(_, start_time)| start_time)
}

fn process_is_same_alive(pid: u32, start_time: u64) -> bool {
    process_identity(pid)
        .is_ok_and(|(state, observed_start)| state != 'Z' && observed_start == start_time)
}

fn process_identity(pid: u32) -> Result<(char, u64), String> {
    let path = PathBuf::from(format!("/proc/{pid}/stat"));
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    parse_proc_identity(&text)
}

fn parse_proc_identity(text: &str) -> Result<(char, u64), String> {
    let close = text
        .rfind(')')
        .ok_or_else(|| "Linux /proc stat is missing process-name terminator".to_owned())?;
    let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
    let state = fields
        .first()
        .and_then(|field| field.chars().next())
        .ok_or_else(|| "Linux /proc stat is missing process state".to_owned())?;
    let start_time = fields
        .get(19)
        .ok_or_else(|| "Linux /proc stat is missing start_time".to_owned())?
        .parse::<u64>()
        .map_err(|_| "Linux /proc stat has an invalid start_time".to_owned())?;
    Ok((state, start_time))
}

fn systemd_env_value(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| format!("systemd path is not UTF-8: {}", path.display()))?;
    if raw.contains(['\n', '\r', '\0', '"']) {
        return Err(format!(
            "systemd path contains unsupported characters: {}",
            path.display()
        ));
    }
    Ok(raw.replace('\\', "\\\\"))
}

fn quote(path: &Path) -> Result<String, String> {
    Ok(format!("\"{}\"", systemd_env_value(path)?))
}

fn current_account() -> Result<String, String> {
    if let Ok(user) = env::var("USER")
        && !user.trim().is_empty()
        && !user.chars().any(char::is_control)
    {
        return Ok(user);
    }
    let output = Command::new("id")
        .arg("-un")
        .output()
        .map_err(|error| format!("cannot resolve current Linux account: {error}"))?;
    if !output.status.success() {
        return Err("cannot resolve current Linux account with `id -un`".to_owned());
    }
    let user = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if user.is_empty() || user.chars().any(char::is_control) {
        return Err("current Linux account is invalid".to_owned());
    }
    Ok(user)
}

fn read_runtime_token(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "Linux runtime token file not found or unreadable {}: {error}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("Linux runtime token file must be a regular non-symlink file".to_owned());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            format!(
                "cannot repair Linux runtime token permissions on {}: {error}",
                path.display()
            )
        })?;
    }
    if meta.len() > 8192 {
        return Err("Linux runtime token file is unexpectedly large".to_owned());
    }
    let content = fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read Linux runtime token file {}: {error}",
            path.display()
        )
    })?;
    let token = content
        .lines()
        .find_map(|line| line.strip_prefix("HERDR_MCP_TOKEN="))
        .filter(|value| {
            !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| "Linux runtime token file is missing HERDR_MCP_TOKEN".to_owned())?;
    Ok(token.to_owned())
}

fn wait_for_health(paths: &LinuxPaths) -> Result<(), String> {
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        if health_once(paths.port) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "{SERVICE_UNIT} did not become healthy on 127.0.0.1:{}; recent journal: {}",
        paths.port,
        journal_tail(SERVICE_UNIT)
    ))
}

fn health_once(port: u16) -> bool {
    live_health(port).is_some()
}

fn live_health(port: u16) -> Option<Value> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .ok()?
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .ok()
}

fn verified_host(paths: &LinuxPaths, backend: LinuxBackend, generation: &str) -> Option<Value> {
    let pid = owner_pid(paths, backend, false).ok()??;
    prove_external_link_absent(paths).ok()?;
    let health = live_health(paths.port)?;
    let host = &health["single_host"];
    (health["runtime_generation"] == generation
        && host["pid"] == pid
        && host["mode"] == "single_host"
        && host["subsystems"]["mcp"]["state"] == "ready")
        .then_some(health)
}

fn wait_for_host(
    paths: &LinuxPaths,
    backend: LinuxBackend,
    generation: &str,
    link_required: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        if let Some(health) = verified_host(paths, backend, generation) {
            let link = &health["single_host"]["subsystems"]["link"];
            if !link_required || link["state"] == "ready" {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "Linux host {generation} did not prove owned MCP{} readiness",
        if link_required { " and Link" } else { "" }
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn external_link_absent() -> Result<(), String> {
    let paths = LinuxPaths::discover()?;
    let backend = backend_for_control(&paths)?;
    if installed_layout(&paths)? != ServiceLayout::SingleHostV1
        || owner_pid(&paths, backend, false)? != Some(std::process::id())
    {
        return Err("Linux Link requires the recorded single-host service owner".into());
    }
    prove_external_link_absent(&paths)
}

fn prove_external_link_absent(paths: &LinuxPaths) -> Result<(), String> {
    let backend = backend_for_control(paths)?;
    if process_record_owner(&paths.link_process, "link")?.is_some()
        || (backend == LinuxBackend::SystemdUser && unit_owner(paths, true)? != (None, false))
        || (backend == LinuxBackend::DetachedProcess
            && migration::read_artifact(&paths.link_unit)?.is_some())
    {
        return Err("external Linux Link ownership has not been cleared".into());
    }
    Ok(())
}

fn owner_pid(paths: &LinuxPaths, backend: LinuxBackend, link: bool) -> Result<Option<u32>, String> {
    match backend {
        LinuxBackend::SystemdUser => Ok(unit_owner(paths, link)?.0),
        LinuxBackend::DetachedProcess => {
            let (path, kind) = if link {
                (&paths.link_process, "link")
            } else {
                (&paths.service_process, "service")
            };
            Ok(process_record_owner(path, kind)?.map(|(pid, _)| pid))
        }
    }
}

fn process_record_owner(path: &Path, kind: &str) -> Result<Option<(u32, u64)>, String> {
    let Some((pid, start)) = read_process_record(path, kind)? else {
        return Ok(None);
    };
    Ok(process_alive_checked(pid, start)?.then_some((pid, start)))
}

fn process_alive_checked(pid: u32, start: u64) -> Result<bool, String> {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => parse_proc_identity(&text)
            .map(|(state, time)| !matches!(state, 'Z' | 'X') && time == start),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot prove Linux process {pid} exited: {error}")),
    }
}

fn unit_owner(paths: &LinuxPaths, link: bool) -> Result<(Option<u32>, bool), String> {
    let (unit, path) = if link {
        (LINK_UNIT, &paths.link_unit)
    } else {
        (SERVICE_UNIT, &paths.service_unit)
    };
    let output = systemctl_output(&[
        "show",
        "-p",
        "LoadState,ActiveState,MainPID,UnitFileState,FragmentPath,DropInPaths",
        unit,
    ])?;
    let properties = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect::<std::collections::HashMap<_, _>>();
    let state = properties.get("ActiveState").copied();
    let pid = properties
        .get("MainPID")
        .and_then(|value| value.parse::<u32>().ok());
    match (properties.get("LoadState").copied(), state, pid) {
        (Some("not-found"), Some("inactive" | "failed"), Some(0)) => Ok((None, false)),
        (Some("loaded"), Some("active" | "inactive" | "failed"), Some(pid))
            if properties
                .get("FragmentPath")
                .is_some_and(|value| Path::new(value) == path)
                && properties
                    .get("DropInPaths")
                    .is_none_or(|value| value.is_empty())
                && (state == Some("active")) == (pid > 1) =>
        {
            let enabled = match properties.get("UnitFileState").copied() {
                Some("enabled") => true,
                Some("disabled") => false,
                _ => return Err(format!("unsupported enablement state for {unit}")),
            };
            Ok(((pid > 1).then_some(pid), enabled))
        }
        _ => Err(format!(
            "cannot verify owned systemd unit {unit}: {state:?}"
        )),
    }
}

fn stop_owner(paths: &LinuxPaths, backend: LinuxBackend, link: bool) -> Result<(), String> {
    let (unit, record, kind) = if link {
        (LINK_UNIT, &paths.link_process, "link")
    } else {
        (SERVICE_UNIT, &paths.service_process, "service")
    };
    match backend {
        LinuxBackend::SystemdUser => {
            let pid = match owner_pid(paths, backend, link) {
                Ok(pid) => pid
                    .map(|pid| process_start_time(pid).map(|start| (pid, start)))
                    .transpose()?,
                Err(error)
                    if error.contains("Some(\"activating\")")
                        || error.contains("Some(\"deactivating\")") =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            if migration::read_artifact(if link {
                &paths.link_unit
            } else {
                &paths.service_unit
            })?
            .is_some()
                || pid.is_some()
            {
                systemctl(&["stop", unit])?;
            }
            if let Some((pid, start)) = pid
                && process_alive_checked(pid, start)?
            {
                return Err(format!("systemd did not stop {unit} PID {pid}"));
            }
            if owner_pid(paths, backend, link)?.is_some() {
                return Err(format!("systemd still reports an owner for {unit}"));
            }
            Ok(())
        }
        LinuxBackend::DetachedProcess => stop_managed_process(record, kind),
    }
}

fn start_owner(paths: &LinuxPaths, backend: LinuxBackend, link: bool) -> Result<(), String> {
    match (backend, link) {
        (LinuxBackend::SystemdUser, _) => {
            systemctl(&["start", if link { LINK_UNIT } else { SERVICE_UNIT }])
        }
        (LinuxBackend::DetachedProcess, false) => start_service_process(paths),
        (LinuxBackend::DetachedProcess, true) => start_link_process(paths),
    }
}

fn wait_for_unit_active(unit: &str, budget: Duration) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if unit_active(unit) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("systemd user unit {unit} did not become active"))
}

fn unit_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .status()
        .is_ok_and(|status| status.success())
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    systemctl_output(args).map(|_| ())
}

fn systemctl_output(args: &[&str]) -> Result<String, String> {
    let output = crate::child_process::run_bounded_output(
        Command::new("systemctl").arg("--user").args(args),
        Duration::from_secs(20),
        16 * 1024,
    )
    .map_err(|error| format!("cannot execute `systemctl --user`: {error}"))?
    .filter(|output| !output.truncated)
    .ok_or("systemctl user query timed out or exceeded its output limit")?;
    if output.status.success() {
        return String::from_utf8(output.stdout).map_err(|_| "invalid systemctl output".into());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(format!(
        "`systemctl --user {}` failed: {}. A Debian user systemd manager is required; run from a normal login/SSH session for this user (no root required)",
        args.join(" "),
        if stderr.is_empty() {
            "unknown systemd error"
        } else {
            &stderr
        }
    ))
}

fn journal_tail(unit: &str) -> String {
    Command::new("journalctl")
        .args(["--user", "-u", unit, "-n", "8", "--no-pager", "-o", "cat"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).replace('\n', " | "))
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "unavailable".to_owned())
}

fn switch_current(link: &Path, target: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(link)
        && !meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to replace non-symlink runtime/current at {}",
            link.display()
        ));
    }
    let parent = link
        .parent()
        .ok_or_else(|| "runtime/current has no parent".to_owned())?;
    let target = normalize_owned_current_target(parent, target)?;
    let temp = parent.join(format!(".current-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    symlink(&target, &temp)
        .map_err(|error| format!("cannot stage Linux runtime/current symlink: {error}"))?;
    fs::rename(&temp, link).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot switch Linux runtime/current: {error}")
    })
}

fn normalize_owned_current_target(runtime_root: &Path, target: &Path) -> Result<PathBuf, String> {
    let relative = if target.is_absolute() {
        target.strip_prefix(runtime_root).map_err(|_| {
            format!(
                "runtime/current target must stay inside managed runtime root {}: got {}",
                runtime_root.display(),
                target.display()
            )
        })?
    } else {
        target
    };

    let mut components = relative.components();
    let valid = matches!(
        components.next(),
        Some(Component::Normal(value)) if value == "generations"
    ) && matches!(
        components.next(),
        Some(Component::Normal(value)) if value.to_string_lossy().starts_with("rust-")
    ) && components.next().is_none();
    if !valid {
        return Err(format!(
            "runtime/current target must be generations/rust-*: got {}",
            target.display()
        ));
    }
    Ok(relative.to_path_buf())
}

fn restore_current(link: &Path, target: Option<&Path>) {
    match target {
        Some(target) => {
            let _ = switch_current(link, target);
        }
        None => {
            let _ = fs::remove_file(link);
        }
    }
}

fn current_generation(paths: &LinuxPaths) -> Option<String> {
    fs::read_link(&paths.current_link).ok().and_then(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    })
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    let mut file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("cannot hash {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hash.update(&buf[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn secure_token_hex() -> Result<String, String> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| format!("cannot read secure random token: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn ensure_secure_dir(path: &Path, mode: u32) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} must be a real directory", path.display()));
    }
    if meta.permissions().mode() & 0o777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|error| format!("cannot set mode on {}: {error}", path.display()))?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(format!(
            "refusing to replace non-regular file {}",
            path.display()
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let temp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(mode);
    let mut file = options
        .open(&temp)
        .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot persist {}: {error}", temp.display()));
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot replace {}: {error}", path.display())
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|error| format!("cannot secure {}: {error}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

fn restore_optional_file(path: &Path, bytes: Option<&[u8]>, mode: u32) {
    match bytes {
        Some(bytes) => {
            let _ = atomic_write(path, bytes, mode);
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

fn remove_regular_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(format!(
            "refusing to remove non-regular file {}",
            path.display()
        )),
        Ok(_) => fs::remove_file(path)
            .map_err(|error| format!("cannot remove {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn print_json(value: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| format!("cannot encode Linux service result: {error}"))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_detection_uses_explicit_environment_or_kernel_identity() {
        assert!(detect_wsl_environment(
            Some("Ubuntu"),
            None,
            Some("6.8.0-generic")
        ));
        assert!(detect_wsl_environment(
            None,
            Some("/run/WSL/1_interop"),
            Some("6.8.0-generic")
        ));
        assert!(detect_wsl_environment(
            None,
            None,
            Some("5.15.153.1-microsoft-standard-WSL2")
        ));
        assert!(!detect_wsl_environment(
            None,
            None,
            Some("6.8.0-79-generic")
        ));
        assert!(!detect_wsl_environment(
            Some("   "),
            Some(""),
            Some("6.8.0-79-generic")
        ));
    }

    #[test]
    fn unsupported_wsl_status_is_explicit_and_fail_closed() {
        let status = unsupported_wsl_status_value();
        assert_eq!(status.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(
            status.get("supported").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            status.get("implementation").and_then(Value::as_str),
            Some(WSL_UNSUPPORTED_IMPLEMENTATION)
        );
        assert!(unsupported_wsl_error("service install").contains("unsupported_platform_wsl"));
        let error = ensure_supported_linux_workstation_for("service install", true).unwrap_err();
        assert!(error.contains("unsupported_platform_wsl"));
        assert!(ensure_supported_linux_workstation_for("service install", false).is_ok());
    }

    #[test]
    fn rollback_target_is_the_generation_an_install_replaced() {
        assert_eq!(
            rollback_generation_after_install(
                Some(Path::new("generations/rust-8713b17527d5e775")),
                "rust-c41db1ee44021861"
            ),
            Some("rust-8713b17527d5e775".to_owned())
        );
        assert_eq!(
            rollback_generation_after_install(
                Some(Path::new("generations/rust-c41db1ee44021861")),
                "rust-c41db1ee44021861"
            ),
            None
        );
        assert_eq!(
            rollback_generation_after_install(None, "rust-c41db1ee44021861"),
            None
        );
        assert_eq!(
            rollback_generation_after_install(Some(Path::new("generations/../etc")), "rust-a"),
            None
        );
    }

    #[test]
    fn rollback_record_is_validated_before_use() {
        let dir = std::env::temp_dir().join(format!("herdr-linux-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let record = dir.join("linux-rollback-generation");
        assert!(
            read_rollback_generation(&record)
                .unwrap_err()
                .contains("no recorded previous")
        );
        fs::write(&record, "rust-8713b17527d5e775\n").unwrap();
        assert_eq!(
            read_rollback_generation(&record).unwrap(),
            "rust-8713b17527d5e775"
        );
        for invalid in ["../../bin", "rust-", "rust-abc/def", "node-123"] {
            fs::write(&record, invalid).unwrap();
            assert!(read_rollback_generation(&record).is_err(), "{invalid}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn systemd_units_never_inline_runtime_or_device_secrets() {
        let home = PathBuf::from("/home/tester");
        let paths = LinuxPaths {
            home: home.clone(),
            config_dir: home.join(".config/herdr-mcp"),
            runtime_root: home.join(".config/herdr-mcp/runtime"),
            generations_dir: home.join(".config/herdr-mcp/runtime/generations"),
            current_link: home.join(".config/herdr-mcp/runtime/current"),
            current_binary: home.join(".config/herdr-mcp/runtime/current/herdr-mcp"),
            runtime_env: home.join(".config/herdr-mcp/runtime.env"),
            backend_file: home.join(".config/herdr-mcp/runtime/linux-service-backend"),
            service_process: home.join(".config/herdr-mcp/runtime/service-process.json"),
            link_process: home.join(".config/herdr-mcp/runtime/link-process.json"),
            systemd_dir: home.join(".config/systemd/user"),
            service_unit: home.join(".config/systemd/user/herdr-mcp.service"),
            link_unit: home.join(".config/systemd/user/herdr-mcp-link.service"),
            port: 8772,
            herdr_socket: home.join(".config/herdr/herdr.sock"),
        };
        let server =
            service_unit_contents(&paths, "rust-deadbeef", ServiceLayout::SingleHostV1).unwrap();
        let link = link_unit_contents(&paths, "rust-deadbeef").unwrap();
        assert!(server.contains("EnvironmentFile=/home/tester/.config/herdr-mcp/runtime.env"));
        assert!(server.contains("Environment=\"XDG_RUNTIME_DIR=%t\""));
        assert!(server.contains(
            "Environment=\"HERDR_EXTENSION_IPC_SOCKET=/home/tester/.config/herdr-mcp/extension.sock\""
        ));
        assert!(!server.contains("WorkingDirectory="));
        assert!(!link.contains("WorkingDirectory="));
        assert!(!server.contains("HERDR_MCP_TOKEN="));
        assert!(!link.contains("devsec_"));
        assert!(link.contains(" link run"));
        assert!(link.contains("Environment=\"HERDR_RUNTIME_GENERATION=rust-deadbeef\""));
        assert!(server.contains(" host run --port 8772"));
        assert!(server.contains("HERDR_MCP_SERVICE_LAYOUT=single_host_v1"));
    }

    #[test]
    fn managed_service_environment_leaves_contract_profile_and_skill_network_unset() {
        // D11A: neither the systemd unit nor the detached process backend pins
        // `HERDR_MCP_CONTRACT_PROFILE=epoch2` / `HERDR_SKILL_NETWORK=1`.
        let paths = test_linux_paths();
        let unit =
            service_unit_contents(&paths, "rust-deadbeef", ServiceLayout::SingleHostV1).unwrap();
        assert!(!unit.contains("HERDR_MCP_CONTRACT_PROFILE"), "{unit}");
        assert!(!unit.contains("HERDR_SKILL_NETWORK"), "{unit}");

        let command = service_process_command(
            &paths,
            "rust-deadbeef",
            "token-value",
            ServiceLayout::SingleHostV1,
        )
        .unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["host", "run", "--port", "8772"]
        );
        let keys: Vec<String> = command
            .get_envs()
            .filter_map(|(key, _)| key.to_str().map(str::to_owned))
            .collect();
        assert!(!keys.iter().any(|key| key == "HERDR_MCP_CONTRACT_PROFILE"));
        assert!(!keys.iter().any(|key| key == "HERDR_SKILL_NETWORK"));
        assert!(keys.iter().any(|key| key == "HERDR_MCP_RUNTIME_GENERATION"));
    }

    #[test]
    fn detached_link_command_overrides_inherited_runtime_generation() {
        let home = PathBuf::from("/home/tester");
        let paths = LinuxPaths {
            home: home.clone(),
            config_dir: home.join(".config/herdr-mcp"),
            runtime_root: home.join(".config/herdr-mcp/runtime"),
            generations_dir: home.join(".config/herdr-mcp/runtime/generations"),
            current_link: home.join(".config/herdr-mcp/runtime/current"),
            current_binary: home.join(".config/herdr-mcp/runtime/current/herdr-mcp"),
            runtime_env: home.join(".config/herdr-mcp/runtime.env"),
            backend_file: home.join(".config/herdr-mcp/runtime/linux-service-backend"),
            service_process: home.join(".config/herdr-mcp/runtime/service-process.json"),
            link_process: home.join(".config/herdr-mcp/runtime/link-process.json"),
            systemd_dir: home.join(".config/systemd/user"),
            service_unit: home.join(".config/systemd/user/herdr-mcp.service"),
            link_unit: home.join(".config/systemd/user/herdr-mcp-link.service"),
            port: 8772,
            herdr_socket: home.join(".config/herdr/herdr.sock"),
        };
        let command = link_process_command(&paths, "rust-current123");
        let generation = command
            .get_envs()
            .find(|(key, _)| *key == "HERDR_RUNTIME_GENERATION")
            .and_then(|(_, value)| value)
            .and_then(|value| value.to_str());
        assert_eq!(generation, Some("rust-current123"));
    }

    #[test]
    fn systemd_path_rejects_newline_and_quote() {
        assert!(systemd_env_value(Path::new("/home/good/.config")).is_ok());
        assert!(systemd_env_value(Path::new("/home/bad\npath")).is_err());
        assert!(systemd_env_value(Path::new("/home/\"bad\"")).is_err());
    }

    #[test]
    fn proc_stat_parser_uses_start_time_field_after_parenthesized_name() {
        let stat = "123 (herdr mcp) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 20";
        assert_eq!(parse_proc_identity(stat).unwrap(), ('S', 424242));
    }

    #[test]
    fn explicit_link_install_requires_enrollment() {
        let mut config = Config::default();
        assert!(require_link_enrollment(&config).is_err());
        config.edge_device_id = Some("dev_01M1XYJHD1EGGTN1M11R14ZAYF".to_owned());
        assert!(require_link_enrollment(&config).is_ok());
    }

    fn test_linux_paths() -> LinuxPaths {
        let home = PathBuf::from("/home/tester");
        LinuxPaths {
            home: home.clone(),
            config_dir: home.join(".config/herdr-mcp"),
            runtime_root: home.join(".config/herdr-mcp/runtime"),
            generations_dir: home.join(".config/herdr-mcp/runtime/generations"),
            current_link: home.join(".config/herdr-mcp/runtime/current"),
            current_binary: home.join(".config/herdr-mcp/runtime/current/herdr-mcp"),
            runtime_env: home.join(".config/herdr-mcp/runtime.env"),
            backend_file: home.join(".config/herdr-mcp/runtime/linux-service-backend"),
            service_process: home.join(".config/herdr-mcp/runtime/service-process.json"),
            link_process: home.join(".config/herdr-mcp/runtime/link-process.json"),
            systemd_dir: home.join(".config/systemd/user"),
            service_unit: home.join(".config/systemd/user/herdr-mcp.service"),
            link_unit: home.join(".config/systemd/user/herdr-mcp-link.service"),
            port: 8772,
            herdr_socket: home.join(".config/herdr/herdr.sock"),
        }
    }

    #[test]
    fn linux_link_status_uses_native_linux_ownership_not_launchd_cutover_gates() {
        let transport = crate::link::TransportEvidence {
            mcp_origin: "custom-domain".to_owned(),
            link_upstream: "example.workers.dev".to_owned(),
            live_transport: "unknown".to_owned(),
            configured_preferred_transport: "direct".to_owned(),
            proxy_source: "none".to_owned(),
            relay: "unknown".to_owned(),
            relay_policy: crate::link::RELAY_POLICY_SLUG.to_owned(),
            relay_selection: "stable-weighted-per-device".to_owned(),
            pool_source: "embedded".to_owned(),
            failover_ready: false,
            candidate_count: 1,
        };
        let status = linux_link_status_from_evidence(
            LinuxBackend::SystemdUser,
            true,
            true,
            Some("rust-deadbeef".to_owned()),
            Some("rust-deadbeef".to_owned()),
            transport,
            &test_linux_paths(),
        );

        assert_eq!(
            status.get("platform").and_then(Value::as_str),
            Some("linux")
        );
        assert_eq!(
            status.get("production_owner").and_then(Value::as_str),
            Some("rust")
        );
        assert_eq!(
            status.get("operational_ready").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            status.get("cutover_applicable").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            status.get("cutover_sealed").and_then(Value::as_bool),
            Some(false)
        );
        let gates = status.get("gates").and_then(Value::as_array).unwrap();
        assert!(gates.iter().all(|gate| {
            !gate
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("launchd")
        }));
    }

    #[test]
    fn linux_link_status_fails_readiness_when_runtime_generation_is_stale() {
        let status = linux_link_status_from_evidence(
            LinuxBackend::DetachedProcess,
            true,
            true,
            Some("rust-new".to_owned()),
            Some("rust-old".to_owned()),
            crate::link::collect_transport_evidence(None, None),
            &test_linux_paths(),
        );

        assert_eq!(
            status.get("production_owner").and_then(Value::as_str),
            Some("rust")
        );
        assert_eq!(
            status.get("operational_ready").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            status
                .pointer("/production_runtime_alignment/runtime_control_active_matches_current")
                .and_then(Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn current_target_normalizes_owned_absolute_generation_to_relative_layout() {
        let runtime_root = Path::new("/home/tester/.config/herdr-mcp/runtime");
        let absolute = runtime_root.join("generations/rust-0123456789abcdef");
        assert_eq!(
            normalize_owned_current_target(runtime_root, &absolute).unwrap(),
            PathBuf::from("generations/rust-0123456789abcdef")
        );
        assert_eq!(
            normalize_owned_current_target(
                runtime_root,
                Path::new("generations/rust-fedcba9876543210")
            )
            .unwrap(),
            PathBuf::from("generations/rust-fedcba9876543210")
        );
        assert!(
            normalize_owned_current_target(
                runtime_root,
                Path::new("/tmp/generations/rust-0123456789abcdef")
            )
            .is_err()
        );
        assert!(
            normalize_owned_current_target(runtime_root, Path::new("generations/not-rust"))
                .is_err()
        );
    }

    #[test]
    fn runtime_token_permissions_are_repaired_before_read() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "herdr-runtime-token-mode-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runtime.env");
        fs::write(&path, b"HERDR_MCP_TOKEN=test-token\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(read_runtime_token(&path).unwrap(), "test-token");
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detached_process_record_tracks_and_stops_exact_process_group() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "herdr-linux-process-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let record = dir.join("process.json");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let mut child = spawn_managed_process(&mut command, &record, "test").unwrap();
        assert!(managed_process_active(&record, "test"));
        stop_managed_process(&record, "test").unwrap();
        let _ = child.wait();
        assert!(!record.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cgroup_parser_detects_only_managed_service_or_link_units() {
        assert!(cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/user@0.service/app.slice/herdr-mcp.service\n"
        ));
        assert!(cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/user@0.service/app.slice/herdr-mcp.service/worker\n"
        ));
        assert!(cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/user@0.service/app.slice/herdr-mcp-link.service\n"
        ));
        assert!(cgroup_membership_contains_managed_service(
            "1:name=systemd:/user.slice/user-0.slice/user@0.service/app.slice/herdr-mcp.service\n"
        ));

        assert!(!cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/session-58.scope\n"
        ));
        assert!(!cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/user@0.service/app.slice/run-r1234.scope\n"
        ));
        assert!(!cgroup_membership_contains_managed_service(
            "0::/user.slice/user-0.slice/user@0.service/app.slice/herdr-mcp.service-other\n"
        ));
    }

    #[test]
    fn cgroup_escape_requires_service_cgroup_and_refuses_recursion() {
        assert!(!escape_managed_service_cgroup_for("service install", false, false).unwrap());
        assert!(!escape_managed_service_cgroup_for("service install", false, true).unwrap());
        assert!(escape_managed_service_cgroup_for("service install", true, false).unwrap());
        let err = escape_managed_service_cgroup_for("service install", true, true).unwrap_err();
        assert!(
            err.contains("refusing recursive systemd cgroup escape"),
            "{err}"
        );
    }

    #[test]
    fn systemd_run_scope_command_sets_escape_marker_and_scope_flags() {
        let command = build_systemd_run_scope_command(
            Path::new("/usr/local/bin/herdr-mcp"),
            &[
                std::ffi::OsString::from("service"),
                std::ffi::OsString::from("install"),
            ],
            "Herdr MCP detached service operation",
        );
        assert_eq!(command.get_program(), "systemd-run");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--description=Herdr MCP detached service operation",
                "--",
                "/usr/local/bin/herdr-mcp",
                "service",
                "install",
            ]
        );
        let escaped = command
            .get_envs()
            .find(|(key, _)| *key == CGROUP_ESCAPED_ENV)
            .and_then(|(_, val)| val)
            .and_then(|val| val.to_str());
        assert_eq!(escaped, Some("1"));
    }

    #[test]
    fn guardian_pipe_eof_unblocks_promptly_when_writer_closes() {
        let mut fds = [0_i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_file = unsafe { File::from_raw_fd(fds[0]) };
        let write_file = unsafe { File::from_raw_fd(fds[1]) };
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            drop(write_file);
        });
        let started = Instant::now();
        wait_for_pipe_eof(read_file.as_raw_fd()).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        handle.join().unwrap();
    }

    #[test]
    fn spawn_guardian_with_pipe_keeps_child_waiting_until_disarm_eof() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "herdr-linux-guardian-pipe-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("eof.marker");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "cat <&3 >/dev/null; printf eof > \"$MARKER\""])
            .env("MARKER", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let handle = spawn_guardian_with_pipe(&mut command).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(
            !marker.exists(),
            "guardian child must remain blocked while parent pipe write-end is open"
        );
        handle.disarm_and_reap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "eof");
        let _ = fs::remove_dir_all(&dir);
    }
}
