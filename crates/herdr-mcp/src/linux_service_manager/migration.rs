use super::*;
use crate::migration_journal::{self, ResumeOutcome, executor};
use crate::service_manager::{atomic_write_fsynced, sync_dir};
use crate::single_host::{HostOwnerMode, MigrationJournal, MigrationStepKind};
use crate::tcc_auth::unix_now_ms;
use serde::{Deserialize, Serialize};

const CONTROL_FILES: [&str; 4] = [
    "runtime-control.json",
    "runtime-status.json",
    "runtime-control-prod.json",
    "runtime-status-prod.json",
];
const MAX_ARTIFACT_BYTES: u64 = 256 * 1024;

#[derive(Serialize, Deserialize)]
struct Snapshot {
    current: Option<PathBuf>,
    generation_sha256: Option<String>,
    service_active: bool,
    link_active: bool,
    service_enabled: bool,
    link_enabled: bool,
    enrolled_device: Option<String>,
    files: Vec<Option<String>>,
}

fn artifact_paths(paths: &LinuxPaths) -> Vec<PathBuf> {
    [
        paths.backend_file.clone(),
        paths.layout_file(),
        paths.rollback_file(),
        paths.service_unit.clone(),
        paths.link_unit.clone(),
        paths.service_process.clone(),
        paths.link_process.clone(),
    ]
    .into_iter()
    .chain(CONTROL_FILES.map(|name| paths.config_dir.join(name)))
    .collect()
}

pub(super) fn read_artifact(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if !metadata.is_file() || metadata.len() > MAX_ARTIFACT_BYTES {
        return Err(format!("invalid Linux service artifact {}", path.display()));
    }
    read_optional(path)
}

impl Snapshot {
    fn capture_with(
        paths: &LinuxPaths,
        backend: LinuxBackend,
        enrolled_device: Option<String>,
        ops: &dyn LinuxServiceOps,
    ) -> Result<Self, String> {
        let current = match fs::read_link(&paths.current_link) {
            Ok(target) => Some(normalize_owned_current_target(
                &paths.runtime_root,
                &target,
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("cannot inspect Linux runtime/current: {error}")),
        };
        let generation_sha256 = current
            .as_ref()
            .map(|target| file_sha256(&paths.runtime_root.join(target).join("herdr-mcp")))
            .transpose()?;
        let files = artifact_paths(paths)
            .iter()
            .map(|path| {
                read_artifact(path)?
                    .map(|bytes| {
                        String::from_utf8(bytes)
                            .map_err(|_| format!("invalid UTF-8 in {}", path.display()))
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (service, link) = match backend {
            LinuxBackend::SystemdUser => {
                if files[5].is_some() || files[6].is_some() {
                    return Err("Linux systemd install has detached process records".into());
                }
                let binary = quote(&paths.current_binary)?;
                for (index, expected) in [
                    (
                        3,
                        format!(
                            "ExecStart={binary} {} --port {}",
                            service_shape(installed_layout(paths)?)?.0,
                            paths.port
                        ),
                    ),
                    (4, format!("ExecStart={binary} link run")),
                ] {
                    if let Some(unit) = &files[index]
                        && !unit
                            .lines()
                            .filter(|line| line.starts_with("ExecStart="))
                            .eq([expected.as_str()])
                    {
                        return Err(
                            "Linux service unit does not have the expected managed command".into(),
                        );
                    }
                }
                (ops.unit_owner(paths, false)?, ops.unit_owner(paths, true)?)
            }
            LinuxBackend::DetachedProcess => {
                if files[3].is_some() || files[4].is_some() {
                    return Err("Linux detached install has systemd unit files".into());
                }
                (
                    (ops.owner_pid(paths, backend, false)?, false),
                    (ops.owner_pid(paths, backend, true)?, false),
                )
            }
        };
        if current.is_none()
            && (service.0.is_some() || link.0.is_some() || files[..7].iter().any(Option::is_some))
        {
            return Err("Linux service artifacts exist without an installed generation".into());
        }
        Ok(Self {
            current,
            generation_sha256,
            service_active: service.0.is_some(),
            link_active: link.0.is_some(),
            service_enabled: service.1,
            link_enabled: link.1,
            enrolled_device,
            files,
        })
    }

    fn generation(&self) -> Option<&str> {
        self.current.as_ref()?.file_name()?.to_str()
    }

    fn restore_with(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
        ops: &dyn LinuxServiceOps,
        verify: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if self.files.len() != artifact_paths(paths).len() {
            return Err("invalid Linux migration backup artifact count".into());
        }
        if let Some(target) = &self.current {
            let target = normalize_owned_current_target(&paths.runtime_root, target)?;
            if Some(file_sha256(
                &paths.runtime_root.join(target).join("herdr-mcp"),
            )?) != self.generation_sha256
            {
                return Err(
                    "Linux recovery generation content no longer matches the backup".into(),
                );
            }
        }
        ops.stop_owner(paths, backend, true)?;
        ops.stop_owner(paths, backend, false)?;
        if backend == LinuxBackend::SystemdUser {
            for (link, unit, path) in [
                (true, LINK_UNIT, &paths.link_unit),
                (false, SERVICE_UNIT, &paths.service_unit),
            ] {
                if read_artifact(path)?.is_some() && ops.unit_owner(paths, link)?.1 {
                    ops.systemctl(&["disable", unit])?;
                }
            }
        }
        for (index, (path, contents)) in artifact_paths(paths).iter().zip(&self.files).enumerate() {
            if matches!(index, 5 | 6) {
                remove_regular_if_exists(path)?;
            } else if let Some(contents) = contents {
                atomic_write_fsynced(path, contents.as_bytes(), 0o600)?;
            } else {
                remove_regular_if_exists(path)?;
            }
        }
        if let Some(target) = &self.current {
            switch_current(&paths.current_link, target)?;
        } else if fs::symlink_metadata(&paths.current_link)
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            fs::remove_file(&paths.current_link).map_err(|error| error.to_string())?;
        }
        sync_dir(&paths.runtime_root)?;
        if backend == LinuxBackend::SystemdUser {
            ops.systemctl(&["daemon-reload"])?;
            if self.service_enabled {
                ops.systemctl(&["enable", SERVICE_UNIT])?;
            }
            if self.link_enabled {
                ops.systemctl(&["enable", LINK_UNIT])?;
            }
        }
        if self.service_active {
            ops.start_owner(paths, backend, false)?;
            ops.wait_for_health(paths)?;
        }
        if self.link_active {
            ops.start_owner(paths, backend, true)?;
            if backend == LinuxBackend::SystemdUser {
                ops.wait_for_unit_active(LINK_UNIT, HEALTH_BUDGET)?;
            }
        }
        verify()
    }
}

fn checkpoint(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    id: &str,
    step: MigrationStepKind,
    detail: &str,
) -> Result<(), String> {
    executor::begin_step(&paths.config_dir, lease, id, step, None, unix_now_ms())?;
    executor::complete_step(
        &paths.config_dir,
        lease,
        id,
        step,
        Some(detail.into()),
        unix_now_ms(),
    )?;
    Ok(())
}

fn backup(paths: &LinuxPaths, journal: &MigrationJournal) -> Result<Snapshot, String> {
    let bytes = read_artifact(&migration_journal::linux_backup_path(
        &paths.config_dir,
        &journal.migration_id,
    ))?
    .ok_or("Linux migration backup is missing")?;
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).map_err(|_| "invalid Linux migration backup")?;
    let checkpoint = journal
        .steps
        .iter()
        .find(|step| step.step == MigrationStepKind::Inventory)
        .and_then(|step| step.detail.as_deref());
    if snapshot.generation() != Some(&journal.rollback.previous_generation)
        || checkpoint != Some(format!("sha256:{:x}", Sha256::digest(&bytes)).as_str())
    {
        return Err("Linux migration backup identity does not match the journal".into());
    }
    Ok(snapshot)
}

fn abort_with(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    journal: &MigrationJournal,
    ops: &dyn LinuxServiceOps,
) -> Result<(), String> {
    let id = &journal.migration_id;
    if journal
        .steps
        .iter()
        .any(|step| step.step == MigrationStepKind::CutoverServices && step.started_at_ms.is_some())
    {
        let snapshot = backup(paths, journal)?;
        let backend = backend_for_control(paths)?;
        executor::linux_abort_state(lease, id, false)?;
        snapshot.restore_with(paths, backend, ops, || Ok(()))?;
    }
    executor::linux_abort_state(lease, id, true)
}

pub(super) fn recover_interrupted(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
) -> Result<(), String> {
    recover_interrupted_with(paths, lease, &RealLinuxServiceOps)
}

pub(super) fn recover_interrupted_with(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    ops: &dyn LinuxServiceOps,
) -> Result<(), String> {
    let state = migration_journal::inspect_resume_state(&paths.config_dir);
    if matches!(
        state.outcome,
        ResumeOutcome::None | ResumeOutcome::RolledBack | ResumeOutcome::AlreadyCommitted
    ) {
        return Ok(());
    }
    let journal = state
        .journal
        .ok_or("Linux migration journal is unreadable; no service mutation performed")?
        .journal;
    if !matches!(journal.from_mode, HostOwnerMode::SeparateLinuxOwners)
        && journal.to_mode != HostOwnerMode::SeparateLinuxOwners
    {
        return Err("active migration journal does not belong to the Linux service manager".into());
    }
    abort_with(paths, lease, &journal, ops)
}

#[cfg(test)]
fn cutover<T>(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    before: &Snapshot,
    target: &str,
    mode: HostOwnerMode,
    execute: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    cutover_with(
        paths,
        lease,
        before,
        target,
        mode,
        &RealLinuxServiceOps,
        execute,
    )
}

fn cutover_with<T>(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    before: &Snapshot,
    target: &str,
    mode: HostOwnerMode,
    ops: &dyn LinuxServiceOps,
    execute: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let previous = before
        .generation()
        .ok_or("no source generation for Linux migration")?;
    let journal = executor::open_linux(lease, target, previous.into(), mode)?.journal;
    let id = &journal.migration_id;
    let bytes = serde_json::to_vec(before).map_err(|error| error.to_string())?;
    let backup = migration_journal::linux_backup_path(&paths.config_dir, id);
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err("Linux migration backup exceeds the recovery size limit".into());
    }
    atomic_write_fsynced(&backup, &bytes, 0o600)?;
    checkpoint(
        paths,
        lease,
        id,
        MigrationStepKind::Inventory,
        &format!("sha256:{:x}", Sha256::digest(&bytes)),
    )?;
    checkpoint(
        paths,
        lease,
        id,
        MigrationStepKind::StageGeneration,
        "installed immutable generation validated",
    )?;
    checkpoint(
        paths,
        lease,
        id,
        MigrationStepKind::StageHostService,
        "owner configuration captured",
    )?;
    checkpoint(
        paths,
        lease,
        id,
        MigrationStepKind::VerifyTccAuthorization,
        "not_applicable_on_linux",
    )?;
    let guardian = ops.arm_cutover_guardian(paths, id)?;
    executor::begin_step(
        &paths.config_dir,
        lease,
        id,
        MigrationStepKind::CutoverServices,
        None,
        unix_now_ms(),
    )?;
    let result = execute().and_then(|result| {
        checkpoint_finish(paths, lease, id)?;
        Ok(result)
    });
    if let Err(error) = result {
        #[cfg(test)]
        if ops.simulated_crash() {
            // Simulate SIGKILL inside cutover: leave the journal uncommitted,
            // skip local abort(), and close the guardian pipe without disarming.
            drop(guardian);
            return Err(error);
        }
        let persisted = migration_journal::inspect_resume_state(&paths.config_dir)
            .journal
            .ok_or_else(|| format!("{error}; cannot verify migration commit state"))?;
        if persisted.journal.cutover_committed {
            guardian.disarm_and_reap();
            return Err(error);
        }
        let outcome = match abort_with(paths, lease, &persisted.journal, ops) {
            Ok(()) => Err(format!("{error}; restored prior Linux owner topology")),
            Err(recovery) => Err(format!(
                "{error}; Linux recovery remains pending: {recovery}"
            )),
        };
        guardian.disarm_and_reap();
        return outcome;
    }
    guardian.disarm_and_reap();
    result
}

fn checkpoint_finish(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    id: &str,
) -> Result<(), String> {
    executor::complete_step(
        &paths.config_dir,
        lease,
        id,
        MigrationStepKind::CutoverServices,
        None,
        unix_now_ms(),
    )?;
    checkpoint(
        paths,
        lease,
        id,
        MigrationStepKind::VerifyPostCutover,
        "managed service owner verified",
    )
}

pub(super) fn activate<T>(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    backend: LinuxBackend,
    generation: &str,
    config: &Config,
    finish: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    activate_with(
        paths,
        lease,
        backend,
        generation,
        config,
        &RealLinuxServiceOps,
        finish,
    )
}

pub(super) fn activate_with<T>(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    backend: LinuxBackend,
    generation: &str,
    config: &Config,
    ops: &dyn LinuxServiceOps,
    finish: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let source_layout = installed_layout(paths)?;
    let before = Snapshot::capture_with(paths, backend, config.edge_device_id.clone(), ops)?;
    let require_link = config.edge_device_id.is_some()
        && (before.link_active
            || before
                .generation()
                .and_then(|generation| ops.verified_host(paths, backend, generation))
                .is_some_and(|health| {
                    health["single_host"]["subsystems"]["link"]["state"] == "ready"
                }));
    let target = paths.generations_dir.join(generation);
    file_sha256(&target.join("herdr-mcp"))?;
    if source_layout == ServiceLayout::SingleHostV1 {
        ops.prove_external_link_absent(paths)?;
    }
    let layout = ServiceLayout::SingleHostV1;
    let unit = (backend == LinuxBackend::SystemdUser)
        .then(|| service_unit_contents(paths, generation, layout))
        .transpose()?;
    let execute = || {
        ops.stop_owner(paths, backend, true)?;
        if backend == LinuxBackend::SystemdUser && read_artifact(&paths.link_unit)?.is_some() {
            ops.systemctl(&["disable", LINK_UNIT])?;
        }
        ops.prove_external_link_absent(paths)?;
        ops.stop_owner(paths, backend, false)?;
        switch_current(&paths.current_link, &target)?;
        sync_dir(&paths.runtime_root)?;
        atomic_write_fsynced(
            &paths.backend_file,
            backend.implementation().as_bytes(),
            0o600,
        )?;
        atomic_write_fsynced(&paths.layout_file(), layout.as_str().as_bytes(), 0o600)?;
        if let Some(unit) = &unit {
            atomic_write_fsynced(&paths.service_unit, unit.as_bytes(), 0o600)?;
            ops.systemctl(&["daemon-reload"])?;
            ops.systemctl(&["enable", SERVICE_UNIT])?;
        }
        ops.start_owner(paths, backend, false)?;
        ops.wait_for_host(paths, backend, generation, require_link)?;
        remove_regular_if_exists(&paths.link_unit)?;
        if backend == LinuxBackend::SystemdUser {
            ops.systemctl(&["daemon-reload"])?;
        }
        if source_layout == ServiceLayout::SplitCandidateV1 {
            remove_regular_if_exists(&paths.rollback_file())?;
        } else if let Some(previous) =
            rollback_generation_after_install(before.current.as_deref(), generation)
        {
            atomic_write_fsynced(&paths.rollback_file(), previous.as_bytes(), 0o600)?;
        }
        finish()
    };
    if source_layout == ServiceLayout::SplitCandidateV1 && before.current.is_some() {
        return cutover_with(
            paths,
            lease,
            &before,
            generation,
            HostOwnerMode::SeparateLinuxOwners,
            ops,
            execute,
        );
    }
    execute().map_err(
        |error| match before.restore_with(paths, backend, ops, || Ok(())) {
            Ok(()) => format!("{error}; restored previous Linux service"),
            Err(restore) => format!("{error}; Linux service restoration failed: {restore}"),
        },
    )
}

pub(super) fn reverse(paths: &LinuxPaths, lease: &ServiceMutationLease) -> Result<(), String> {
    reverse_with(paths, lease, &RealLinuxServiceOps)
}

pub(super) fn reverse_with(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    ops: &dyn LinuxServiceOps,
) -> Result<(), String> {
    if installed_layout(paths)? != ServiceLayout::SingleHostV1 {
        return Err("reverse migration requires an installed Linux single host".into());
    }
    let forward = executor::latest_linux_cutover(&paths.config_dir)?
        .filter(|journal| journal.from_mode == HostOwnerMode::SeparateLinuxOwners)
        .ok_or("no committed Linux split-to-host migration to reverse")?;
    let split = backup(paths, &forward)?;
    let runtime = RuntimePaths::discover()?;
    let enrolled =
        Config::load_for_instance(&runtime.config_file, &runtime.instance)?.edge_device_id;
    if split.enrolled_device != enrolled {
        return Err(
            "Linux enrollment changed since cutover; refusing to restore stale split topology"
                .into(),
        );
    }
    let backend = backend_for_control(paths)?;
    ops.prove_external_link_absent(paths)?;
    let before = Snapshot::capture_with(paths, backend, enrolled, ops)?;
    cutover_with(
        paths,
        lease,
        &before,
        &forward.rollback.previous_generation,
        HostOwnerMode::SingleHost,
        ops,
        || {
            split.restore_with(paths, backend, ops, || {
                if ops.owner_pid(paths, backend, false)?.is_some() != split.service_active
                    || ops.owner_pid(paths, backend, true)?.is_some() != split.link_active
                {
                    return Err("restored split owners do not match the migration backup".into());
                }
                Ok(())
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPLIT_GENERATION: &str = "rust-0123456789abcdef";
    const HOST_GENERATION: &str = "rust-fedcba9876543210";
    const ENROLLED_DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const OTHER_DEVICE: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVRZ";

    struct Fixture {
        root: PathBuf,
        paths: LinuxPaths,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("herdr-p15l-{name}-{}-{unique}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let home = root.join("home");
            fs::create_dir_all(home.join(".config")).unwrap();
            let config_dir = home.join(".config/herdr-mcp");
            let runtime_root = config_dir.join("runtime");
            let systemd_dir = home.join(".config/systemd/user");
            let paths = LinuxPaths {
                home: home.clone(),
                runtime_env: config_dir.join("runtime.env"),
                config_dir,
                generations_dir: runtime_root.join("generations"),
                current_link: runtime_root.join("current"),
                current_binary: runtime_root.join("current/herdr-mcp"),
                backend_file: runtime_root.join("linux-service-backend"),
                service_process: runtime_root.join("service-process.json"),
                link_process: runtime_root.join("link-process.json"),
                service_unit: systemd_dir.join("herdr-mcp.service"),
                link_unit: systemd_dir.join("herdr-mcp-link.service"),
                systemd_dir,
                runtime_root,
                port: 8772,
                herdr_socket: home.join(".config/herdr/herdr.sock"),
            };
            let fixture = Self { root, paths };
            fixture.install_generation(SPLIT_GENERATION, b"split-binary");
            fixture.install_generation(HOST_GENERATION, b"host-binary");
            fixture
        }

        fn install_generation(&self, generation: &str, bytes: &[u8]) {
            let dir = self.paths.generations_dir.join(generation);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("herdr-mcp"), bytes).unwrap();
        }

        fn pointer(&self, generation: &str) {
            switch_current(
                &self.paths.current_link,
                &self.paths.generations_dir.join(generation),
            )
            .unwrap();
        }

        fn marker(&self, path: &Path, contents: &str) {
            atomic_write_fsynced(path, contents.as_bytes(), 0o600).unwrap();
        }

        fn clear(&self, paths: [&PathBuf; 4]) {
            for path in paths {
                remove_regular_if_exists(path).unwrap();
            }
        }

        fn as_split_layout(&self) {
            self.marker(
                &self.paths.backend_file,
                LinuxBackend::DetachedProcess.implementation(),
            );
            self.marker(
                &self.paths.layout_file(),
                ServiceLayout::SplitCandidateV1.as_str(),
            );
            self.marker(&self.paths.rollback_file(), SPLIT_GENERATION);
            for (index, name) in CONTROL_FILES.iter().enumerate() {
                self.marker(&self.paths.config_dir.join(name), &format!("split-{index}"));
            }
            self.clear([
                &self.paths.service_unit,
                &self.paths.link_unit,
                &self.paths.service_process,
                &self.paths.link_process,
            ]);
            self.pointer(SPLIT_GENERATION);
        }

        fn as_single_host_layout(&self) {
            self.marker(
                &self.paths.backend_file,
                LinuxBackend::DetachedProcess.implementation(),
            );
            self.marker(
                &self.paths.layout_file(),
                ServiceLayout::SingleHostV1.as_str(),
            );
            for (index, name) in CONTROL_FILES.iter().enumerate() {
                self.marker(&self.paths.config_dir.join(name), &format!("host-{index}"));
            }
            self.clear([
                &self.paths.rollback_file(),
                &self.paths.service_unit,
                &self.paths.link_unit,
                &self.paths.service_process,
            ]);
            self.pointer(HOST_GENERATION);
        }

        fn artifact_bytes(&self) -> Vec<Option<Vec<u8>>> {
            artifact_paths(&self.paths)
                .iter()
                .map(|path| fs::read(path).ok())
                .collect()
        }

        fn current_target(&self) -> PathBuf {
            fs::read_link(&self.paths.current_link).unwrap()
        }

        fn split_snapshot(&self) -> Snapshot {
            Snapshot::capture_with(
                &self.paths,
                LinuxBackend::DetachedProcess,
                Some(ENROLLED_DEVICE.to_owned()),
                &RealLinuxServiceOps,
            )
            .unwrap()
        }

        fn lease(&self) -> ServiceMutationLease {
            ServiceMutationLease::acquire(&self.paths.config_dir).unwrap()
        }

        /// Commit a forward split -> single host Linux migration exactly like
        /// `activate` does, so `reverse` has the journal and backup it consumes.
        fn commit_forward_migration(&self, lease: &ServiceMutationLease) {
            let bytes = serde_json::to_vec(&self.split_snapshot()).unwrap();
            let opened = executor::open_linux(
                lease,
                HOST_GENERATION,
                SPLIT_GENERATION.to_owned(),
                HostOwnerMode::SeparateLinuxOwners,
            )
            .unwrap();
            let id = opened.journal.migration_id.clone();
            atomic_write_fsynced(
                &migration_journal::linux_backup_path(&self.paths.config_dir, &id),
                &bytes,
                0o600,
            )
            .unwrap();
            let mut now = 1_700_000_000_000u64;
            for step in [
                MigrationStepKind::Inventory,
                MigrationStepKind::StageGeneration,
                MigrationStepKind::StageHostService,
                MigrationStepKind::VerifyTccAuthorization,
                MigrationStepKind::CutoverServices,
                MigrationStepKind::VerifyPostCutover,
            ] {
                executor::begin_step(&self.paths.config_dir, lease, &id, step, None, now).unwrap();
                let detail = (step == MigrationStepKind::Inventory)
                    .then(|| format!("sha256:{:x}", Sha256::digest(&bytes)));
                executor::complete_step(&self.paths.config_dir, lease, &id, step, detail, now + 1)
                    .unwrap();
                now += 2;
            }
            assert_eq!(
                migration_journal::inspect_resume_state(&self.paths.config_dir).outcome,
                ResumeOutcome::AlreadyCommitted
            );
        }

        /// Isolate the runtime config the reverse migration reads for enrollment.
        fn isolate_runtime_env(&self, device: &str) -> RuntimeEnvGuard {
            let guard = RuntimeEnvGuard::new();
            unsafe {
                std::env::set_var("HOME", &self.paths.home);
                std::env::set_var("HERDR_MCP_CONFIG_DIR", &self.paths.config_dir);
                std::env::set_var("HERDR_SOCKET_PATH", &self.paths.herdr_socket);
            }
            let config = Config {
                edge_device_id: Some(device.to_owned()),
                ..Config::default()
            };
            config
                .save(&self.paths.config_dir.join("config.json"))
                .unwrap();
            guard
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct RuntimeEnvGuard {
        home: Option<std::ffi::OsString>,
        config_dir: Option<std::ffi::OsString>,
        socket: Option<std::ffi::OsString>,
        _lock: crate::test_env::TestEnvGuard,
    }

    impl RuntimeEnvGuard {
        fn new() -> Self {
            let lock = crate::test_env::lock();
            Self {
                home: std::env::var_os("HOME"),
                config_dir: std::env::var_os("HERDR_MCP_CONFIG_DIR"),
                socket: std::env::var_os("HERDR_SOCKET_PATH"),
                _lock: lock,
            }
        }
    }

    impl Drop for RuntimeEnvGuard {
        fn drop(&mut self) {
            restore_env("HOME", &self.home);
            restore_env("HERDR_MCP_CONFIG_DIR", &self.config_dir);
            restore_env("HERDR_SOCKET_PATH", &self.socket);
        }
    }

    fn restore_env(name: &str, previous: &Option<std::ffi::OsString>) {
        unsafe {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    fn set_step_detail(
        journal: &mut MigrationJournal,
        step: MigrationStepKind,
        detail: Option<String>,
    ) {
        journal
            .steps
            .iter_mut()
            .find(|record| record.step == step)
            .unwrap()
            .detail = detail;
    }

    /// user pre-cutover rollback | Given split service artifacts, a captured
    /// backup, and artifacts partially rewritten by an aborted cutover | When
    /// the snapshot is restored | Then every artifact, the generation pointer,
    /// and the stale process record return to the captured split state, and a
    /// generation whose bytes no longer match the backup is refused.
    #[test]
    fn snapshot_restore_returns_split_artifacts_and_the_generation_pointer() {
        let fixture = Fixture::new("snapshot");
        fixture.as_split_layout();
        let expected = fixture.artifact_bytes();
        let snapshot = fixture.split_snapshot();
        assert_eq!(snapshot.generation(), Some(SPLIT_GENERATION));

        fixture.pointer(HOST_GENERATION);
        fixture.marker(
            &fixture.paths.layout_file(),
            ServiceLayout::SingleHostV1.as_str(),
        );
        fixture.marker(
            &fixture.paths.config_dir.join("runtime-control.json"),
            "host-control",
        );
        fixture.marker(
            &fixture.paths.service_process,
            "{\"schema\":1,\"kind\":\"service\",\"pid\":2000000000,\"start_time\":1}",
        );
        fs::remove_file(fixture.paths.config_dir.join("runtime-status.json")).unwrap();

        let mut verified = false;
        snapshot
            .restore_with(
                &fixture.paths,
                LinuxBackend::DetachedProcess,
                &RealLinuxServiceOps,
                || {
                    verified = true;
                    Ok(())
                },
            )
            .unwrap();

        assert!(verified, "the restore verification callback must run");
        assert_eq!(fixture.artifact_bytes(), expected);
        assert_eq!(
            fixture.current_target(),
            Path::new("generations").join(SPLIT_GENERATION)
        );
        assert!(
            !fixture.paths.service_process.exists(),
            "stale process records are never restored byte for byte"
        );

        fs::write(
            fixture
                .paths
                .generations_dir
                .join(SPLIT_GENERATION)
                .join("herdr-mcp"),
            b"tampered",
        )
        .unwrap();
        let error = snapshot
            .restore_with(
                &fixture.paths,
                LinuxBackend::DetachedProcess,
                &RealLinuxServiceOps,
                || Ok(()),
            )
            .unwrap_err();
        assert!(error.contains("no longer matches the backup"), "{error}");

        // Unit slots are restored from the backup too, even though the split
        // detached layout itself never writes a systemd unit.
        fs::write(
            fixture
                .paths
                .generations_dir
                .join(SPLIT_GENERATION)
                .join("herdr-mcp"),
            b"split-binary",
        )
        .unwrap();
        let units = Snapshot {
            current: Some(PathBuf::from(format!("generations/{SPLIT_GENERATION}"))),
            generation_sha256: Some(file_sha256(&fixture.paths.current_binary).unwrap()),
            service_active: false,
            link_active: false,
            service_enabled: true,
            link_enabled: false,
            enrolled_device: None,
            files: vec![
                Some(LinuxBackend::DetachedProcess.implementation().to_owned()),
                Some(ServiceLayout::SplitCandidateV1.as_str().to_owned()),
                None,
                Some("[Unit]\nDescription=split server\n".to_owned()),
                Some("[Unit]\nDescription=split link\n".to_owned()),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
        };
        units
            .restore_with(
                &fixture.paths,
                LinuxBackend::DetachedProcess,
                &RealLinuxServiceOps,
                || Ok(()),
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(&fixture.paths.service_unit).unwrap(),
            "[Unit]\nDescription=split server\n"
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.link_unit).unwrap(),
            "[Unit]\nDescription=split link\n"
        );
    }

    /// user backup integrity | Given a journal and its backup file | When the
    /// backup bytes, the recorded sha256, or the recorded previous generation
    /// stop matching | Then the backup is refused instead of being restored.
    #[test]
    fn migration_backup_identity_is_verified_before_restore() {
        let fixture = Fixture::new("backup");
        fixture.as_split_layout();
        let lease = fixture.lease();
        let bytes = serde_json::to_vec(&fixture.split_snapshot()).unwrap();
        let opened = executor::open_linux(
            &lease,
            HOST_GENERATION,
            SPLIT_GENERATION.to_owned(),
            HostOwnerMode::SeparateLinuxOwners,
        )
        .unwrap();
        let path = migration_journal::linux_backup_path(
            &fixture.paths.config_dir,
            &opened.journal.migration_id,
        );
        atomic_write_fsynced(&path, &bytes, 0o600).unwrap();
        let sha = format!("sha256:{:x}", Sha256::digest(&bytes));
        let mut journal = opened.journal;

        set_step_detail(
            &mut journal,
            MigrationStepKind::Inventory,
            Some(sha.clone()),
        );
        assert!(backup(&fixture.paths, &journal).is_ok());

        set_step_detail(
            &mut journal,
            MigrationStepKind::Inventory,
            Some("sha256:00".to_owned()),
        );
        assert!(
            backup(&fixture.paths, &journal)
                .err()
                .unwrap()
                .contains("identity does not match the journal")
        );

        set_step_detail(&mut journal, MigrationStepKind::Inventory, Some(sha));
        journal.rollback.previous_generation = HOST_GENERATION.to_owned();
        assert!(
            backup(&fixture.paths, &journal)
                .err()
                .unwrap()
                .contains("identity does not match the journal")
        );

        journal.rollback.previous_generation = SPLIT_GENERATION.to_owned();
        let tampered = String::from_utf8(bytes)
            .unwrap()
            .replace("\"service_active\":false", "\"service_active\":true");
        atomic_write_fsynced(&path, tampered.as_bytes(), 0o600).unwrap();
        assert!(
            backup(&fixture.paths, &journal)
                .err()
                .unwrap()
                .contains("identity does not match the journal")
        );
    }

    /// user failed cutover | Given a split install migrated to a single host
    /// | When the cutover fails before commit or after commit | Then an
    /// uncommitted failure restores the split topology and marks the journal
    /// rolled_back, while a committed failure is returned untouched.
    #[test]
    fn cutover_failure_restores_split_topology_and_commit_is_not_rolled_back() {
        let fixture = Fixture::new("cutover");
        fixture.as_split_layout();
        let lease = fixture.lease();
        let expected = fixture.artifact_bytes();
        let before = fixture.split_snapshot();

        let error = cutover(
            &fixture.paths,
            &lease,
            &before,
            HOST_GENERATION,
            HostOwnerMode::SeparateLinuxOwners,
            || {
                switch_current(
                    &fixture.paths.current_link,
                    &fixture.paths.generations_dir.join(HOST_GENERATION),
                )?;
                atomic_write_fsynced(
                    &fixture.paths.layout_file(),
                    ServiceLayout::SingleHostV1.as_str().as_bytes(),
                    0o600,
                )?;
                atomic_write_fsynced(
                    &fixture.paths.service_unit,
                    b"[Service]\nExecStart=host run\n",
                    0o600,
                )?;
                Err::<(), String>("simulated Linux host startup failure".to_owned())
            },
        )
        .unwrap_err();

        assert!(
            error.contains("simulated Linux host startup failure"),
            "{error}"
        );
        assert!(
            error.contains("restored prior Linux owner topology"),
            "{error}"
        );
        assert_eq!(fixture.artifact_bytes(), expected);
        assert_eq!(
            fixture.current_target(),
            Path::new("generations").join(SPLIT_GENERATION)
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
            ResumeOutcome::RolledBack
        );

        let before = fixture.split_snapshot();
        let error = cutover(
            &fixture.paths,
            &lease,
            &before,
            HOST_GENERATION,
            HostOwnerMode::SeparateLinuxOwners,
            || {
                let id = migration_journal::inspect_resume_state(&fixture.paths.config_dir)
                    .journal
                    .ok_or_else(|| "active Linux migration journal is missing".to_owned())?
                    .journal
                    .migration_id;
                executor::complete_step(
                    &fixture.paths.config_dir,
                    &lease,
                    &id,
                    MigrationStepKind::CutoverServices,
                    None,
                    unix_now_ms(),
                )?;
                executor::begin_step(
                    &fixture.paths.config_dir,
                    &lease,
                    &id,
                    MigrationStepKind::VerifyPostCutover,
                    None,
                    unix_now_ms(),
                )?;
                executor::complete_step(
                    &fixture.paths.config_dir,
                    &lease,
                    &id,
                    MigrationStepKind::VerifyPostCutover,
                    None,
                    unix_now_ms(),
                )?;
                switch_current(
                    &fixture.paths.current_link,
                    &fixture.paths.generations_dir.join(HOST_GENERATION),
                )?;
                atomic_write_fsynced(
                    &fixture.paths.layout_file(),
                    ServiceLayout::SingleHostV1.as_str().as_bytes(),
                    0o600,
                )?;
                Err::<(), String>("simulated post-commit verification failure".to_owned())
            },
        )
        .unwrap_err();

        assert_eq!(error, "simulated post-commit verification failure");
        assert_eq!(
            installed_layout(&fixture.paths).unwrap(),
            ServiceLayout::SingleHostV1
        );
        assert_eq!(
            fixture.current_target(),
            Path::new("generations").join(HOST_GENERATION)
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
            ResumeOutcome::AlreadyCommitted
        );
    }

    /// user explicit split restore | Given a committed Linux split -> single
    /// host migration | When the operator runs `--restore-split` | Then the
    /// split topology and generation pointer return, and a second reverse is
    /// refused because the install is no longer single host.
    #[test]
    fn reverse_restores_the_split_topology_only_with_a_committed_cutover() {
        let fixture = Fixture::new("reverse");
        fixture.as_split_layout();
        let lease = fixture.lease();

        fixture.as_single_host_layout();
        let error = reverse(&fixture.paths, &lease).unwrap_err();
        assert!(
            error.contains("no committed Linux split-to-host migration to reverse"),
            "{error}"
        );

        fixture.as_split_layout();
        let expected = fixture.artifact_bytes();
        fixture.commit_forward_migration(&lease);
        fixture.as_single_host_layout();
        let _env = fixture.isolate_runtime_env(ENROLLED_DEVICE);

        reverse(&fixture.paths, &lease).unwrap();

        assert_eq!(
            installed_layout(&fixture.paths).unwrap(),
            ServiceLayout::SplitCandidateV1
        );
        assert_eq!(
            fixture.current_target(),
            Path::new("generations").join(SPLIT_GENERATION)
        );
        assert_eq!(fixture.artifact_bytes(), expected);
        let reversed = migration_journal::executor::latest_linux_cutover(&fixture.paths.config_dir)
            .unwrap()
            .unwrap();
        assert_eq!(reversed.from_mode, HostOwnerMode::SingleHost);
        assert_eq!(reversed.to_mode, HostOwnerMode::SeparateLinuxOwners);
        assert!(reversed.cutover_committed);

        let error = reverse(&fixture.paths, &lease).unwrap_err();
        assert!(
            error.contains("requires an installed Linux single host"),
            "{error}"
        );
    }

    /// user stale enrollment | Given a committed cutover whose backup was
    /// captured for one device | When the installed enrollment changed | Then
    /// `--restore-split` is refused before any artifact is mutated.
    #[test]
    fn reverse_refuses_a_stale_enrollment_before_mutating() {
        let fixture = Fixture::new("reverse-enrollment");
        fixture.as_split_layout();
        let lease = fixture.lease();
        fixture.commit_forward_migration(&lease);
        fixture.as_single_host_layout();
        let expected = fixture.artifact_bytes();
        let _env = fixture.isolate_runtime_env(OTHER_DEVICE);

        let error = reverse(&fixture.paths, &lease).unwrap_err();
        assert!(
            error.contains("Linux enrollment changed since cutover"),
            "{error}"
        );
        assert_eq!(fixture.artifact_bytes(), expected);
        assert_eq!(
            installed_layout(&fixture.paths).unwrap(),
            ServiceLayout::SingleHostV1
        );
    }

    /// user interrupted cutover recovery | Given an unreadable migration
    /// journal | When recovery runs | Then it fails closed and mutates nothing.
    #[test]
    fn interrupted_recovery_fails_closed_on_an_unreadable_journal() {
        let fixture = Fixture::new("recovery");
        fixture.as_split_layout();
        let lease = fixture.lease();
        let expected = fixture.artifact_bytes();
        let migration_dir = fixture.paths.config_dir.join("migration");
        fs::create_dir_all(&migration_dir).unwrap();
        fs::write(migration_dir.join("active-journal.json"), b"{corrupt").unwrap();

        let error = recover_interrupted(&fixture.paths, &lease).unwrap_err();
        assert!(error.contains("unreadable"), "{error}");
        assert_eq!(fixture.artifact_bytes(), expected);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CutoverCheckpoint {
        StopLink,
        StopService,
        RewriteUnitAndCurrent,
        StartNewHost,
        RemoveLinkUnit,
    }

    struct FakeSystemdState {
        service_loaded: Option<String>,
        link_loaded: Option<String>,
        service_enabled: bool,
        link_enabled: bool,
        service_pid: Option<u32>,
        link_pid: Option<u32>,
        service_cmd: Option<String>,
        service_generation: Option<String>,
        link_generation: Option<String>,
        next_pid: u32,
        crash_at: Option<CutoverCheckpoint>,
        crashed: bool,
        caller_in_service_cgroup: bool,
        fail_next_systemctl: Option<(String, String)>,
        guardian_armed_ids: Vec<String>,
        out_of_cgroup_recovery_calls: Vec<String>,
    }

    struct FakeSystemdBoundary {
        paths: LinuxPaths,
        state: std::cell::RefCell<FakeSystemdState>,
    }

    impl FakeSystemdBoundary {
        fn new(paths: LinuxPaths) -> Self {
            Self {
                paths,
                state: std::cell::RefCell::new(FakeSystemdState {
                    service_loaded: None,
                    link_loaded: None,
                    service_enabled: false,
                    link_enabled: false,
                    service_pid: None,
                    link_pid: None,
                    service_cmd: None,
                    service_generation: None,
                    link_generation: None,
                    next_pid: 10_000,
                    crash_at: None,
                    crashed: false,
                    caller_in_service_cgroup: false,
                    fail_next_systemctl: None,
                    guardian_armed_ids: Vec::new(),
                    out_of_cgroup_recovery_calls: Vec::new(),
                }),
            }
        }

        fn setup_split_systemd_baseline(&self, fixture: &Fixture) -> (String, String) {
            let split_svc = service_unit_contents(
                &fixture.paths,
                SPLIT_GENERATION,
                ServiceLayout::SplitCandidateV1,
            )
            .unwrap();
            let split_link = link_unit_contents(&fixture.paths, SPLIT_GENERATION).unwrap();
            fixture.marker(&fixture.paths.runtime_env, "HERDR_MCP_TOKEN=test-token\n");
            fixture.marker(
                &fixture.paths.backend_file,
                LinuxBackend::SystemdUser.implementation(),
            );
            fixture.marker(
                &fixture.paths.layout_file(),
                ServiceLayout::SplitCandidateV1.as_str(),
            );
            fixture.clear([
                &fixture.paths.rollback_file(),
                &fixture.paths.service_process,
                &fixture.paths.link_process,
                &fixture.paths.service_unit,
            ]);
            fixture.marker(&fixture.paths.service_unit, &split_svc);
            fixture.marker(&fixture.paths.link_unit, &split_link);
            fixture.pointer(SPLIT_GENERATION);

            self.systemctl(&["daemon-reload"]).unwrap();
            self.systemctl(&["enable", SERVICE_UNIT]).unwrap();
            self.systemctl(&["enable", LINK_UNIT]).unwrap();
            self.start_owner(&fixture.paths, LinuxBackend::SystemdUser, false)
                .unwrap();
            self.start_owner(&fixture.paths, LinuxBackend::SystemdUser, true)
                .unwrap();
            (split_svc, split_link)
        }

        fn set_crash_at(&self, cp: Option<CutoverCheckpoint>) {
            let mut st = self.state.borrow_mut();
            st.crash_at = cp;
            st.crashed = false;
        }

        fn maybe_crash(&self, cp: CutoverCheckpoint) -> Result<(), String> {
            let mut st = self.state.borrow_mut();
            if st.crash_at == Some(cp) {
                st.crashed = true;
                return Err(format!("SIGKILL simulated at {cp:?}"));
            }
            Ok(())
        }

        fn daemon_reload(&self) -> Result<(), String> {
            let svc = fs::read_to_string(&self.paths.service_unit).ok();
            let lnk = fs::read_to_string(&self.paths.link_unit).ok();
            let mut st = self.state.borrow_mut();
            st.service_loaded = svc;
            st.link_loaded = lnk;
            Ok(())
        }

        fn parse_cmd(unit: &str) -> Option<String> {
            unit.lines()
                .find(|line| line.starts_with("ExecStart="))
                .map(|line| {
                    if line.contains(" host run ") {
                        "host run".to_owned()
                    } else if line.contains(" candidate ") {
                        "candidate".to_owned()
                    } else if line.contains(" link run") {
                        "link run".to_owned()
                    } else {
                        "unknown".to_owned()
                    }
                })
        }
    }

    impl LinuxServiceOps for FakeSystemdBoundary {
        fn systemctl(&self, args: &[&str]) -> Result<(), String> {
            {
                let mut st = self.state.borrow_mut();
                if let Some((match_arg, err)) = st.fail_next_systemctl.as_ref()
                    && args.iter().any(|arg| *arg == match_arg)
                {
                    let err = err.clone();
                    st.fail_next_systemctl = None;
                    return Err(err);
                }
            }
            match args {
                ["daemon-reload"] => {
                    self.daemon_reload()?;
                    let is_post_link_remove = {
                        let st = self.state.borrow();
                        st.service_cmd.as_deref() == Some("host run")
                            && !self.paths.link_unit.exists()
                    };
                    if is_post_link_remove {
                        self.maybe_crash(CutoverCheckpoint::RemoveLinkUnit)?;
                    }
                    Ok(())
                }
                ["enable", unit] if *unit == SERVICE_UNIT => {
                    {
                        let mut st = self.state.borrow_mut();
                        if st.service_loaded.is_none() {
                            return Err(format!("unit {unit} not loaded"));
                        }
                        st.service_enabled = true;
                    }
                    self.maybe_crash(CutoverCheckpoint::RewriteUnitAndCurrent)?;
                    Ok(())
                }
                ["enable", unit] if *unit == LINK_UNIT => {
                    let mut st = self.state.borrow_mut();
                    if st.link_loaded.is_none() {
                        return Err(format!("unit {unit} not loaded"));
                    }
                    st.link_enabled = true;
                    Ok(())
                }
                ["disable", unit] if *unit == SERVICE_UNIT => {
                    self.state.borrow_mut().service_enabled = false;
                    Ok(())
                }
                ["disable", unit] if *unit == LINK_UNIT => {
                    self.state.borrow_mut().link_enabled = false;
                    self.maybe_crash(CutoverCheckpoint::StopLink)?;
                    Ok(())
                }
                ["start", unit] if *unit == SERVICE_UNIT => {
                    self.start_owner(&self.paths, LinuxBackend::SystemdUser, false)
                }
                ["start", unit] if *unit == LINK_UNIT => {
                    self.start_owner(&self.paths, LinuxBackend::SystemdUser, true)
                }
                ["stop", unit] if *unit == SERVICE_UNIT => {
                    self.stop_owner(&self.paths, LinuxBackend::SystemdUser, false)
                }
                ["stop", unit] if *unit == LINK_UNIT => {
                    self.stop_owner(&self.paths, LinuxBackend::SystemdUser, true)
                }
                other => Err(format!("unexpected fake systemctl args: {other:?}")),
            }
        }

        fn unit_owner(
            &self,
            _paths: &LinuxPaths,
            link: bool,
        ) -> Result<(Option<u32>, bool), String> {
            let st = self.state.borrow();
            if link {
                if st.link_loaded.is_none() {
                    Ok((None, false))
                } else {
                    Ok((st.link_pid, st.link_enabled))
                }
            } else if st.service_loaded.is_none() {
                Ok((None, false))
            } else {
                Ok((st.service_pid, st.service_enabled))
            }
        }

        fn owner_pid(
            &self,
            paths: &LinuxPaths,
            _backend: LinuxBackend,
            link: bool,
        ) -> Result<Option<u32>, String> {
            Ok(self.unit_owner(paths, link)?.0)
        }

        fn stop_owner(
            &self,
            _paths: &LinuxPaths,
            _backend: LinuxBackend,
            link: bool,
        ) -> Result<(), String> {
            {
                let mut st = self.state.borrow_mut();
                if link {
                    st.link_pid = None;
                } else {
                    if st.caller_in_service_cgroup && st.service_pid.is_some() {
                        st.service_pid = None;
                        st.service_cmd = None;
                        st.service_generation = None;
                        st.crashed = true;
                        return Err("V11 SIGTERM/SIGKILL: systemd stopped herdr-mcp.service cgroup including caller".to_owned());
                    }
                    st.service_pid = None;
                    st.service_cmd = None;
                    st.service_generation = None;
                }
            }
            if !link {
                self.maybe_crash(CutoverCheckpoint::StopService)?;
            }
            Ok(())
        }

        fn start_owner(
            &self,
            paths: &LinuxPaths,
            _backend: LinuxBackend,
            link: bool,
        ) -> Result<(), String> {
            let mut st = self.state.borrow_mut();
            if link {
                let loaded = st
                    .link_loaded
                    .as_deref()
                    .ok_or("link unit not loaded")?
                    .to_owned();
                if st.link_pid.is_none() {
                    st.next_pid += 1;
                    st.link_pid = Some(st.next_pid);
                    let _ = Self::parse_cmd(&loaded);
                    st.link_generation = current_generation(paths);
                }
            } else {
                let loaded = st
                    .service_loaded
                    .as_deref()
                    .ok_or("service unit not loaded")?
                    .to_owned();
                if st.service_pid.is_none() {
                    st.next_pid += 1;
                    st.service_pid = Some(st.next_pid);
                    st.service_cmd = Self::parse_cmd(&loaded);
                    st.service_generation = current_generation(paths);
                }
            }
            Ok(())
        }

        fn wait_for_health(&self, _paths: &LinuxPaths) -> Result<(), String> {
            let st = self.state.borrow();
            if st.service_pid.is_some() {
                Ok(())
            } else {
                Err("service not active".to_owned())
            }
        }

        fn wait_for_unit_active(&self, unit: &str, _budget: Duration) -> Result<(), String> {
            let st = self.state.borrow();
            let active = if unit == LINK_UNIT {
                st.link_pid.is_some()
            } else {
                st.service_pid.is_some()
            };
            if active {
                Ok(())
            } else {
                Err(format!("{unit} not active"))
            }
        }

        fn verified_host(
            &self,
            _paths: &LinuxPaths,
            _backend: LinuxBackend,
            generation: &str,
        ) -> Option<Value> {
            let st = self.state.borrow();
            let pid = st.service_pid?;
            if st.service_cmd.as_deref() == Some("host run")
                && st.service_generation.as_deref() == Some(generation)
                && st.link_pid.is_none()
            {
                Some(json!({
                    "runtime_generation": generation,
                    "single_host": {
                        "pid": pid,
                        "mode": "single_host",
                        "subsystems": {
                            "mcp": { "state": "ready" },
                            "link": { "state": "ready" },
                        }
                    }
                }))
            } else {
                None
            }
        }

        fn wait_for_host(
            &self,
            paths: &LinuxPaths,
            backend: LinuxBackend,
            generation: &str,
            _link_required: bool,
        ) -> Result<(), String> {
            if self.verified_host(paths, backend, generation).is_none() {
                return Err("fake host not ready".to_owned());
            }
            self.maybe_crash(CutoverCheckpoint::StartNewHost)?;
            Ok(())
        }

        fn prove_external_link_absent(&self, paths: &LinuxPaths) -> Result<(), String> {
            if self.unit_owner(paths, true)?.0.is_some() {
                return Err("external Linux Link ownership has not been cleared".to_owned());
            }
            Ok(())
        }

        fn arm_cutover_guardian(
            &self,
            _paths: &LinuxPaths,
            migration_id: &str,
        ) -> Result<CutoverGuardianHandle, String> {
            self.state
                .borrow_mut()
                .guardian_armed_ids
                .push(migration_id.to_owned());
            Ok(CutoverGuardianHandle::noop())
        }

        fn current_in_managed_service_cgroup(&self) -> bool {
            self.state.borrow().caller_in_service_cgroup
        }

        fn spawn_out_of_cgroup_recovery(
            &self,
            paths: &LinuxPaths,
            migration_id: &str,
        ) -> Result<(), String> {
            {
                let mut st = self.state.borrow_mut();
                st.out_of_cgroup_recovery_calls
                    .push(migration_id.to_owned());
                st.caller_in_service_cgroup = false;
            }
            run_cutover_guardian_with(paths, migration_id, self)
        }

        fn simulated_crash(&self) -> bool {
            self.state.borrow().crashed
        }
    }

    fn write_protected_business_files(fixture: &Fixture) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let config = Config {
            edge_device_id: Some(ENROLLED_DEVICE.to_owned()),
            ..Config::default()
        };
        let config_path = fixture.paths.config_dir.join("config.json");
        config.save(&config_path).unwrap();
        let state_db_path = fixture.paths.config_dir.join("state.db");
        fs::write(&state_db_path, b"sqlite-business-db-v16-do-not-touch").unwrap();
        let cred_path = fixture.paths.config_dir.join("edge-credential.bin");
        fs::write(&cred_path, b"device-secret-do-not-touch").unwrap();
        (
            fs::read(&config_path).unwrap(),
            fs::read(&state_db_path).unwrap(),
            fs::read(&cred_path).unwrap(),
        )
    }

    fn assert_protected_business_files_untouched(
        fixture: &Fixture,
        expected: &(Vec<u8>, Vec<u8>, Vec<u8>),
    ) {
        assert_eq!(
            fs::read(fixture.paths.config_dir.join("config.json")).unwrap(),
            expected.0
        );
        assert_eq!(
            fs::read(fixture.paths.config_dir.join("state.db")).unwrap(),
            expected.1
        );
        assert_eq!(
            fs::read(fixture.paths.config_dir.join("edge-credential.bin")).unwrap(),
            expected.2
        );
    }

    #[test]
    fn interrupted_cutover_converges_to_baseline_at_every_checkpoint_without_human_command() {
        for cp in [
            CutoverCheckpoint::StopLink,
            CutoverCheckpoint::StopService,
            CutoverCheckpoint::RewriteUnitAndCurrent,
            CutoverCheckpoint::StartNewHost,
            CutoverCheckpoint::RemoveLinkUnit,
        ] {
            let fixture = Fixture::new("converge-cp");
            let boundary = FakeSystemdBoundary::new(fixture.paths.clone());
            let (split_svc, split_link) = boundary.setup_split_systemd_baseline(&fixture);
            let protected = write_protected_business_files(&fixture);
            let config = Config::load(&fixture.paths.config_dir.join("config.json")).unwrap();
            boundary.set_crash_at(Some(cp));

            {
                let lease = fixture.lease();
                let err = activate_with(
                    &fixture.paths,
                    &lease,
                    LinuxBackend::SystemdUser,
                    HOST_GENERATION,
                    &config,
                    &boundary,
                    || Ok(()),
                )
                .unwrap_err();
                assert!(err.contains("SIGKILL simulated"), "{err}");
            }

            let armed = boundary.state.borrow().guardian_armed_ids.clone();
            assert_eq!(
                armed.len(),
                1,
                "cutover must arm guardian before destructive step at {cp:?}"
            );
            let migration_id = armed[0].clone();
            boundary.set_crash_at(None);

            // Read-only status inspection before convergence stays read-only and sees blocked.
            let pre_summary = migration_journal::probe_doctor_summary(&fixture.paths.config_dir);
            assert_eq!(pre_summary.resume_status, Some("blocked"));
            assert_eq!(
                pre_summary.reason,
                Some("interrupted_during_destructive_cutover")
            );
            let svc_before = fs::read_to_string(&fixture.paths.service_unit).unwrap();

            // Trigger guardian EOF convergence (zero human mutating commands).
            run_cutover_guardian_with(&fixture.paths, &migration_id, &boundary).unwrap();

            // Verify second read-only inspection didn't mutate anything & baseline converged.
            let svc_after_probe = fs::read_to_string(&fixture.paths.service_unit).unwrap();
            assert_ne!(svc_before, "");
            assert_eq!(svc_after_probe, split_svc);
            assert_eq!(
                fs::read_to_string(&fixture.paths.link_unit).unwrap(),
                split_link
            );
            assert_eq!(
                installed_layout(&fixture.paths).unwrap(),
                ServiceLayout::SplitCandidateV1
            );
            assert_eq!(
                fixture.current_target(),
                Path::new("generations").join(SPLIT_GENERATION)
            );
            assert_eq!(
                migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
                ResumeOutcome::RolledBack
            );
            let st = boundary.state.borrow();
            assert!(st.service_pid.is_some(), "service must be active at {cp:?}");
            assert!(st.link_pid.is_some(), "link must be active at {cp:?}");
            assert!(st.service_enabled, "service must be enabled at {cp:?}");
            assert!(st.link_enabled, "link must be enabled at {cp:?}");
            assert_eq!(st.service_cmd.as_deref(), Some("candidate"));
            assert_eq!(st.service_generation.as_deref(), Some(SPLIT_GENERATION));
            assert_eq!(st.link_generation.as_deref(), Some(SPLIT_GENERATION));
            drop(st);

            // Idempotent re-invocation after convergence is a safe no-op.
            run_cutover_guardian_with(&fixture.paths, &migration_id, &boundary).unwrap();
            assert_protected_business_files_untouched(&fixture, &protected);
        }
    }

    #[test]
    fn host_start_converges_abandoned_cutover_and_allows_active_installer() {
        for (cp, in_service_cgroup) in [
            (CutoverCheckpoint::RewriteUnitAndCurrent, true),
            (CutoverCheckpoint::StartNewHost, false),
            (CutoverCheckpoint::RemoveLinkUnit, true),
        ] {
            let fixture = Fixture::new("host-start");
            let boundary = FakeSystemdBoundary::new(fixture.paths.clone());
            let (split_svc, split_link) = boundary.setup_split_systemd_baseline(&fixture);
            let protected = write_protected_business_files(&fixture);
            let config = Config::load(&fixture.paths.config_dir.join("config.json")).unwrap();
            boundary.set_crash_at(Some(cp));

            let active_lease = fixture.lease();
            let err = activate_with(
                &fixture.paths,
                &active_lease,
                LinuxBackend::SystemdUser,
                HOST_GENERATION,
                &config,
                &boundary,
                || Ok(()),
            )
            .unwrap_err();
            assert!(err.contains("SIGKILL simulated"), "{err}");
            boundary.set_crash_at(None);

            // While an active installer still holds ServiceMutationLease, host start proceeds.
            assert_eq!(
                recover_interrupted_on_host_start_with(&fixture.paths, true, &boundary).unwrap(),
                LinuxHostStartAction::Proceed
            );

            // Once the installer lease is gone (power loss / missed guardian), host start converges!
            drop(active_lease);
            boundary.state.borrow_mut().caller_in_service_cgroup = in_service_cgroup;
            assert_eq!(
                recover_interrupted_on_host_start_with(&fixture.paths, true, &boundary).unwrap(),
                LinuxHostStartAction::ConvergedToBaseline
            );
            if in_service_cgroup {
                assert_eq!(
                    boundary.state.borrow().out_of_cgroup_recovery_calls.len(),
                    1
                );
            }
            assert_eq!(
                fs::read_to_string(&fixture.paths.service_unit).unwrap(),
                split_svc
            );
            assert_eq!(
                fs::read_to_string(&fixture.paths.link_unit).unwrap(),
                split_link
            );
            assert_eq!(
                fixture.current_target(),
                Path::new("generations").join(SPLIT_GENERATION)
            );
            assert_eq!(
                migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
                ResumeOutcome::RolledBack
            );
            let st = boundary.state.borrow();
            assert!(st.service_pid.is_some());
            assert!(st.link_pid.is_some());
            assert_eq!(st.service_cmd.as_deref(), Some("candidate"));
            drop(st);
            assert_protected_business_files_untouched(&fixture, &protected);
        }
    }

    #[test]
    fn host_start_converges_after_lease_drop_even_with_duplicated_fd() {
        let fixture = Fixture::new("host-start-dup-fd");
        let boundary = FakeSystemdBoundary::new(fixture.paths.clone());
        let (split_svc, split_link) = boundary.setup_split_systemd_baseline(&fixture);
        let protected = write_protected_business_files(&fixture);
        let config = Config::load(&fixture.paths.config_dir.join("config.json")).unwrap();
        boundary.set_crash_at(Some(CutoverCheckpoint::RewriteUnitAndCurrent));

        let active_lease = fixture.lease();
        let err = activate_with(
            &fixture.paths,
            &active_lease,
            LinuxBackend::SystemdUser,
            HOST_GENERATION,
            &config,
            &boundary,
            || Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("SIGKILL simulated"), "{err}");
        boundary.set_crash_at(None);

        let inherited_fork_fd = active_lease.clone_fd_for_test();
        assert_eq!(
            recover_interrupted_on_host_start_with(&fixture.paths, true, &boundary).unwrap(),
            LinuxHostStartAction::Proceed
        );

        drop(active_lease);
        assert_eq!(
            recover_interrupted_on_host_start_with(&fixture.paths, true, &boundary).unwrap(),
            LinuxHostStartAction::ConvergedToBaseline
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.service_unit).unwrap(),
            split_svc
        );
        assert_eq!(
            fs::read_to_string(&fixture.paths.link_unit).unwrap(),
            split_link
        );
        assert_eq!(
            fixture.current_target(),
            Path::new("generations").join(SPLIT_GENERATION)
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
            ResumeOutcome::RolledBack
        );
        assert_protected_business_files_untouched(&fixture, &protected);
        drop(inherited_fork_fd);
    }

    #[test]
    fn interrupted_cutover_convergence_failure_reports_blocked_state_not_half_migrated() {
        // Subcase A: tampered/corrupt backup fails closed and leaves journal blocked.
        let fixture = Fixture::new("fail-backup");
        let boundary = FakeSystemdBoundary::new(fixture.paths.clone());
        boundary.setup_split_systemd_baseline(&fixture);
        let protected = write_protected_business_files(&fixture);
        let config = Config::load(&fixture.paths.config_dir.join("config.json")).unwrap();
        boundary.set_crash_at(Some(CutoverCheckpoint::RewriteUnitAndCurrent));
        {
            let lease = fixture.lease();
            let _ = activate_with(
                &fixture.paths,
                &lease,
                LinuxBackend::SystemdUser,
                HOST_GENERATION,
                &config,
                &boundary,
                || Ok(()),
            )
            .unwrap_err();
        }
        let migration_id = boundary.state.borrow().guardian_armed_ids[0].clone();
        boundary.set_crash_at(None);
        let backup_path =
            migration_journal::linux_backup_path(&fixture.paths.config_dir, &migration_id);
        fs::write(&backup_path, b"tampered-backup").unwrap();

        let guardian_err =
            run_cutover_guardian_with(&fixture.paths, &migration_id, &boundary).unwrap_err();
        assert!(
            guardian_err.contains("invalid Linux migration backup"),
            "{guardian_err}"
        );
        let host_err =
            recover_interrupted_on_host_start_with(&fixture.paths, true, &boundary).unwrap_err();
        assert!(
            host_err.contains("invalid Linux migration backup"),
            "{host_err}"
        );
        let summary = migration_journal::probe_doctor_summary(&fixture.paths.config_dir);
        assert_eq!(summary.resume_status, Some("blocked"));
        assert_eq!(
            summary.reason,
            Some("interrupted_during_destructive_cutover")
        );
        assert_protected_business_files_untouched(&fixture, &protected);

        // Subcase B: restore itself fails mid-way (e.g. systemctl failure during enable) -> RollingBack reported blocked.
        let fixture_b = Fixture::new("fail-restore");
        let boundary_b = FakeSystemdBoundary::new(fixture_b.paths.clone());
        boundary_b.setup_split_systemd_baseline(&fixture_b);
        let protected_b = write_protected_business_files(&fixture_b);
        let config_b = Config::load(&fixture_b.paths.config_dir.join("config.json")).unwrap();
        boundary_b.set_crash_at(Some(CutoverCheckpoint::RewriteUnitAndCurrent));
        {
            let lease = fixture_b.lease();
            let _ = activate_with(
                &fixture_b.paths,
                &lease,
                LinuxBackend::SystemdUser,
                HOST_GENERATION,
                &config_b,
                &boundary_b,
                || Ok(()),
            )
            .unwrap_err();
        }
        let migration_id_b = boundary_b.state.borrow().guardian_armed_ids[0].clone();
        boundary_b.set_crash_at(None);
        boundary_b.state.borrow_mut().fail_next_systemctl = Some((
            "daemon-reload".to_owned(),
            "simulated systemd failure during recovery".to_owned(),
        ));
        let restore_err =
            run_cutover_guardian_with(&fixture_b.paths, &migration_id_b, &boundary_b).unwrap_err();
        assert!(
            restore_err.contains("simulated systemd failure during recovery"),
            "{restore_err}"
        );
        let summary_b = migration_journal::probe_doctor_summary(&fixture_b.paths.config_dir);
        assert_eq!(summary_b.resume_status, Some("blocked"));
        assert_eq!(summary_b.reason, Some("migration_rollback_interrupted"));
        assert_protected_business_files_untouched(&fixture_b, &protected_b);
    }

    #[test]
    fn cutover_survives_service_stop_only_after_escaping_service_cgroup() {
        let fixture = Fixture::new("v11-cgroup");
        let boundary = FakeSystemdBoundary::new(fixture.paths.clone());
        boundary.setup_split_systemd_baseline(&fixture);
        let config = Config {
            edge_device_id: Some(ENROLLED_DEVICE.to_owned()),
            ..Config::default()
        };
        config
            .save(&fixture.paths.config_dir.join("config.json"))
            .unwrap();

        // Inside herdr-mcp.service cgroup without escape, stopping herdr-mcp.service kills caller.
        boundary.state.borrow_mut().caller_in_service_cgroup = true;
        {
            let lease = fixture.lease();
            let err = activate_with(
                &fixture.paths,
                &lease,
                LinuxBackend::SystemdUser,
                HOST_GENERATION,
                &config,
                &boundary,
                || Ok(()),
            )
            .unwrap_err();
            assert!(err.contains("V11 SIGTERM/SIGKILL"), "{err}");
        }

        // Once escaped to a sibling scope (outside herdr-mcp.service), recovery & cutover succeed.
        boundary.state.borrow_mut().caller_in_service_cgroup = false;
        let migration_id = boundary.state.borrow().guardian_armed_ids[0].clone();
        run_cutover_guardian_with(&fixture.paths, &migration_id, &boundary).unwrap();
        let lease = fixture.lease();
        activate_with(
            &fixture.paths,
            &lease,
            LinuxBackend::SystemdUser,
            HOST_GENERATION,
            &config,
            &boundary,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            installed_layout(&fixture.paths).unwrap(),
            ServiceLayout::SingleHostV1
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fixture.paths.config_dir).outcome,
            ResumeOutcome::AlreadyCommitted
        );
    }
}
