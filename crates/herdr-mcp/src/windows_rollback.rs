#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use crate::state_store::{
    RuntimeGenerationRecord, StateStore, WindowsPreviousGenerationAdopt,
    read_active_runtime_generation_readonly, read_incomplete_windows_service_rollback_readonly,
    read_latest_ready_service_rollback_readonly, read_runtime_generation_readonly,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub(crate) const WINDOWS_ROLLBACK_SOURCE_KIND: &str = "windows-single-host";
pub(crate) const WINDOWS_ROLLBACK_META_SCHEMA: u32 = 1;
pub(crate) const MAX_WINDOWS_ROLLBACK_META_BYTES: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowsRollbackMetadata {
    pub(crate) schema_version: u32,
    pub(crate) previous_startup_shortcut: bool,
    pub(crate) previous_legacy_run: bool,
    pub(crate) previous_link_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsRollbackPlan {
    pub(crate) rollback_id: String,
    pub(crate) current_generation: String,
    pub(crate) current_sha256: String,
    pub(crate) target_generation: String,
    pub(crate) target_sha256: String,
    pub(crate) metadata: WindowsRollbackMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowsLinkRecoveryPlan {
    pub(crate) reconcile_link: bool,
    pub(crate) verify_link_ready: bool,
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

pub(crate) fn is_activated_generation_record(record: &RuntimeGenerationRecord) -> bool {
    matches!(record.state.as_str(), "active" | "previous" | "rolled_back")
        && record.activated_at.is_some()
}

pub(crate) fn encode_windows_rollback_metadata(
    meta: &WindowsRollbackMetadata,
) -> Result<String, String> {
    if meta.schema_version != WINDOWS_ROLLBACK_META_SCHEMA {
        return Err("invalid Windows rollback metadata schema version".to_owned());
    }
    let encoded = serde_json::to_string(meta)
        .map_err(|error| format!("cannot encode Windows rollback metadata: {error}"))?;
    if encoded.len() > MAX_WINDOWS_ROLLBACK_META_BYTES {
        return Err("Windows rollback metadata exceeds size limit".to_owned());
    }
    Ok(encoded)
}

pub(crate) fn decode_windows_rollback_metadata(
    raw: Option<&str>,
) -> Result<WindowsRollbackMetadata, String> {
    let raw = raw.ok_or_else(|| "Windows rollback record is missing metadata".to_owned())?;
    if raw.len() > MAX_WINDOWS_ROLLBACK_META_BYTES {
        return Err("Windows rollback metadata exceeds size limit".to_owned());
    }
    let meta: WindowsRollbackMetadata = serde_json::from_str(raw)
        .map_err(|error| format!("invalid Windows rollback metadata: {error}"))?;
    if meta.schema_version != WINDOWS_ROLLBACK_META_SCHEMA {
        return Err("invalid Windows rollback metadata schema version".to_owned());
    }
    Ok(meta)
}

pub(crate) fn format_previous_generation_target(generation_id: &str) -> Result<String, String> {
    if !valid_windows_generation_id(generation_id) {
        return Err("invalid Windows previous generation id".to_owned());
    }
    Ok(format!("generations/{generation_id}"))
}

pub(crate) fn parse_previous_generation_target(target: Option<&str>) -> Result<String, String> {
    let target = target
        .ok_or_else(|| "Windows rollback record has no previous_current_target".to_owned())?;
    let mut components = Path::new(target).components();
    let Some(Component::Normal(prefix)) = components.next() else {
        return Err("Windows rollback previous_current_target must be generations/<id>".to_owned());
    };
    let Some(Component::Normal(gen_component)) = components.next() else {
        return Err("Windows rollback previous_current_target must be generations/<id>".to_owned());
    };
    if components.next().is_some() || prefix != "generations" {
        return Err("Windows rollback previous_current_target must be generations/<id>".to_owned());
    }
    let generation_id = gen_component
        .to_str()
        .ok_or_else(|| "Windows rollback previous_current_target is not valid UTF-8".to_owned())?;
    if !valid_windows_generation_id(generation_id) {
        return Err("invalid previous generation in Windows rollback record".to_owned());
    }
    Ok(generation_id.to_owned())
}

pub(crate) fn rollback_generation_after_install(
    previous_generation: Option<&str>,
    installed_generation: &str,
) -> Option<String> {
    let previous = previous_generation?;
    (valid_windows_generation_id(previous) && previous != installed_generation)
        .then(|| previous.to_owned())
}

pub(crate) fn new_windows_rollback_id(now_ms: i64) -> Result<String, String> {
    let mut random = [0_u8; 4];
    getrandom::fill(&mut random)
        .map_err(|error| format!("cannot generate Windows rollback id: {error}"))?;
    let suffix = u32::from_le_bytes(random);
    Ok(format!("rb-win-{now_ms}-{suffix:08x}"))
}

pub(crate) fn host_link_configured_for_config(
    config: &crate::config::Config,
    env_map: &HashMap<String, String>,
) -> bool {
    crate::link::run::host_edge_config_present(config, env_map)
}

pub(crate) fn plan_link_recovery(
    previous_link_enabled: bool,
    effective_host_link_configured: bool,
) -> WindowsLinkRecoveryPlan {
    let _ = previous_link_enabled;
    WindowsLinkRecoveryPlan {
        reconcile_link: effective_host_link_configured,
        verify_link_ready: effective_host_link_configured,
    }
}

fn verify_generation_binary_for_record(
    generations_dir: &Path,
    generation_id: &str,
    role: &str,
    record: &RuntimeGenerationRecord,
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
    let record = read_runtime_generation_readonly(config_dir, generation_id)?.ok_or_else(|| {
        format!("Windows {role} generation {generation_id} is missing from generation ledger")
    })?;
    verify_generation_binary_for_record(generations_dir, generation_id, role, &record)
}

fn verify_pre_ledger_generation(
    generations_dir: &Path,
    current_binary: &Path,
    prev: &str,
) -> Result<(PathBuf, String), String> {
    if !valid_windows_generation_id(prev) {
        return Err("invalid Windows previous generation id".to_owned());
    }
    let prev_bin = generations_dir.join(prev).join("herdr-mcp.exe");
    let prev_sha = file_sha256(&prev_bin).map_err(|error| {
        format!("Windows previous generation {prev} binary is invalid: {error}")
    })?;
    if format!("rust-{}", &prev_sha[..16]) != prev {
        return Err(format!(
            "Windows previous generation {prev} binary digest does not match generation id"
        ));
    }
    let current_sha = file_sha256(current_binary).map_err(|error| {
        format!("Windows runtime/current binary must match pre-ledger generation {prev}: {error}")
    })?;
    if current_sha != prev_sha {
        return Err(format!(
            "Windows runtime/current binary SHA-256 does not match pre-ledger previous generation {prev}"
        ));
    }
    Ok((prev_bin, prev_sha))
}

pub(crate) fn verify_single_host_install_preflight(
    config_dir: &Path,
    generations_dir: &Path,
    current_binary: &Path,
    generation_id: &str,
    sha256: &str,
    previous_generation: Option<&str>,
) -> Result<Option<WindowsPreviousGenerationAdopt>, String> {
    if !valid_windows_generation_id(generation_id) {
        return Err("invalid Windows target generation id".to_owned());
    }
    if !valid_sha256_hex(sha256) {
        return Err("invalid Windows target SHA-256".to_owned());
    }
    if let Some(existing) = read_runtime_generation_readonly(config_dir, generation_id)?
        && existing.sha256 != sha256
    {
        return Err(format!(
            "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
        ));
    }
    let Some(prev) = previous_generation else {
        return Ok(None);
    };
    if !valid_windows_generation_id(prev) {
        return Err("invalid Windows previous generation id".to_owned());
    }
    if let Some(existing_prev) = read_runtime_generation_readonly(config_dir, prev)? {
        let _ =
            verify_generation_binary_for_record(generations_dir, prev, "previous", &existing_prev)?;
        Ok(None)
    } else {
        if read_active_runtime_generation_readonly(config_dir)?.is_some() {
            return Err(format!(
                "Windows previous generation {prev} is missing from generation ledger"
            ));
        }
        let (prev_bin, prev_sha) =
            verify_pre_ledger_generation(generations_dir, current_binary, prev)?;
        Ok(Some(WindowsPreviousGenerationAdopt {
            generation_id: prev.to_owned(),
            runtime_path: prev_bin.to_string_lossy().into_owned(),
            sha256: prev_sha,
        }))
    }
}

pub(crate) fn verify_split_migration_preflight(
    config_dir: &Path,
    generations_dir: &Path,
    current_binary: &Path,
    generation_id: &str,
    sha256: &str,
    previous_generation: &str,
) -> Result<Option<WindowsPreviousGenerationAdopt>, String> {
    if !valid_windows_generation_id(generation_id) {
        return Err("invalid Windows target generation id".to_owned());
    }
    if !valid_sha256_hex(sha256) {
        return Err("invalid Windows target SHA-256".to_owned());
    }
    if !valid_windows_generation_id(previous_generation) {
        return Err("invalid Windows previous generation id".to_owned());
    }
    if let Some(existing) = read_runtime_generation_readonly(config_dir, generation_id)?
        && existing.sha256 != sha256
    {
        return Err(format!(
            "immutable Windows generation {generation_id} ledger SHA-256 mismatch"
        ));
    }
    if let Some(existing_prev) = read_runtime_generation_readonly(config_dir, previous_generation)?
    {
        let _ = verify_generation_binary_for_record(
            generations_dir,
            previous_generation,
            "previous",
            &existing_prev,
        )?;
        Ok(None)
    } else {
        if read_active_runtime_generation_readonly(config_dir)?.is_some() {
            return Err(format!(
                "Windows previous generation {previous_generation} is missing from generation ledger"
            ));
        }
        let (prev_bin, prev_sha) =
            verify_pre_ledger_generation(generations_dir, current_binary, previous_generation)?;
        Ok(Some(WindowsPreviousGenerationAdopt {
            generation_id: previous_generation.to_owned(),
            runtime_path: prev_bin.to_string_lossy().into_owned(),
            sha256: prev_sha,
        }))
    }
}

pub(crate) fn plan_windows_rollback(
    config_dir: &Path,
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
    if let Some(incomplete) = read_incomplete_windows_service_rollback_readonly(config_dir)? {
        return Err(format!(
            "Windows service rollback {} is in incomplete state '{}'; run `herdr-mcp service install` to recover before rolling back",
            incomplete.rollback_id, incomplete.state
        ));
    }
    let Some(record) = read_latest_ready_service_rollback_readonly(config_dir)? else {
        if has_committed_split_cutover {
            return Err(
                "Windows service rollback has no ready single-host generation; to reverse the committed split-to-host migration, run `herdr-mcp service rollback --restore-split`"
                    .to_owned(),
            );
        }
        return Err(
            "Windows service rollback has no ready previous generation; install a new generation first"
                .to_owned(),
        );
    };
    if record.source_kind != WINDOWS_ROLLBACK_SOURCE_KIND {
        return Err(format!(
            "Windows service rollback {} has unexpected source_kind '{}'",
            record.rollback_id, record.source_kind
        ));
    }
    let current = current_generation
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    if !valid_windows_generation_id(current) {
        return Err("invalid Windows runtime/current generation marker".to_owned());
    }
    if record.activated_generation_id != current {
        return Err(format!(
            "ready rollback {} targets generation {}, but current service is {}",
            record.rollback_id, record.activated_generation_id, current
        ));
    }
    let active_ledger = read_active_runtime_generation_readonly(config_dir)?;
    if active_ledger
        .as_ref()
        .map(|gen_row| gen_row.generation_id.as_str())
        != Some(current)
    {
        return Err(format!(
            "runtime generation ledger is not aligned with current service generation {current}"
        ));
    }
    let target_generation =
        parse_previous_generation_target(record.previous_current_target.as_deref())?;
    if target_generation == current {
        return Err(format!(
            "Windows rollback target {target_generation} is already runtime/current"
        ));
    }
    let metadata = decode_windows_rollback_metadata(record.server_plist_backup.as_deref())?;
    let (_, target_sha256) = verify_generation_binary_against_ledger(
        config_dir,
        generations_dir,
        &target_generation,
        "rollback target",
    )?;
    let (_, current_sha256) =
        verify_generation_binary_against_ledger(config_dir, generations_dir, current, "current")?;
    Ok(WindowsRollbackPlan {
        rollback_id: record.rollback_id,
        current_generation: current.to_owned(),
        current_sha256,
        target_generation,
        target_sha256,
        metadata,
    })
}

pub(crate) fn generation_rollback_available(
    config_dir: &Path,
    current_generation: Option<&str>,
    generations_dir: &Path,
    has_legacy_split_records: bool,
) -> bool {
    plan_windows_rollback(
        config_dir,
        current_generation,
        generations_dir,
        has_legacy_split_records,
        false,
    )
    .is_ok()
}

pub(crate) trait WindowsRollbackOps {
    fn capture_current_metadata(&mut self) -> Result<WindowsRollbackMetadata, String>;

    fn apply_and_verify_generation(
        &mut self,
        generation: &str,
        expected_sha256: &str,
        metadata: &WindowsRollbackMetadata,
    ) -> Result<(), String>;
}

pub(crate) fn execute_rollback_transaction(
    config_dir: &Path,
    current_generation: Option<&str>,
    generations_dir: &Path,
    has_legacy_split_records: bool,
    has_committed_split_cutover: bool,
    now_ms: i64,
    ops: &mut dyn WindowsRollbackOps,
) -> Result<WindowsRollbackPlan, String> {
    let trigger = crate::qualification::generation_trigger("service_rollback");
    crate::qualification::ensure_generation_change_allowed_in(config_dir, &trigger)?;

    let plan = plan_windows_rollback(
        config_dir,
        current_generation,
        generations_dir,
        has_legacy_split_records,
        has_committed_split_cutover,
    )?;

    let current_metadata = ops.capture_current_metadata()?;
    let mut store = StateStore::open_in_dir(config_dir, "state")?;
    let claimed = store.claim_service_rollback(&plan.rollback_id)?;
    if claimed.activated_generation_id != plan.current_generation
        || claimed.previous_current_target.as_deref()
            != Some(format!("generations/{}", plan.target_generation).as_str())
    {
        let _ = store.finish_service_rollback(&plan.rollback_id, "ready", now_ms);
        return Err(
            "Windows service rollback ledger changed between preflight and claim".to_owned(),
        );
    }

    let cutover = (|| -> Result<(), String> {
        ops.apply_and_verify_generation(
            &plan.target_generation,
            &plan.target_sha256,
            &plan.metadata,
        )?;
        store.complete_service_rollback(
            &plan.rollback_id,
            &plan.current_generation,
            Some(&plan.target_generation),
            now_ms,
        )?;
        Ok(())
    })();
    if let Err(error) = cutover {
        let restore_result = ops.apply_and_verify_generation(
            &plan.current_generation,
            &plan.current_sha256,
            &current_metadata,
        );
        return match restore_result {
            Ok(()) => {
                let _ = store.finish_service_rollback(&plan.rollback_id, "ready", now_ms);
                Err(format!(
                    "Windows service rollback to {} failed and the previous active generation {} was restored: {error}",
                    plan.target_generation, plan.current_generation
                ))
            }
            Err(restore_error) => {
                let _ = store.finish_service_rollback(&plan.rollback_id, "rollback_failed", now_ms);
                Err(format!(
                    "Windows service rollback to {} failed ({error}); failed to restore previous active generation {}: {restore_error}",
                    plan.target_generation, plan.current_generation
                ))
            }
        };
    }

    Ok(plan)
}

/// Move the currently installed `herdr-mcp.exe` aside so a new image can take
/// its place (or be cleared while mapped), returning the parked path so a
/// failed activation or marker cleanup can restore it.
pub(crate) fn rename_replaced_binary(current: &Path) -> Result<PathBuf, std::io::Error> {
    let mut last = None;
    for suffix in ["old".to_owned(), format!("old-{}", std::process::id())] {
        let parked = sibling_with_suffix(current, &suffix);
        // Best effort: a still-running previous image keeps its parked file.
        let _ = fs::remove_file(&parked);
        match fs::rename(current, &parked) {
            Ok(()) => return Ok(parked),
            Err(error) => last = Some(error),
        }
    }
    Err(last.expect("at least one parked name is attempted"))
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Best-effort removal of parked `.old` images left by earlier activations.
pub(crate) fn retire_old_binaries(current: &Path) {
    let Some(directory) = current.parent() else {
        return;
    };
    let prefix = sibling_with_suffix(current, "old")
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == prefix || name.starts_with(&format!("{prefix}-")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn validate_regular_file_if_present(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            Err(format!("{label} is not a regular file: {}", path.display()))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect {label} {}: {error}",
            path.display()
        )),
    }
}

/// Clear `runtime/current/herdr-mcp.exe` and its `generation` marker without
/// swallowing non-`NotFound` errors or leaving a binary/marker mismatch.
pub(crate) fn clear_current_generation_files(
    current_binary: &Path,
    current_generation: &Path,
) -> Result<(), String> {
    clear_current_generation_files_with(current_binary, current_generation, |path| {
        fs::remove_file(path)
    })
}

fn clear_current_generation_files_with<F>(
    current_binary: &Path,
    current_generation: &Path,
    remove_marker: F,
) -> Result<(), String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let binary_present =
        validate_regular_file_if_present(current_binary, "Windows runtime/current binary")?;
    let marker_present = validate_regular_file_if_present(
        current_generation,
        "Windows runtime/current generation marker",
    )?;

    let parked_binary = if binary_present {
        match rename_replaced_binary(current_binary) {
            Ok(parked) => Some(parked),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(format!(
                    "cannot clear Windows runtime/current binary {}: {error}",
                    current_binary.display()
                ));
            }
        }
    } else {
        None
    };

    if marker_present {
        match remove_marker(current_generation) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let restore_note = if let Some(parked) = parked_binary {
                    match fs::rename(&parked, current_binary) {
                        Ok(()) => String::new(),
                        Err(restore_err) => {
                            format!("; additionally failed to restore parked binary: {restore_err}")
                        }
                    }
                } else {
                    String::new()
                };
                return Err(format!(
                    "cannot remove Windows runtime/current generation marker {}: {error}{restore_note}",
                    current_generation.display()
                ));
            }
        }
    }

    if let Some(parked) = parked_binary {
        // Non-running images are deleted immediately; a still-running Windows
        // executable image stays parked at `.old` for the next sweep.
        let _ = fs::remove_file(&parked);
    }
    retire_old_binaries(current_binary);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_store::ServiceRollbackRecord;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn unique_dir(label: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "herdr-win-rollback-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    struct RollbackFixture {
        root: PathBuf,
        config_dir: PathBuf,
        generations_dir: PathBuf,
        gen_1: String,
        gen_2: String,
        gen_3: String,
        sha_3: String,
    }

    impl RollbackFixture {
        fn new(label: &str) -> Self {
            let root = unique_dir(label);
            let config_dir = root.join("config");
            let runtime_dir = config_dir.join("runtime");
            let generations_dir = runtime_dir.join("generations");
            let current_dir = runtime_dir.join("current");
            fs::create_dir_all(&generations_dir).unwrap();
            fs::create_dir_all(&current_dir).unwrap();

            let bytes_1 = b"exe-gen-1".to_vec();
            let bytes_2 = b"exe-gen-2".to_vec();
            let bytes_3 = b"exe-gen-3".to_vec();
            let sha_1 = sha256_bytes(&bytes_1);
            let sha_2 = sha256_bytes(&bytes_2);
            let sha_3 = sha256_bytes(&bytes_3);
            let gen_1 = format!("rust-{}", &sha_1[..16]);
            let gen_2 = format!("rust-{}", &sha_2[..16]);
            let gen_3 = format!("rust-{}", &sha_3[..16]);

            for (g, b) in [(&gen_1, &bytes_1), (&gen_2, &bytes_2), (&gen_3, &bytes_3)] {
                let d = generations_dir.join(g);
                fs::create_dir_all(&d).unwrap();
                fs::write(d.join("herdr-mcp.exe"), b).unwrap();
            }
            let current_binary = current_dir.join("herdr-mcp.exe");
            fs::write(&current_binary, &bytes_2).unwrap();

            let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
            let adopt = crate::state_store::WindowsPreviousGenerationAdopt {
                generation_id: gen_1.clone(),
                runtime_path: generations_dir
                    .join(&gen_1)
                    .join("herdr-mcp.exe")
                    .to_string_lossy()
                    .into_owned(),
                sha256: sha_1.clone(),
            };
            let meta_12 = WindowsRollbackMetadata {
                schema_version: WINDOWS_ROLLBACK_META_SCHEMA,
                previous_startup_shortcut: true,
                previous_legacy_run: false,
                previous_link_enabled: true,
            };
            store
                .commit_windows_single_host_install(
                    &gen_2,
                    &generations_dir
                        .join(&gen_2)
                        .join("herdr-mcp.exe")
                        .to_string_lossy(),
                    &sha_2,
                    Some(&adopt),
                    Some(&ServiceRollbackRecord {
                        rollback_id: "rb-win-12".to_owned(),
                        source_kind: WINDOWS_ROLLBACK_SOURCE_KIND.to_owned(),
                        activated_generation_id: gen_2.clone(),
                        server_plist_backup: Some(serde_json::to_string(&meta_12).unwrap()),
                        watchdog_plist_backup: None,
                        previous_current_target: Some(format!("generations/{gen_1}")),
                        server_was_loaded: true,
                        watchdog_was_loaded: true,
                        created_at: 100,
                        state: "ready".to_owned(),
                    }),
                    100,
                )
                .unwrap();

            Self {
                root,
                config_dir,
                generations_dir,
                gen_1,
                gen_2,
                gen_3,
                sha_3,
            }
        }
    }

    impl Drop for RollbackFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct MockRollbackOps {
        current_meta: WindowsRollbackMetadata,
        applied: Vec<(String, String)>,
        fail_apply_for: Vec<(String, String)>,
    }

    impl MockRollbackOps {
        fn new() -> Self {
            Self {
                current_meta: WindowsRollbackMetadata {
                    schema_version: WINDOWS_ROLLBACK_META_SCHEMA,
                    previous_startup_shortcut: true,
                    previous_legacy_run: false,
                    previous_link_enabled: true,
                },
                applied: Vec::new(),
                fail_apply_for: Vec::new(),
            }
        }
    }

    impl WindowsRollbackOps for MockRollbackOps {
        fn capture_current_metadata(&mut self) -> Result<WindowsRollbackMetadata, String> {
            Ok(self.current_meta.clone())
        }

        fn apply_and_verify_generation(
            &mut self,
            generation: &str,
            expected_sha256: &str,
            _metadata: &WindowsRollbackMetadata,
        ) -> Result<(), String> {
            self.applied
                .push((generation.to_owned(), expected_sha256.to_owned()));
            if let Some((_, err)) = self.fail_apply_for.iter().find(|(g, _)| g == generation) {
                return Err(err.clone());
            }
            Ok(())
        }
    }

    #[test]
    fn rollback_refuses_when_qualification_lock_is_active_without_mutating_ledger() {
        let fx = RollbackFixture::new("qual-locked");
        let qual_dir = fx.config_dir.join("qualification");
        fs::create_dir_all(&qual_dir).unwrap();
        let lock_path = qual_dir.join("lock.json");
        fs::write(
            &lock_path,
            b"{\"schema_version\":1,\"locked_at_ms\":1234,\"pid\":999}\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut ops = MockRollbackOps::new();
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            200,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("qualification_lock_active"), "got: {err}");
        assert!(ops.applied.is_empty());
        let store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-win-12"
        );
    }

    #[test]
    fn rollback_fails_closed_when_qualification_lock_is_corrupt_or_symlink() {
        let fx = RollbackFixture::new("qual-corrupt");
        let qual_dir = fx.config_dir.join("qualification");
        fs::create_dir_all(&qual_dir).unwrap();
        let lock_path = qual_dir.join("lock.json");
        fs::write(&lock_path, b"not-json").unwrap();
        let mut ops = MockRollbackOps::new();
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            200,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("qualification_lock_unreadable"), "got: {err}");
        assert!(ops.applied.is_empty());

        #[cfg(unix)]
        {
            fs::remove_file(&lock_path).unwrap();
            let target = fx.root.join("target.json");
            fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, &lock_path).unwrap();
            let err = execute_rollback_transaction(
                &fx.config_dir,
                Some(&fx.gen_2),
                &fx.generations_dir,
                false,
                false,
                200,
                &mut ops,
            )
            .unwrap_err();
            assert!(err.contains("qualification_lock_unreadable"), "got: {err}");
        }
    }

    #[test]
    fn preflight_rejects_staged_never_activated_generation_and_tampered_binary() {
        let root = unique_dir("preflight-staged");
        let config_dir = root.join("config");
        let runtime_dir = config_dir.join("runtime");
        let generations_dir = runtime_dir.join("generations");
        let current_dir = runtime_dir.join("current");
        fs::create_dir_all(&generations_dir).unwrap();
        fs::create_dir_all(&current_dir).unwrap();

        let bytes_a = b"gen-a".to_vec();
        let sha_a = sha256_bytes(&bytes_a);
        let gen_a = format!("rust-{}", &sha_a[..16]);
        let bytes_b = b"gen-b".to_vec();
        let sha_b = sha256_bytes(&bytes_b);
        let gen_b = format!("rust-{}", &sha_b[..16]);
        fs::create_dir_all(generations_dir.join(&gen_a)).unwrap();
        fs::write(generations_dir.join(&gen_a).join("herdr-mcp.exe"), &bytes_a).unwrap();
        fs::create_dir_all(generations_dir.join(&gen_b)).unwrap();
        fs::write(generations_dir.join(&gen_b).join("herdr-mcp.exe"), &bytes_b).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");

        // Pre-ledger adoption must fail without creating state.db if current_binary is missing/mismatched.
        let err = verify_single_host_install_preflight(
            &config_dir,
            &generations_dir,
            &current_binary,
            &gen_b,
            &sha_b,
            Some(&gen_a),
        )
        .unwrap_err();
        assert!(!err.is_empty());
        assert!(!config_dir.join("state.db").exists());

        // Seed state.db with gen_a active and gen_b only staged (never activated).
        let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
        store
            .stage_runtime_generation(&gen_a, "p", &sha_a, "install", 1)
            .unwrap();
        store.activate_runtime_generation(&gen_a, 2).unwrap();
        store
            .stage_runtime_generation(&gen_b, "p", &sha_b, "install", 3)
            .unwrap();
        drop(store);

        let err = verify_single_host_install_preflight(
            &config_dir,
            &generations_dir,
            &current_binary,
            &gen_a,
            &sha_a,
            Some(&gen_b),
        )
        .unwrap_err();
        assert!(err.contains("never been activated"), "got: {err}");

        // Tampered binary on disk must be rejected.
        fs::write(
            generations_dir.join(&gen_a).join("herdr-mcp.exe"),
            b"tampered",
        )
        .unwrap();
        let err = verify_single_host_install_preflight(
            &config_dir,
            &generations_dir,
            &current_binary,
            &gen_b,
            &sha_b,
            Some(&gen_a),
        )
        .unwrap_err();
        assert!(err.contains("SHA-256"), "got: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_plan_rejects_drifted_active_generation_and_unknown_metadata_fields() {
        let fx = RollbackFixture::new("plan-drift");
        // Drifted current generation != activated_generation_id.
        let err = plan_windows_rollback(
            &fx.config_dir,
            Some(&fx.gen_3),
            &fx.generations_dir,
            false,
            false,
        )
        .unwrap_err();
        assert!(err.contains("targets generation"), "got: {err}");

        // Unknown metadata fields must be rejected by deny_unknown_fields.
        let err = decode_windows_rollback_metadata(Some(
            "{\"schema_version\":1,\"previous_startup_shortcut\":true,\"previous_legacy_run\":false,\"previous_link_enabled\":true,\"extra\":1}",
        ))
        .unwrap_err();
        assert!(err.contains("unknown field"), "got: {err}");

        assert!(parse_previous_generation_target(Some("generations/../evil")).is_err());
        assert!(parse_previous_generation_target(Some("other/rust-123456")).is_err());
        assert_eq!(
            parse_previous_generation_target(Some(&format!("generations/{}", fx.gen_1))).unwrap(),
            fx.gen_1
        );
    }

    #[test]
    fn execute_rollback_transaction_commits_consumes_record_and_blocks_second_rollback() {
        let fx = RollbackFixture::new("chain-commit");
        // Upgrade G2 -> G3 so we have chain G1 -> G2 -> G3.
        let mut store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        let meta_23 = WindowsRollbackMetadata {
            schema_version: WINDOWS_ROLLBACK_META_SCHEMA,
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: false,
        };
        store
            .commit_windows_single_host_install(
                &fx.gen_3,
                &fx.generations_dir
                    .join(&fx.gen_3)
                    .join("herdr-mcp.exe")
                    .to_string_lossy(),
                &fx.sha_3,
                None,
                Some(&ServiceRollbackRecord {
                    rollback_id: "rb-win-23".to_owned(),
                    source_kind: WINDOWS_ROLLBACK_SOURCE_KIND.to_owned(),
                    activated_generation_id: fx.gen_3.clone(),
                    server_plist_backup: Some(serde_json::to_string(&meta_23).unwrap()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some(format!("generations/{}", fx.gen_2)),
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 150,
                    state: "ready".to_owned(),
                }),
                150,
            )
            .unwrap();
        drop(store);

        let mut ops = MockRollbackOps::new();
        let plan_32 = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_3),
            &fx.generations_dir,
            false,
            false,
            200,
            &mut ops,
        )
        .unwrap();
        assert_eq!(plan_32.target_generation, fx.gen_2);

        // Chained rollback: rb-win-12 must be reactivated so G2 -> G1 succeeds.
        let plan_21 = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            250,
            &mut ops,
        )
        .unwrap();
        assert_eq!(plan_21.target_generation, fx.gen_1);

        // No ready rollback left: subsequent rollback must be cleanly rejected.
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_1),
            &fx.generations_dir,
            false,
            false,
            300,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("no ready"), "got: {err}");
    }

    #[test]
    fn execute_rollback_transaction_failure_restores_current_and_releases_claim_to_ready() {
        let fx = RollbackFixture::new("fail-release");
        let mut ops = MockRollbackOps::new();
        ops.fail_apply_for
            .push((fx.gen_1.clone(), "injected target apply failure".to_owned()));
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            200,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("injected target apply failure"), "got: {err}");
        assert!(err.contains("restored"), "got: {err}");

        // Claim released back to ready so retry succeeds once fault clears.
        ops.fail_apply_for.clear();
        let plan = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            210,
            &mut ops,
        )
        .unwrap();
        assert_eq!(plan.target_generation, fx.gen_1);
    }

    #[test]
    fn execute_rollback_transaction_double_failure_marks_rollback_failed_and_install_recovers_via_abandoned()
     {
        let fx = RollbackFixture::new("double-fail");
        let mut ops = MockRollbackOps::new();
        ops.fail_apply_for
            .push((fx.gen_1.clone(), "target apply boom".to_owned()));
        ops.fail_apply_for
            .push((fx.gen_2.clone(), "restore current boom".to_owned()));
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            200,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("target apply boom"), "got: {err}");
        assert!(err.contains("restore current boom"), "got: {err}");

        let store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-win-12")
                .unwrap()
                .unwrap()
                .state,
            "rollback_failed"
        );
        drop(store);

        // Subsequent rollback refuses cleanly instead of claiming nothing is ready.
        let err = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_2),
            &fx.generations_dir,
            false,
            false,
            220,
            &mut ops,
        )
        .unwrap_err();
        assert!(err.contains("rollback_failed"), "got: {err}");

        // Operator runs service install to recover (G2 -> G3); rb-win-12 becomes abandoned.
        let mut store = StateStore::open_in_dir(&fx.config_dir, "state").unwrap();
        let meta_23 = WindowsRollbackMetadata {
            schema_version: WINDOWS_ROLLBACK_META_SCHEMA,
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: true,
        };
        store
            .commit_windows_single_host_install(
                &fx.gen_3,
                "p3",
                &fx.sha_3,
                None,
                Some(&ServiceRollbackRecord {
                    rollback_id: "rb-win-23".to_owned(),
                    source_kind: WINDOWS_ROLLBACK_SOURCE_KIND.to_owned(),
                    activated_generation_id: fx.gen_3.clone(),
                    server_plist_backup: Some(serde_json::to_string(&meta_23).unwrap()),
                    watchdog_plist_backup: None,
                    previous_current_target: Some(format!("generations/{}", fx.gen_2)),
                    server_was_loaded: true,
                    watchdog_was_loaded: true,
                    created_at: 250,
                    state: "ready".to_owned(),
                }),
                250,
            )
            .unwrap();
        assert_eq!(
            store
                .service_rollback_by_id("rb-win-12")
                .unwrap()
                .unwrap()
                .state,
            "abandoned"
        );
        drop(store);

        ops.fail_apply_for.clear();
        let plan = execute_rollback_transaction(
            &fx.config_dir,
            Some(&fx.gen_3),
            &fx.generations_dir,
            false,
            false,
            300,
            &mut ops,
        )
        .unwrap();
        assert_eq!(plan.target_generation, fx.gen_2);
    }

    #[test]
    fn link_recovery_plan_enforces_reconcile_and_verify_when_edge_configured_even_if_previous_link_disabled()
     {
        let plan = plan_link_recovery(false, true);
        assert!(plan.reconcile_link);
        assert!(plan.verify_link_ready);

        let disabled_plan = plan_link_recovery(false, false);
        assert!(!disabled_plan.reconcile_link);
        assert!(!disabled_plan.verify_link_ready);

        let stale_enabled_plan = plan_link_recovery(true, false);
        assert!(!stale_enabled_plan.reconcile_link);
        assert!(!stale_enabled_plan.verify_link_ready);
    }

    #[test]
    fn rollback_without_single_host_record_after_split_cutover_guides_to_restore_split() {
        let root = unique_dir("split-guide");
        let config_dir = root.join("config");
        let generations_dir = config_dir.join("runtime").join("generations");
        fs::create_dir_all(&generations_dir).unwrap();
        let err = plan_windows_rollback(
            &config_dir,
            Some("rust-1111111111111111"),
            &generations_dir,
            false,
            true,
        )
        .unwrap_err();
        assert!(err.contains("--restore-split"), "got: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_current_generation_files_removes_both_files_and_sweeps_old_without_residue() {
        let root = unique_dir("clear-both");
        let current_dir = root.join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");
        let current_generation = current_dir.join("generation");
        let stale_old = current_dir.join("herdr-mcp.exe.old");
        fs::write(&current_binary, b"bin").unwrap();
        fs::write(&current_generation, b"rust-1111111111111111\n").unwrap();
        fs::write(&stale_old, b"stale").unwrap();

        clear_current_generation_files(&current_binary, &current_generation).unwrap();
        assert!(!current_binary.exists());
        assert!(!current_generation.exists());
        assert!(!stale_old.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_current_generation_files_treats_not_found_as_ok_for_missing_files() {
        let root = unique_dir("clear-not-found");
        let current_dir = root.join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");
        let current_generation = current_dir.join("generation");

        clear_current_generation_files(&current_binary, &current_generation).unwrap();
        assert!(!current_binary.exists());
        assert!(!current_generation.exists());

        fs::write(&current_binary, b"bin").unwrap();
        clear_current_generation_files(&current_binary, &current_generation).unwrap();
        assert!(!current_binary.exists());
        assert!(!current_generation.exists());

        fs::write(&current_generation, b"rust-1111111111111111\n").unwrap();
        clear_current_generation_files(&current_binary, &current_generation).unwrap();
        assert!(!current_binary.exists());
        assert!(!current_generation.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_current_generation_files_rejects_non_regular_files_without_touching_sibling() {
        let root = unique_dir("clear-non-regular");
        let current_dir = root.join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");
        let current_generation = current_dir.join("generation");

        fs::create_dir_all(&current_binary).unwrap();
        fs::write(&current_generation, b"rust-1111111111111111\n").unwrap();
        let err = clear_current_generation_files(&current_binary, &current_generation).unwrap_err();
        assert!(err.contains("not a regular file"), "got: {err}");
        assert!(current_binary.is_dir());
        assert_eq!(
            fs::read(&current_generation).unwrap(),
            b"rust-1111111111111111\n"
        );

        fs::remove_dir_all(&current_binary).unwrap();
        fs::write(&current_binary, b"bin").unwrap();
        fs::remove_file(&current_generation).unwrap();
        fs::create_dir_all(&current_generation).unwrap();
        let err = clear_current_generation_files(&current_binary, &current_generation).unwrap_err();
        assert!(err.contains("not a regular file"), "got: {err}");
        assert_eq!(fs::read(&current_binary).unwrap(), b"bin");
        assert!(current_generation.is_dir());

        #[cfg(unix)]
        {
            fs::remove_dir_all(&current_generation).unwrap();
            let target = root.join("outside.exe");
            fs::write(&target, b"outside").unwrap();
            fs::remove_file(&current_binary).unwrap();
            std::os::unix::fs::symlink(&target, &current_binary).unwrap();
            fs::write(&current_generation, b"rust-1111111111111111\n").unwrap();
            let err =
                clear_current_generation_files(&current_binary, &current_generation).unwrap_err();
            assert!(err.contains("not a regular file"), "got: {err}");
            assert!(current_generation.is_file());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn clear_current_generation_files_surfaces_binary_error_and_preserves_marker() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = unique_dir("clear-readonly-dir");
        let current_dir = root.join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");
        let current_generation = current_dir.join("generation");
        fs::write(&current_binary, b"bin").unwrap();
        fs::write(&current_generation, b"rust-1111111111111111\n").unwrap();

        fs::set_permissions(&current_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let res = clear_current_generation_files(&current_binary, &current_generation);
        fs::set_permissions(&current_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let err = res.expect_err("unremovable binary in 0o500 dir must fail closed");
        assert!(
            err.contains("cannot clear Windows runtime/current binary"),
            "got: {err}"
        );
        assert!(current_binary.exists());
        assert!(current_generation.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_current_generation_files_restores_parked_binary_when_marker_removal_fails() {
        let root = unique_dir("clear-marker-fail");
        let current_dir = root.join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current_binary = current_dir.join("herdr-mcp.exe");
        let current_generation = current_dir.join("generation");
        fs::write(&current_binary, b"new-binary").unwrap();
        fs::write(&current_generation, b"rust-aaaa\n").unwrap();

        let err = clear_current_generation_files_with(&current_binary, &current_generation, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated marker lock",
            ))
        })
        .unwrap_err();
        assert!(err.contains("generation marker"), "got: {err}");
        assert!(err.contains("simulated marker lock"), "got: {err}");
        assert_eq!(fs::read(&current_binary).unwrap(), b"new-binary");
        assert!(!current_dir.join("herdr-mcp.exe.old").exists());
        assert!(current_generation.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
