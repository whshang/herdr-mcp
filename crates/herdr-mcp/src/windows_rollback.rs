use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(crate) const WINDOWS_ROLLBACK_SCHEMA: u32 = 2;
pub(crate) const WINDOWS_ROLLBACK_FILE: &str = "windows-rollback.json";
pub(crate) const MAX_WINDOWS_ROLLBACK_BYTES: u64 = 4 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowsRollbackRecord {
    pub(crate) schema_version: u32,
    pub(crate) previous_generation: String,
    pub(crate) previous_startup_shortcut: bool,
    pub(crate) previous_legacy_run: bool,
    pub(crate) previous_link_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsRollbackPlan {
    pub(crate) current_generation: String,
    pub(crate) current_binary: PathBuf,
    pub(crate) current_sha256: String,
    pub(crate) target_binary: PathBuf,
    pub(crate) target_sha256: String,
    pub(crate) record: WindowsRollbackRecord,
}

pub(crate) fn valid_windows_generation_id(value: &str) -> bool {
    value.starts_with("rust-")
        && value.len() > 5
        && value.len() <= 64
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(crate) fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn file_sha256(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    let mut file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot hash {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn is_activated_generation_record(
    record: &crate::state_store::RuntimeGenerationRecord,
) -> bool {
    matches!(record.state.as_str(), "active" | "previous" | "rolled_back")
        && record.activated_at.is_some()
}

fn verify_generation_binary_for_record(
    generations_dir: &Path,
    generation_id: &str,
    role: &str,
    record: &crate::state_store::RuntimeGenerationRecord,
) -> Result<(PathBuf, String), String> {
    if !is_activated_generation_record(record) {
        return Err(format!(
            "Windows {role} generation {generation_id} has never been activated in generation ledger (state={})",
            record.state
        ));
    }
    if !valid_sha256_hex(&record.sha256) {
        return Err(format!(
            "Windows {role} generation {generation_id} has invalid SHA-256 in generation ledger"
        ));
    }
    let binary = generations_dir.join(generation_id).join("herdr-mcp.exe");
    let meta = fs::symlink_metadata(&binary).map_err(|_| {
        format!(
            "Windows {role} generation {generation_id} is not installed under runtime/generations"
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "Windows {role} binary is not a regular file: {}",
            binary.display()
        ));
    }
    let actual_sha = file_sha256(&binary)?;
    if actual_sha != record.sha256 {
        return Err(format!(
            "Windows {role} binary {} failed SHA-256 verification against generation ledger",
            binary.display()
        ));
    }
    Ok((binary, record.sha256.clone()))
}

pub(crate) fn verify_generation_binary_against_ledger(
    config_dir: &Path,
    generations_dir: &Path,
    generation_id: &str,
    role: &str,
) -> Result<(PathBuf, String), String> {
    if !valid_windows_generation_id(generation_id) {
        return Err(format!("invalid Windows {role} generation id"));
    }
    let record = crate::state_store::read_runtime_generation_readonly(config_dir, generation_id)?
        .ok_or_else(|| {
        format!("Windows {role} generation {generation_id} is missing from generation ledger")
    })?;
    verify_generation_binary_for_record(generations_dir, generation_id, role, &record)
}

fn verify_pre_ledger_generation(
    generations_dir: &Path,
    current_binary: &Path,
    prev: &str,
) -> Result<(PathBuf, String), String> {
    let prev_bin = generations_dir.join(prev).join("herdr-mcp.exe");
    let prev_sha = file_sha256(&prev_bin)?;
    if prev != format!("rust-{}", &prev_sha[..16]) {
        return Err(format!(
            "Windows previous generation {prev} is missing from generation ledger"
        ));
    }
    let active_sha = file_sha256(current_binary).map_err(|error| {
        format!(
            "cannot adopt Windows previous generation {prev}: active binary {} is missing or unreadable ({error})",
            current_binary.display()
        )
    })?;
    if active_sha != prev_sha {
        return Err(format!(
            "Windows active binary does not match previous generation {prev}"
        ));
    }
    Ok((prev_bin, prev_sha))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_single_host_install_ledger(
    config_dir: &Path,
    generations_dir: &Path,
    current_binary: &Path,
    generation_id: &str,
    generation_binary: &Path,
    sha: &str,
    previous_generation: Option<&str>,
    now_ms: i64,
) -> Result<Option<String>, String> {
    let mut store = crate::state_store::StateStore::open_in_dir(config_dir, "state")?;
    if let Some(existing) = store.runtime_generation(generation_id)?
        && existing.sha256 != sha
    {
        return Err(format!(
            "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
        ));
    }
    let previous_generation_sha = if let Some(prev) = previous_generation {
        if !valid_windows_generation_id(prev) {
            return Err("invalid Windows previous generation id".to_owned());
        }
        if let Some(existing_prev) = store.runtime_generation(prev)? {
            if !is_activated_generation_record(&existing_prev) {
                return Err(format!(
                    "Windows previous generation {prev} has never been activated in generation ledger (state={})",
                    existing_prev.state
                ));
            }
            if !valid_sha256_hex(&existing_prev.sha256) {
                return Err(format!(
                    "Windows previous generation {prev} has invalid SHA-256 in generation ledger"
                ));
            }
            Some(existing_prev.sha256)
        } else {
            if store.active_runtime_generation()?.is_some() {
                return Err(format!(
                    "Windows previous generation {prev} is missing from generation ledger"
                ));
            }
            let (prev_bin, prev_sha) =
                verify_pre_ledger_generation(generations_dir, current_binary, prev)?;
            store.stage_runtime_generation(
                prev,
                &prev_bin.to_string_lossy(),
                &prev_sha,
                "windows-adopt",
                now_ms,
            )?;
            store.activate_runtime_generation(prev, now_ms)?;
            Some(prev_sha)
        }
    } else {
        None
    };
    store.stage_runtime_generation(
        generation_id,
        &generation_binary.to_string_lossy(),
        sha,
        "service-install",
        now_ms,
    )?;
    Ok(previous_generation_sha)
}

pub(crate) fn verify_split_migration_previous_generation(
    config_dir: &Path,
    generations_dir: &Path,
    current_binary: &Path,
    generation_id: &str,
    sha: &str,
    previous_generation: &str,
) -> Result<String, String> {
    if !valid_windows_generation_id(previous_generation) {
        return Err("invalid Windows previous generation id".to_owned());
    }
    if let Some(existing) =
        crate::state_store::read_runtime_generation_readonly(config_dir, generation_id)?
        && existing.sha256 != sha
    {
        return Err(format!(
            "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
        ));
    }
    if let Some(record) =
        crate::state_store::read_runtime_generation_readonly(config_dir, previous_generation)?
    {
        let (_, verified_sha) = verify_generation_binary_for_record(
            generations_dir,
            previous_generation,
            "previous",
            &record,
        )?;
        Ok(verified_sha)
    } else {
        let (_, prev_sha) =
            verify_pre_ledger_generation(generations_dir, current_binary, previous_generation)?;
        Ok(prev_sha)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_split_migration_ledger_for_cutover(
    config_dir: &Path,
    generations_dir: &Path,
    generation_id: &str,
    generation_binary: &Path,
    sha: &str,
    previous_generation: Option<&str>,
    previous_generation_sha: Option<&str>,
    now_ms: i64,
) -> Result<(), String> {
    let mut store = crate::state_store::StateStore::open_in_dir(config_dir, "state")?;
    if let Some(existing) = store.runtime_generation(generation_id)?
        && existing.sha256 != sha
    {
        return Err(format!(
            "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
        ));
    }
    if let (Some(prev), Some(prev_sha)) = (previous_generation, previous_generation_sha)
        && store.runtime_generation(prev)?.is_none()
    {
        let prev_bin = generations_dir.join(prev).join("herdr-mcp.exe");
        store.stage_runtime_generation(
            prev,
            &prev_bin.to_string_lossy(),
            prev_sha,
            "windows-adopt",
            now_ms,
        )?;
        store.activate_runtime_generation(prev, now_ms)?;
    }
    store.stage_runtime_generation(
        generation_id,
        &generation_binary.to_string_lossy(),
        sha,
        "service-install",
        now_ms,
    )?;
    store.activate_runtime_generation(generation_id, now_ms)
}

pub(crate) fn sync_ledger_active_generation_for_restore_split(
    config_dir: &Path,
    target_generation: &str,
    target_binary: &Path,
    target_sha: &str,
    now_ms: i64,
) -> Result<(), String> {
    let mut store = crate::state_store::StateStore::open_in_dir(config_dir, "state")?;
    if let Some(existing) = store.runtime_generation(target_generation)? {
        if existing.sha256 != target_sha {
            return Err(format!(
                "Windows split restore target {target_generation} failed SHA-256 verification against generation ledger"
            ));
        }
    } else {
        store.stage_runtime_generation(
            target_generation,
            &target_binary.to_string_lossy(),
            target_sha,
            "windows-restore-split",
            now_ms,
        )?;
    }
    store.activate_runtime_generation(target_generation, now_ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowsLinkRecoveryPlan {
    pub(crate) reconcile_link: bool,
    pub(crate) verify_link_ready: bool,
}

pub(crate) fn host_link_configured_for_config(
    config: &crate::config::Config,
    env_map: &std::collections::HashMap<String, String>,
) -> bool {
    crate::link::run::host_edge_config_present(config, env_map)
}

pub(crate) fn plan_link_recovery(
    previous_link_enabled: bool,
    effective_host_link_configured: bool,
) -> WindowsLinkRecoveryPlan {
    WindowsLinkRecoveryPlan {
        reconcile_link: previous_link_enabled || effective_host_link_configured,
        verify_link_ready: effective_host_link_configured,
    }
}

pub(crate) fn rollback_generation_after_install(
    previous_generation: Option<&str>,
    installed_generation: &str,
) -> Option<String> {
    let previous = previous_generation?;
    (valid_windows_generation_id(previous) && previous != installed_generation)
        .then(|| previous.to_owned())
}

fn encode_validated_record(record: &WindowsRollbackRecord) -> Result<Vec<u8>, String> {
    if record.schema_version != WINDOWS_ROLLBACK_SCHEMA {
        return Err("invalid Windows rollback record schema version".to_owned());
    }
    if !valid_windows_generation_id(&record.previous_generation) {
        return Err("invalid Windows rollback target generation id".to_owned());
    }
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| format!("cannot encode Windows rollback record: {error}"))?;
    if bytes.len() as u64 > MAX_WINDOWS_ROLLBACK_BYTES {
        return Err("Windows rollback record exceeds size limit".to_owned());
    }
    Ok(bytes)
}

fn ensure_regular_non_symlink_target(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(format!(
            "Windows rollback record must be a regular file: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect Windows rollback record {}: {error}",
            path.display()
        )),
    }
}

#[derive(Debug)]
pub(crate) struct StagedRollbackRecord {
    target_path: PathBuf,
    temp_path: PathBuf,
    committed: bool,
}

impl StagedRollbackRecord {
    pub(crate) fn stage(
        target_path: &Path,
        record: &WindowsRollbackRecord,
    ) -> Result<Self, String> {
        let bytes = encode_validated_record(record)?;
        let parent = target_path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", target_path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        ensure_regular_non_symlink_target(target_path)?;

        let mut random = [0u8; 8];
        getrandom::fill(&mut random)
            .map_err(|error| format!("cannot generate rollback temp suffix: {error}"))?;
        let temp_path = parent.join(format!(
            ".{}.tmp-{}-{:x}",
            target_path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or("windows-rollback.json"),
            std::process::id(),
            u64::from_le_bytes(random)
        ));

        #[cfg(unix)]
        let opened = {
            use std::os::unix::fs::OpenOptionsExt;

            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp_path)
        };
        #[cfg(not(unix))]
        let opened = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path);

        let mut file =
            opened.map_err(|error| format!("cannot stage {}: {error}", temp_path.display()))?;
        let staged = Self {
            target_path: target_path.to_path_buf(),
            temp_path: temp_path.clone(),
            committed: false,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot chmod {}: {error}", temp_path.display()))?;
        }
        file.write_all(&bytes)
            .map_err(|error| format!("cannot write {}: {error}", temp_path.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", temp_path.display()))?;
        drop(file);
        Ok(staged)
    }

    pub(crate) fn commit(mut self) -> Result<(), String> {
        ensure_regular_non_symlink_target(&self.target_path)?;
        fs::rename(&self.temp_path, &self.target_path).map_err(|error| {
            format!(
                "cannot replace Windows rollback record {}: {error}",
                self.target_path.display()
            )
        })?;
        self.committed = true;
        if let Some(parent) = self.target_path.parent() {
            crate::service_manager::sync_dir(parent)?;
        }
        Ok(())
    }
}

impl Drop for StagedRollbackRecord {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

#[cfg(test)]
pub(crate) fn write_rollback_record(
    path: &Path,
    record: &WindowsRollbackRecord,
) -> Result<(), String> {
    StagedRollbackRecord::stage(path, record)?.commit()
}

pub(crate) fn read_rollback_record(path: &Path) -> Result<Option<WindowsRollbackRecord>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect Windows rollback record {}: {error}",
                path.display()
            ));
        }
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_WINDOWS_ROLLBACK_BYTES
    {
        return Err(format!(
            "Windows rollback record is not a bounded regular file: {}",
            path.display()
        ));
    }
    let bytes = fs::read(path).map_err(|error| {
        format!(
            "cannot read Windows rollback record {}: {error}",
            path.display()
        )
    })?;
    let record: WindowsRollbackRecord = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid Windows rollback record: {error}"))?;
    if record.schema_version != WINDOWS_ROLLBACK_SCHEMA
        || !valid_windows_generation_id(&record.previous_generation)
    {
        return Err("invalid Windows rollback record fields".to_owned());
    }
    Ok(Some(record))
}

pub(crate) fn plan_windows_rollback(
    config_dir: &Path,
    record: Option<WindowsRollbackRecord>,
    current_generation: Option<&str>,
    generations_dir: &Path,
    has_legacy_split_records: bool,
    has_committed_split_cutover: bool,
) -> Result<WindowsRollbackPlan, String> {
    if has_legacy_split_records {
        return Err(
            "Windows service rollback requires an installed Windows single host".to_owned(),
        );
    }
    let Some(record) = record else {
        if has_committed_split_cutover {
            return Err(
                "Windows service rollback has no recorded previous single-host generation; to reverse the committed split-to-host migration, run `herdr-mcp service rollback --restore-split`"
                    .to_owned(),
            );
        }
        return Err(
            "Windows service rollback has no recorded previous generation; install a new generation first"
                .to_owned(),
        );
    };
    if !valid_windows_generation_id(&record.previous_generation) {
        return Err("invalid previous generation in Windows rollback record".to_owned());
    }
    let current = current_generation
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    if !valid_windows_generation_id(current) {
        return Err("invalid Windows runtime/current generation marker".to_owned());
    }
    if current == record.previous_generation {
        return Err(format!(
            "Windows rollback target {} is already runtime/current",
            record.previous_generation
        ));
    }
    let (target_binary, target_sha256) = verify_generation_binary_against_ledger(
        config_dir,
        generations_dir,
        &record.previous_generation,
        "rollback target",
    )?;
    let (current_binary, current_sha256) =
        verify_generation_binary_against_ledger(config_dir, generations_dir, current, "current")?;
    Ok(WindowsRollbackPlan {
        current_generation: current.to_owned(),
        current_binary,
        current_sha256,
        target_binary,
        target_sha256,
        record,
    })
}

pub(crate) fn generation_rollback_available(
    config_dir: &Path,
    rollback_record_path: &Path,
    current_generation: Option<&str>,
    generations_dir: &Path,
    has_legacy_split_records: bool,
) -> bool {
    let Ok(Some(record)) = read_rollback_record(rollback_record_path) else {
        return false;
    };
    plan_windows_rollback(
        config_dir,
        Some(record),
        current_generation,
        generations_dir,
        has_legacy_split_records,
        false,
    )
    .is_ok()
}

pub(crate) trait WindowsRollbackOps {
    fn capture_current_record(
        &mut self,
        current_generation: &str,
    ) -> Result<WindowsRollbackRecord, String>;

    fn stage_record(
        &mut self,
        path: &Path,
        record: &WindowsRollbackRecord,
    ) -> Result<StagedRollbackRecord, String> {
        StagedRollbackRecord::stage(path, record)
    }

    fn commit_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String> {
        staged.commit()
    }

    fn apply_generation(
        &mut self,
        generation: &str,
        expected_sha256: &str,
        record: &WindowsRollbackRecord,
    ) -> Result<(), String>;

    fn activate_ledger_generation(&mut self, generation: &str) -> Result<(), String>;
}

pub(crate) fn execute_rollback_transaction(
    config_dir: &Path,
    rollback_record_path: &Path,
    current_generation: Option<&str>,
    generations_dir: &Path,
    has_legacy_split_records: bool,
    has_committed_split_cutover: bool,
    ops: &mut dyn WindowsRollbackOps,
) -> Result<WindowsRollbackPlan, String> {
    let record = read_rollback_record(rollback_record_path)?;
    let plan = plan_windows_rollback(
        config_dir,
        record,
        current_generation,
        generations_dir,
        has_legacy_split_records,
        has_committed_split_cutover,
    )?;

    let current_record = ops.capture_current_record(&plan.current_generation)?;
    let staged = ops.stage_record(rollback_record_path, &current_record)?;

    let cutover = (|| -> Result<(), String> {
        ops.apply_generation(
            &plan.record.previous_generation,
            &plan.target_sha256,
            &plan.record,
        )?;
        ops.activate_ledger_generation(&plan.record.previous_generation)?;
        ops.commit_record(staged)?;
        Ok(())
    })();

    if let Err(error) = cutover {
        let restore_result = ops
            .apply_generation(
                &plan.current_generation,
                &plan.current_sha256,
                &current_record,
            )
            .and_then(|()| ops.activate_ledger_generation(&plan.current_generation));
        return match restore_result {
            Ok(()) => Err(format!(
                "Windows service rollback to {} failed and the previous active generation {} was restored: {error}",
                plan.record.previous_generation, plan.current_generation
            )),
            Err(restore_error) => Err(format!(
                "Windows service rollback to {} failed ({error}); failed to restore previous active generation {}: {restore_error}",
                plan.record.previous_generation, plan.current_generation
            )),
        };
    }

    Ok(plan)
}

pub(crate) fn restore_artifact_bytes<'a, I>(artifacts: I) -> Result<(), String>
where
    I: IntoIterator<Item = (&'a Path, &'a Option<Vec<u8>>)>,
{
    for (path, contents) in artifacts {
        match contents {
            Some(bytes) => {
                if let Ok(meta) = fs::symlink_metadata(path) {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Windows rollback artifact must not be a symlink: {}",
                            path.display()
                        ));
                    }
                    if meta.is_file() && fs::read(path).is_ok_and(|existing| existing == *bytes) {
                        continue;
                    }
                }
                crate::service_manager::atomic_write_fsynced(path, bytes, 0o600)?;
            }
            None => match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(format!(
                        "Windows rollback artifact must not be a symlink: {}",
                        path.display()
                    ));
                }
                Ok(_) => {
                    fs::remove_file(path).map_err(|error| {
                        format!(
                            "cannot remove Windows rollback artifact {}: {error}",
                            path.display()
                        )
                    })?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot inspect Windows rollback artifact {}: {error}",
                        path.display()
                    ));
                }
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_store::StateStore;

    fn unique_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-win-rollback-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn sample_record(previous_generation: &str) -> WindowsRollbackRecord {
        WindowsRollbackRecord {
            schema_version: WINDOWS_ROLLBACK_SCHEMA,
            previous_generation: previous_generation.to_owned(),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: true,
        }
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    struct LedgerFixture {
        root: PathBuf,
        config_dir: PathBuf,
        generations_dir: PathBuf,
        rollback_path: PathBuf,
        prev_gen: String,
        prev_bytes: Vec<u8>,
        prev_sha: String,
        curr_gen: String,
        curr_bytes: Vec<u8>,
        curr_sha: String,
    }

    impl LedgerFixture {
        fn new(label: &str) -> Self {
            let root = unique_dir(label);
            let config_dir = root.join("config");
            let runtime_dir = config_dir.join("runtime");
            let generations_dir = runtime_dir.join("generations");
            fs::create_dir_all(&generations_dir).unwrap();

            let prev_bytes = b"previous-exe-bytes".to_vec();
            let curr_bytes = b"current-exe-bytes".to_vec();
            let prev_sha = sha256_bytes(&prev_bytes);
            let curr_sha = sha256_bytes(&curr_bytes);
            let prev_gen = format!("rust-{}", &prev_sha[..16]);
            let curr_gen = format!("rust-{}", &curr_sha[..16]);

            let prev_dir = generations_dir.join(&prev_gen);
            let curr_dir = generations_dir.join(&curr_gen);
            fs::create_dir_all(&prev_dir).unwrap();
            fs::create_dir_all(&curr_dir).unwrap();
            let prev_bin = prev_dir.join("herdr-mcp.exe");
            let curr_bin = curr_dir.join("herdr-mcp.exe");
            fs::write(&prev_bin, &prev_bytes).unwrap();
            fs::write(&curr_bin, &curr_bytes).unwrap();

            let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
            store
                .stage_runtime_generation(
                    &prev_gen,
                    &prev_bin.to_string_lossy(),
                    &prev_sha,
                    "service-install",
                    10,
                )
                .unwrap();
            store.activate_runtime_generation(&prev_gen, 11).unwrap();
            store
                .stage_runtime_generation(
                    &curr_gen,
                    &curr_bin.to_string_lossy(),
                    &curr_sha,
                    "service-install",
                    20,
                )
                .unwrap();
            store.activate_runtime_generation(&curr_gen, 21).unwrap();
            assert_eq!(
                store.runtime_generation(&prev_gen).unwrap().unwrap().sha256,
                prev_sha
            );
            assert!(store.runtime_generation("rust-missing").unwrap().is_none());
            drop(store);

            let rollback_path = runtime_dir.join(WINDOWS_ROLLBACK_FILE);
            write_rollback_record(&rollback_path, &sample_record(&prev_gen)).unwrap();

            Self {
                root,
                config_dir,
                generations_dir,
                rollback_path,
                prev_gen,
                prev_bytes,
                prev_sha,
                curr_gen,
                curr_bytes,
                curr_sha,
            }
        }
    }

    impl Drop for LedgerFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct MockRollbackOps {
        config_dir: PathBuf,
        current_record: WindowsRollbackRecord,
        captured: usize,
        applied: Vec<(String, String, WindowsRollbackRecord)>,
        fail_stage: Option<String>,
        fail_commit: Option<String>,
        fail_apply_for: Option<(String, String)>,
        fail_activate_for: Option<(String, String)>,
    }

    impl MockRollbackOps {
        fn new(config_dir: &Path, current_record: WindowsRollbackRecord) -> Self {
            Self {
                config_dir: config_dir.to_path_buf(),
                current_record,
                captured: 0,
                applied: Vec::new(),
                fail_stage: None,
                fail_commit: None,
                fail_apply_for: None,
                fail_activate_for: None,
            }
        }
    }

    impl WindowsRollbackOps for MockRollbackOps {
        fn capture_current_record(
            &mut self,
            current_generation: &str,
        ) -> Result<WindowsRollbackRecord, String> {
            self.captured += 1;
            assert_eq!(self.current_record.previous_generation, current_generation);
            Ok(self.current_record.clone())
        }

        fn stage_record(
            &mut self,
            path: &Path,
            record: &WindowsRollbackRecord,
        ) -> Result<StagedRollbackRecord, String> {
            if let Some(err) = &self.fail_stage {
                return Err(err.clone());
            }
            StagedRollbackRecord::stage(path, record)
        }

        fn commit_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String> {
            if let Some(err) = &self.fail_commit {
                drop(staged);
                return Err(err.clone());
            }
            staged.commit()
        }

        fn apply_generation(
            &mut self,
            generation: &str,
            expected_sha256: &str,
            record: &WindowsRollbackRecord,
        ) -> Result<(), String> {
            self.applied.push((
                generation.to_owned(),
                expected_sha256.to_owned(),
                record.clone(),
            ));
            if let Some((fail_gen, err)) = &self.fail_apply_for
                && fail_gen == generation
            {
                return Err(err.clone());
            }
            Ok(())
        }

        fn activate_ledger_generation(&mut self, generation: &str) -> Result<(), String> {
            if let Some((fail_gen, err)) = &self.fail_activate_for
                && fail_gen == generation
            {
                return Err(err.clone());
            }
            let mut store = StateStore::open_in_dir(&self.config_dir, "state")?;
            store.activate_runtime_generation(generation, 100)
        }
    }

    #[test]
    fn rollback_generation_after_install_tracks_only_changed_valid_previous_generation() {
        assert_eq!(
            rollback_generation_after_install(
                Some("rust-0123456789abcdef"),
                "rust-fedcba9876543210"
            ),
            Some("rust-0123456789abcdef".to_owned())
        );
        assert_eq!(
            rollback_generation_after_install(
                Some("rust-fedcba9876543210"),
                "rust-fedcba9876543210"
            ),
            None
        );
        assert_eq!(
            rollback_generation_after_install(None, "rust-fedcba9876543210"),
            None
        );
        for invalid in ["", "rust-", "rust-../etc", "node-123", "rust-bad/slash"] {
            assert_eq!(
                rollback_generation_after_install(Some(invalid), "rust-fedcba9876543210"),
                None,
                "invalid id {invalid} must be rejected"
            );
        }
    }

    #[test]
    fn rollback_record_round_trips_and_rejects_tampered_unknown_or_oversized_files() {
        let root = unique_dir("record-rt");
        let path = root.join(WINDOWS_ROLLBACK_FILE);
        assert_eq!(read_rollback_record(&path).unwrap(), None);

        let record = sample_record("rust-0123456789abcdef");
        write_rollback_record(&path, &record).unwrap();
        assert_eq!(read_rollback_record(&path).unwrap(), Some(record));

        fs::write(&path, b"{not json").unwrap();
        assert!(read_rollback_record(&path).is_err());

        // Legacy / tampered unknown raw-byte or command fields must be rejected.
        for tampered in [
            r#"{"schema_version":1,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_run_value":"calc.exe","previous_link_enabled":false}"#,
            r#"{"schema_version":2,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false,"startup_shortcut_bytes":[1,2,3]}"#,
            r#"{"schema_version":2,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false,"previous_run_value":"evil"}"#,
            r#"{"schema_version":2,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false,"runtime_control_bytes":null}"#,
            r#"{"schema_version":99,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false}"#,
            r#"{"schema_version":2,"previous_generation":"../bad","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false}"#,
        ] {
            fs::write(&path, tampered).unwrap();
            assert!(
                read_rollback_record(&path).is_err(),
                "tampered record must be rejected: {tampered}"
            );
        }

        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_WINDOWS_ROLLBACK_BYTES + 1).unwrap();
        assert!(read_rollback_record(&path).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn rollback_record_rejects_symlink() {
        let root = unique_dir("record-symlink");
        let target = root.join("real.json");
        let link = root.join(WINDOWS_ROLLBACK_FILE);
        write_rollback_record(&target, &sample_record("rust-0123456789abcdef")).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = read_rollback_record(&link).unwrap_err();
        assert!(err.contains("not a bounded regular file"), "{err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_windows_rollback_accepts_valid_ledger_verified_generations() {
        let fx = LedgerFixture::new("plan-ok");
        let record = sample_record(&fx.prev_gen);
        let plan = plan_windows_rollback(
            &fx.config_dir,
            Some(record.clone()),
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap();
        assert_eq!(plan.current_generation, fx.curr_gen);
        assert_eq!(plan.current_sha256, fx.curr_sha);
        assert_eq!(
            plan.target_binary,
            fx.generations_dir.join(&fx.prev_gen).join("herdr-mcp.exe")
        );
        assert_eq!(plan.target_sha256, fx.prev_sha);
        assert_eq!(plan.record, record);
        assert!(generation_rollback_available(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
        ));
    }

    #[test]
    fn plan_windows_rollback_refuses_when_no_previous_generation_or_split_hint() {
        let fx = LedgerFixture::new("plan-none");
        let err = plan_windows_rollback(
            &fx.config_dir,
            None,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.contains("no recorded previous generation"), "{err}");

        let split_err = plan_windows_rollback(
            &fx.config_dir,
            None,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            true,
        )
        .unwrap_err();
        assert!(split_err.contains("--restore-split"), "{split_err}");
    }

    #[test]
    fn plan_windows_rollback_and_availability_enforce_guards_and_ledger_hashes() {
        let fx = LedgerFixture::new("plan-guards");
        let record = sample_record(&fx.prev_gen);

        let legacy_err = plan_windows_rollback(
            &fx.config_dir,
            Some(record.clone()),
            Some(&fx.curr_gen),
            &fx.generations_dir,
            true,
            false,
        )
        .unwrap_err();
        assert!(legacy_err.contains("requires an installed Windows single host"));

        let same_err = plan_windows_rollback(
            &fx.config_dir,
            Some(record.clone()),
            Some(&fx.prev_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(same_err.contains("already runtime/current"));

        let missing_curr_err = plan_windows_rollback(
            &fx.config_dir,
            Some(record.clone()),
            None,
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(missing_curr_err.contains("generation marker is missing"));

        // Corrupt target binary -> rejected against ledger BEFORE anything stops.
        let target_exe = fx.generations_dir.join(&fx.prev_gen).join("herdr-mcp.exe");
        fs::write(&target_exe, b"tampered-target-exe").unwrap();
        let mismatch_err = plan_windows_rollback(
            &fx.config_dir,
            Some(record.clone()),
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            mismatch_err.contains("failed SHA-256 verification"),
            "{mismatch_err}"
        );
        assert!(!generation_rollback_available(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
        ));

        // Restore target, corrupt current restore binary -> rejected before stop.
        fs::write(&target_exe, &fx.prev_bytes).unwrap();
        let current_exe = fx.generations_dir.join(&fx.curr_gen).join("herdr-mcp.exe");
        fs::write(&current_exe, b"tampered-current-exe").unwrap();
        let curr_mismatch_err = plan_windows_rollback(
            &fx.config_dir,
            Some(record),
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            curr_mismatch_err.contains("failed SHA-256 verification"),
            "{curr_mismatch_err}"
        );
        assert!(!generation_rollback_available(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
        ));

        // Restore current binary, delete state.db -> rejected and never recreates state.db.
        fs::write(&current_exe, &fx.curr_bytes).unwrap();
        fs::remove_file(fx.config_dir.join("state.db")).unwrap();
        assert!(!generation_rollback_available(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
        ));
        assert!(!fx.config_dir.join("state.db").exists());
    }

    #[test]
    fn rollback_transaction_rejects_tampered_record_and_hash_mismatch_with_zero_side_effects() {
        let fx = LedgerFixture::new("tx-zero-side-effects");
        let curr_record = WindowsRollbackRecord {
            schema_version: WINDOWS_ROLLBACK_SCHEMA,
            previous_generation: fx.curr_gen.clone(),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: true,
        };

        // Tampered record with legacy raw bytes field.
        fs::write(
            &fx.rollback_path,
            format!(
                r#"{{"schema_version":2,"previous_generation":"{}","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false,"startup_shortcut_bytes":[1,2,3]}}"#,
                fx.prev_gen
            ),
        )
        .unwrap();
        let mut ops = MockRollbackOps::new(&fx.config_dir, curr_record.clone());
        let err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("invalid Windows rollback record"), "{err}");
        assert_eq!(ops.captured, 0);
        assert!(ops.applied.is_empty());

        // Restore valid record, tamper target binary.
        write_rollback_record(&fx.rollback_path, &sample_record(&fx.prev_gen)).unwrap();
        fs::write(
            fx.generations_dir.join(&fx.prev_gen).join("herdr-mcp.exe"),
            b"evil",
        )
        .unwrap();
        let err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("failed SHA-256 verification"), "{err}");
        assert_eq!(ops.captured, 0);
        assert!(ops.applied.is_empty());
    }

    #[test]
    fn rollback_transaction_handles_stage_commit_and_recovery_failures_transactionaly() {
        let fx = LedgerFixture::new("tx-failures");
        let curr_record = WindowsRollbackRecord {
            schema_version: WINDOWS_ROLLBACK_SCHEMA,
            previous_generation: fx.curr_gen.clone(),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: true,
        };

        // 1. Record stage failure -> zero switch, old record preserved.
        let mut stage_fail_ops = MockRollbackOps::new(&fx.config_dir, curr_record.clone());
        stage_fail_ops.fail_stage = Some("disk full staging rollback record".to_owned());
        let err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut stage_fail_ops,
        )
        .unwrap_err();
        assert!(err.contains("disk full staging rollback record"), "{err}");
        assert!(stage_fail_ops.applied.is_empty());
        assert_eq!(
            read_rollback_record(&fx.rollback_path)
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.prev_gen
        );

        // 2. Record commit failure -> rolls back to current generation, restores ledger, preserves old record.
        let mut commit_fail_ops = MockRollbackOps::new(&fx.config_dir, curr_record.clone());
        commit_fail_ops.fail_commit = Some("injected record rename failure".to_owned());
        let err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut commit_fail_ops,
        )
        .unwrap_err();
        assert!(err.contains("injected record rename failure"), "{err}");
        assert!(err.contains("was restored"), "{err}");
        assert_eq!(commit_fail_ops.applied.len(), 2);
        assert_eq!(commit_fail_ops.applied[0].0, fx.prev_gen);
        assert_eq!(commit_fail_ops.applied[1].0, fx.curr_gen);
        assert_eq!(
            read_rollback_record(&fx.rollback_path)
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.prev_gen
        );
        let store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            fx.curr_gen
        );
        drop(store);

        // 3. Recovery failure -> must surface both errors and never claim restored.
        let mut recovery_fail_ops = MockRollbackOps::new(&fx.config_dir, curr_record.clone());
        recovery_fail_ops.fail_apply_for = Some((
            fx.curr_gen.clone(),
            "cannot stop rollback target host".to_owned(),
        ));
        recovery_fail_ops.fail_commit = Some("injected commit failure".to_owned());
        let err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut recovery_fail_ops,
        )
        .unwrap_err();
        assert!(err.contains("injected commit failure"), "{err}");
        assert!(err.contains("cannot stop rollback target host"), "{err}");
        assert!(
            err.contains("failed to restore previous active generation"),
            "{err}"
        );
        assert!(!err.contains("was restored"), "{err}");

        // 4. Happy path -> switches generation, updates ledger, swaps record.
        let mut ok_ops = MockRollbackOps::new(&fx.config_dir, curr_record);
        let plan = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut ok_ops,
        )
        .unwrap();
        assert_eq!(plan.record.previous_generation, fx.prev_gen);
        assert_eq!(
            read_rollback_record(&fx.rollback_path)
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.curr_gen
        );
        let store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            fx.prev_gen
        );
    }

    #[test]
    fn restore_artifact_bytes_restores_removes_and_skips_identical() {
        let root = unique_dir("restore-bytes");
        let keep_same = root.join("same.txt");
        let overwrite = root.join("overwrite.txt");
        let create_nested = root.join("nested").join("created.txt");
        let remove_me = root.join("remove.txt");
        let already_absent = root.join("absent.txt");

        fs::write(&keep_same, b"identical").unwrap();
        fs::write(&overwrite, b"new-content").unwrap();
        fs::write(&remove_me, b"stale").unwrap();

        let same_bytes = Some(b"identical".to_vec());
        let old_bytes = Some(b"old-content".to_vec());
        let nested_bytes = Some(b"created".to_vec());
        let absent: Option<Vec<u8>> = None;

        restore_artifact_bytes([
            (keep_same.as_path(), &same_bytes),
            (overwrite.as_path(), &old_bytes),
            (create_nested.as_path(), &nested_bytes),
            (remove_me.as_path(), &absent),
            (already_absent.as_path(), &absent),
        ])
        .unwrap();

        assert_eq!(fs::read(&keep_same).unwrap(), b"identical");
        assert_eq!(fs::read(&overwrite).unwrap(), b"old-content");
        assert_eq!(fs::read(&create_nested).unwrap(), b"created");
        assert!(!remove_me.exists());
        assert!(!already_absent.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_windows_rollback_and_availability_reject_never_activated_staged_candidate() {
        let fx = LedgerFixture::new("reject-staged-candidate");
        let staged_bytes = b"failed-install-staged-exe".to_vec();
        let staged_sha = sha256_bytes(&staged_bytes);
        let staged_gen = format!("rust-{}", &staged_sha[..16]);
        let staged_bin = fx.generations_dir.join(&staged_gen).join("herdr-mcp.exe");
        fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
        fs::write(&staged_bin, &staged_bytes).unwrap();

        let store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &staged_gen,
                &staged_bin.to_string_lossy(),
                &staged_sha,
                "service-install",
                30,
            )
            .unwrap();
        drop(store);

        write_rollback_record(&fx.rollback_path, &sample_record(&staged_gen)).unwrap();
        assert!(!generation_rollback_available(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
        ));

        let err = plan_windows_rollback(
            &fx.config_dir,
            Some(sample_record(&staged_gen)),
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.contains("never been activated"), "{err}");

        let curr_record = sample_record(&fx.curr_gen);
        let mut ops = MockRollbackOps::new(&fx.config_dir, curr_record);
        let tx_err = execute_rollback_transaction(
            &fx.config_dir,
            &fx.rollback_path,
            Some(&fx.curr_gen),
            &fx.generations_dir,
            false,
            false,
            &mut ops,
        )
        .unwrap_err();
        assert!(tx_err.contains("never been activated"), "{tx_err}");
        assert_eq!(ops.captured, 0);
        assert!(ops.applied.is_empty());
    }

    #[test]
    fn prepare_single_host_install_ledger_adoption_requires_verified_active_exe_and_marks_activated()
     {
        let root = unique_dir("adopt-pre-ledger");
        let config_dir = root.join("config");
        let runtime_dir = config_dir.join("runtime");
        let generations_dir = runtime_dir.join("generations");
        let current_dir = runtime_dir.join("current");
        fs::create_dir_all(&generations_dir).unwrap();
        fs::create_dir_all(&current_dir).unwrap();

        let prev_bytes = b"pre-ledger-prev-exe".to_vec();
        let prev_sha = sha256_bytes(&prev_bytes);
        let prev_gen = format!("rust-{}", &prev_sha[..16]);
        let prev_bin = generations_dir.join(&prev_gen).join("herdr-mcp.exe");
        fs::create_dir_all(prev_bin.parent().unwrap()).unwrap();
        fs::write(&prev_bin, &prev_bytes).unwrap();

        let new_bytes = b"new-install-exe".to_vec();
        let new_sha = sha256_bytes(&new_bytes);
        let new_gen = format!("rust-{}", &new_sha[..16]);
        let new_bin = generations_dir.join(&new_gen).join("herdr-mcp.exe");
        fs::create_dir_all(new_bin.parent().unwrap()).unwrap();
        fs::write(&new_bin, &new_bytes).unwrap();

        let current_bin = current_dir.join("herdr-mcp.exe");

        // Missing runtime/current binary must refuse adoption and not register prev.
        let missing_err = prepare_single_host_install_ledger(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&prev_gen),
            100,
        )
        .unwrap_err();
        assert!(
            missing_err.contains("missing or unreadable"),
            "{missing_err}"
        );
        assert!(
            crate::state_store::read_runtime_generation_readonly(&config_dir, &prev_gen)
                .unwrap()
                .is_none()
        );

        // Mismatched runtime/current binary must refuse adoption and not register prev.
        fs::write(&current_bin, b"wrong-active-exe").unwrap();
        let mismatch_err = prepare_single_host_install_ledger(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&prev_gen),
            101,
        )
        .unwrap_err();
        assert!(
            mismatch_err.contains("does not match previous generation"),
            "{mismatch_err}"
        );
        assert!(
            crate::state_store::read_runtime_generation_readonly(&config_dir, &prev_gen)
                .unwrap()
                .is_none()
        );

        // Matching active binary adopts prev as activated and stages new_gen.
        fs::write(&current_bin, &prev_bytes).unwrap();
        let adopted_sha = prepare_single_host_install_ledger(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&prev_gen),
            102,
        )
        .unwrap();
        assert_eq!(adopted_sha.as_deref(), Some(prev_sha.as_str()));

        let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        let prev_record = store.runtime_generation(&prev_gen).unwrap().unwrap();
        assert_eq!(prev_record.state, "active");
        assert_eq!(prev_record.activated_at, Some(102));
        assert_eq!(
            store.runtime_generation(&new_gen).unwrap().unwrap().state,
            "staged"
        );

        // Activating new_gen demotes prev to "previous" with activated_at preserved.
        store.activate_runtime_generation(&new_gen, 103).unwrap();
        drop(store);
        let plan = plan_windows_rollback(
            &config_dir,
            Some(sample_record(&prev_gen)),
            Some(&new_gen),
            &generations_dir,
            false,
            false,
        )
        .unwrap();
        assert_eq!(plan.target_sha256, prev_sha);

        // Unregistered prev is rejected when ledger already has an active generation.
        let rogue_bytes = b"rogue-unregistered-exe".to_vec();
        let rogue_sha = sha256_bytes(&rogue_bytes);
        let rogue_gen = format!("rust-{}", &rogue_sha[..16]);
        let rogue_bin = generations_dir.join(&rogue_gen).join("herdr-mcp.exe");
        fs::create_dir_all(rogue_bin.parent().unwrap()).unwrap();
        fs::write(&rogue_bin, &rogue_bytes).unwrap();
        fs::write(&current_bin, &rogue_bytes).unwrap();
        let active_err = prepare_single_host_install_ledger(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&rogue_gen),
            104,
        )
        .unwrap_err();
        assert!(
            active_err.contains("missing from generation ledger"),
            "{active_err}"
        );

        // Existing staged-but-never-activated previous generation is also rejected.
        let staged_only_bytes = b"staged-only-exe".to_vec();
        let staged_only_sha = sha256_bytes(&staged_only_bytes);
        let staged_only_gen = format!("rust-{}", &staged_only_sha[..16]);
        let staged_only_bin = generations_dir.join(&staged_only_gen).join("herdr-mcp.exe");
        fs::create_dir_all(staged_only_bin.parent().unwrap()).unwrap();
        fs::write(&staged_only_bin, &staged_only_bytes).unwrap();
        let store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &staged_only_gen,
                &staged_only_bin.to_string_lossy(),
                &staged_only_sha,
                "service-install",
                105,
            )
            .unwrap();
        drop(store);
        let staged_err = prepare_single_host_install_ledger(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&staged_only_gen),
            106,
        )
        .unwrap_err();
        assert!(staged_err.contains("never been activated"), "{staged_err}");

        // Reinstalling the same pre-ledger generation on a clean ledger adopts and activates it.
        let same_root = unique_dir("adopt-reinstall-same");
        let same_config = same_root.join("config");
        let same_gens = same_config.join("runtime").join("generations");
        let same_curr_dir = same_config.join("runtime").join("current");
        fs::create_dir_all(same_gens.join(&prev_gen)).unwrap();
        fs::create_dir_all(&same_curr_dir).unwrap();
        let same_prev_bin = same_gens.join(&prev_gen).join("herdr-mcp.exe");
        let same_curr_bin = same_curr_dir.join("herdr-mcp.exe");
        fs::write(&same_prev_bin, &prev_bytes).unwrap();
        fs::write(&same_curr_bin, &prev_bytes).unwrap();
        let same_sha = prepare_single_host_install_ledger(
            &same_config,
            &same_gens,
            &same_curr_bin,
            &prev_gen,
            &same_prev_bin,
            &prev_sha,
            Some(&prev_gen),
            200,
        )
        .unwrap();
        assert_eq!(same_sha.as_deref(), Some(prev_sha.as_str()));
        let same_rec =
            crate::state_store::read_runtime_generation_readonly(&same_config, &prev_gen)
                .unwrap()
                .unwrap();
        assert!(is_activated_generation_record(&same_rec));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&same_root);
    }

    #[test]
    fn link_recovery_plan_follows_effective_host_edge_config_even_when_previous_link_disabled() {
        assert_eq!(
            plan_link_recovery(false, false),
            WindowsLinkRecoveryPlan {
                reconcile_link: false,
                verify_link_ready: false,
            }
        );
        assert_eq!(
            plan_link_recovery(true, false),
            WindowsLinkRecoveryPlan {
                reconcile_link: true,
                verify_link_ready: false,
            }
        );
        assert_eq!(
            plan_link_recovery(false, true),
            WindowsLinkRecoveryPlan {
                reconcile_link: true,
                verify_link_ready: true,
            }
        );
        assert_eq!(
            plan_link_recovery(true, true),
            WindowsLinkRecoveryPlan {
                reconcile_link: true,
                verify_link_ready: true,
            }
        );

        let empty_env = std::collections::HashMap::new();
        let instance = crate::instance::InstanceId::default_instance();
        let base_cfg = crate::config::Config::missing_file_default_for_instance(&instance);
        assert!(!host_link_configured_for_config(&base_cfg, &empty_env));

        let mut with_device = base_cfg.clone();
        with_device.edge_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned());
        assert!(host_link_configured_for_config(&with_device, &empty_env));

        let mut with_origin = base_cfg.clone();
        with_origin.edge_public_origin = Some("https://edge.example".to_owned());
        assert!(host_link_configured_for_config(&with_origin, &empty_env));

        let mut with_upstream = base_cfg.clone();
        with_upstream.edge_link_upstream_origin = Some("https://upstream.example".to_owned());
        assert!(host_link_configured_for_config(&with_upstream, &empty_env));

        let mut edge_env = std::collections::HashMap::new();
        edge_env.insert(
            "HERDR_EDGE_URL".to_owned(),
            "https://edge.example".to_owned(),
        );
        assert!(host_link_configured_for_config(&base_cfg, &edge_env));
    }

    #[test]
    fn verify_split_migration_previous_generation_rejects_unverified_without_creating_state_db() {
        let root = unique_dir("split-preflight");
        let config_dir = root.join("config");
        let runtime_dir = config_dir.join("runtime");
        let generations_dir = runtime_dir.join("generations");
        let current_dir = runtime_dir.join("current");
        fs::create_dir_all(&generations_dir).unwrap();
        fs::create_dir_all(&current_dir).unwrap();

        let prev_bytes = b"split-prev-exe".to_vec();
        let prev_sha = sha256_bytes(&prev_bytes);
        let prev_gen = format!("rust-{}", &prev_sha[..16]);
        let prev_bin = generations_dir.join(&prev_gen).join("herdr-mcp.exe");
        fs::create_dir_all(prev_bin.parent().unwrap()).unwrap();
        fs::write(&prev_bin, &prev_bytes).unwrap();

        let new_bytes = b"split-new-exe".to_vec();
        let new_sha = sha256_bytes(&new_bytes);
        let new_gen = format!("rust-{}", &new_sha[..16]);

        let current_bin = current_dir.join("herdr-mcp.exe");
        // Missing current_binary fails without creating state.db.
        let err = verify_split_migration_previous_generation(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_sha,
            &prev_gen,
        )
        .unwrap_err();
        assert!(err.contains("missing or unreadable"), "{err}");
        assert!(!config_dir.join("state.db").exists());

        // Mismatched current_binary fails without creating state.db.
        fs::write(&current_bin, b"corrupted").unwrap();
        let err = verify_split_migration_previous_generation(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_sha,
            &prev_gen,
        )
        .unwrap_err();
        assert!(err.contains("does not match previous generation"), "{err}");
        assert!(!config_dir.join("state.db").exists());

        // Matching pre-ledger host passes without creating state.db.
        fs::write(&current_bin, &prev_bytes).unwrap();
        let verified_sha = verify_split_migration_previous_generation(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_sha,
            &prev_gen,
        )
        .unwrap();
        assert_eq!(verified_sha, prev_sha);
        assert!(!config_dir.join("state.db").exists());

        // Staged-only ledger entry for previous_generation must be rejected.
        let store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &prev_gen,
                &prev_bin.to_string_lossy(),
                &prev_sha,
                "service-install",
                50,
            )
            .unwrap();
        drop(store);
        let err = verify_split_migration_previous_generation(
            &config_dir,
            &generations_dir,
            &current_bin,
            &new_gen,
            &new_sha,
            &prev_gen,
        )
        .unwrap_err();
        assert!(err.contains("never been activated"), "{err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_split_migration_ledger_and_restore_split_keep_active_generation_consistent() {
        let root = unique_dir("split-ledger-sync");
        let config_dir = root.join("config");
        let generations_dir = config_dir.join("runtime").join("generations");
        fs::create_dir_all(&generations_dir).unwrap();

        let prev_bytes = b"split-prev-sync".to_vec();
        let prev_sha = sha256_bytes(&prev_bytes);
        let prev_gen = format!("rust-{}", &prev_sha[..16]);
        let prev_bin = generations_dir.join(&prev_gen).join("herdr-mcp.exe");
        fs::create_dir_all(prev_bin.parent().unwrap()).unwrap();
        fs::write(&prev_bin, &prev_bytes).unwrap();

        let new_bytes = b"split-new-sync".to_vec();
        let new_sha = sha256_bytes(&new_bytes);
        let new_gen = format!("rust-{}", &new_sha[..16]);
        let new_bin = generations_dir.join(&new_gen).join("herdr-mcp.exe");
        fs::create_dir_all(new_bin.parent().unwrap()).unwrap();
        fs::write(&new_bin, &new_bytes).unwrap();

        sync_split_migration_ledger_for_cutover(
            &config_dir,
            &generations_dir,
            &new_gen,
            &new_bin,
            &new_sha,
            Some(&prev_gen),
            Some(&prev_sha),
            100,
        )
        .unwrap();

        let store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            new_gen
        );
        let prev_rec = store.runtime_generation(&prev_gen).unwrap().unwrap();
        assert_eq!(prev_rec.state, "previous");
        assert!(is_activated_generation_record(&prev_rec));
        drop(store);

        sync_ledger_active_generation_for_restore_split(
            &config_dir,
            &prev_gen,
            &prev_bin,
            &prev_sha,
            200,
        )
        .unwrap();
        let store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            prev_gen
        );
        assert_eq!(
            store.runtime_generation(&new_gen).unwrap().unwrap().state,
            "previous"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
