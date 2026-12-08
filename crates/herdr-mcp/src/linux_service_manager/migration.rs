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
    fn capture(
        paths: &LinuxPaths,
        backend: LinuxBackend,
        enrolled_device: Option<String>,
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
                            service_shape(installed_layout(paths)?).0,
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
                (unit_owner(paths, false)?, unit_owner(paths, true)?)
            }
            LinuxBackend::DetachedProcess => {
                if files[3].is_some() || files[4].is_some() {
                    return Err("Linux detached install has systemd unit files".into());
                }
                (
                    (owner_pid(paths, backend, false)?, false),
                    (owner_pid(paths, backend, true)?, false),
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

    fn restore(
        &self,
        paths: &LinuxPaths,
        backend: LinuxBackend,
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
        stop_owner(paths, backend, true)?;
        stop_owner(paths, backend, false)?;
        if backend == LinuxBackend::SystemdUser {
            for (link, unit, path) in [
                (true, LINK_UNIT, &paths.link_unit),
                (false, SERVICE_UNIT, &paths.service_unit),
            ] {
                if read_artifact(path)?.is_some() && unit_owner(paths, link)?.1 {
                    systemctl(&["disable", unit])?;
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
            systemctl(&["daemon-reload"])?;
            if self.service_enabled {
                systemctl(&["enable", SERVICE_UNIT])?;
            }
            if self.link_enabled {
                systemctl(&["enable", LINK_UNIT])?;
            }
        }
        if self.service_active {
            start_owner(paths, backend, false)?;
            wait_for_health(paths)?;
        }
        if self.link_active {
            start_owner(paths, backend, true)?;
            if backend == LinuxBackend::SystemdUser {
                wait_for_unit_active(LINK_UNIT, HEALTH_BUDGET)?;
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

fn abort(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    journal: &MigrationJournal,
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
        snapshot.restore(paths, backend, || Ok(()))?;
    }
    executor::linux_abort_state(lease, id, true)
}

pub(super) fn recover_interrupted(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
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
    abort(paths, lease, &journal)
}

fn cutover<T>(
    paths: &LinuxPaths,
    lease: &ServiceMutationLease,
    before: &Snapshot,
    target: &str,
    mode: HostOwnerMode,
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
        let persisted = migration_journal::inspect_resume_state(&paths.config_dir)
            .journal
            .ok_or_else(|| format!("{error}; cannot verify migration commit state"))?;
        if persisted.journal.cutover_committed {
            return Err(error);
        }
        return match abort(paths, lease, &persisted.journal) {
            Ok(()) => Err(format!("{error}; restored prior Linux owner topology")),
            Err(recovery) => Err(format!(
                "{error}; Linux recovery remains pending: {recovery}"
            )),
        };
    }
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
    let source_layout = installed_layout(paths)?;
    let before = Snapshot::capture(paths, backend, config.edge_device_id.clone())?;
    let require_link = config.edge_device_id.is_some()
        && (before.link_active
            || before
                .generation()
                .and_then(|generation| verified_host(paths, backend, generation))
                .is_some_and(|health| {
                    health["single_host"]["subsystems"]["link"]["state"] == "ready"
                }));
    let target = paths.generations_dir.join(generation);
    file_sha256(&target.join("herdr-mcp"))?;
    if source_layout == ServiceLayout::SingleHostV1 {
        prove_external_link_absent(paths)?;
    }
    let layout = ServiceLayout::SingleHostV1;
    let unit = (backend == LinuxBackend::SystemdUser)
        .then(|| service_unit_contents(paths, generation, layout))
        .transpose()?;
    let execute = || {
        stop_owner(paths, backend, true)?;
        if backend == LinuxBackend::SystemdUser && read_artifact(&paths.link_unit)?.is_some() {
            systemctl(&["disable", LINK_UNIT])?;
        }
        prove_external_link_absent(paths)?;
        stop_owner(paths, backend, false)?;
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
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", SERVICE_UNIT])?;
        }
        start_owner(paths, backend, false)?;
        wait_for_host(paths, backend, generation, require_link)?;
        remove_regular_if_exists(&paths.link_unit)?;
        if backend == LinuxBackend::SystemdUser {
            systemctl(&["daemon-reload"])?;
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
        return cutover(
            paths,
            lease,
            &before,
            generation,
            HostOwnerMode::SeparateLinuxOwners,
            execute,
        );
    }
    execute().map_err(|error| match before.restore(paths, backend, || Ok(())) {
        Ok(()) => format!("{error}; restored previous Linux service"),
        Err(restore) => format!("{error}; Linux service restoration failed: {restore}"),
    })
}

pub(super) fn reverse(paths: &LinuxPaths, lease: &ServiceMutationLease) -> Result<(), String> {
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
    prove_external_link_absent(paths)?;
    let before = Snapshot::capture(paths, backend, enrolled)?;
    cutover(
        paths,
        lease,
        &before,
        &forward.rollback.previous_generation,
        HostOwnerMode::SingleHost,
        || {
            split.restore(paths, backend, || {
                if owner_pid(paths, backend, false)?.is_some() != split.service_active
                    || owner_pid(paths, backend, true)?.is_some() != split.link_active
                {
                    return Err("restored split owners do not match the migration backup".into());
                }
                Ok(())
            })
        },
    )
}
