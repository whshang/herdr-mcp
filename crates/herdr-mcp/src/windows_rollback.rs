use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const WINDOWS_ROLLBACK_SCHEMA: u32 = 1;
pub(crate) const WINDOWS_ROLLBACK_FILE: &str = "windows-rollback.json";
pub(crate) const MAX_WINDOWS_ROLLBACK_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WindowsRollbackRecord {
    pub(crate) schema_version: u32,
    pub(crate) previous_generation: String,
    pub(crate) previous_startup_shortcut: bool,
    pub(crate) previous_run_value: Option<String>,
    pub(crate) previous_link_enabled: bool,
    #[serde(default)]
    pub(crate) current_generation_bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub(crate) startup_shortcut_bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub(crate) link_enabled_bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub(crate) runtime_control_bytes: Option<Vec<u8>>,
    #[serde(default)]
    pub(crate) runtime_status_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsRollbackPlan {
    pub(crate) current_generation: String,
    pub(crate) target_binary: PathBuf,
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

pub(crate) fn rollback_generation_after_install(
    previous_generation: Option<&str>,
    installed_generation: &str,
) -> Option<String> {
    let previous = previous_generation?;
    (valid_windows_generation_id(previous) && previous != installed_generation)
        .then(|| previous.to_owned())
}

pub(crate) fn write_rollback_record(
    path: &Path,
    record: &WindowsRollbackRecord,
) -> Result<(), String> {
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
    crate::service_manager::atomic_write_fsynced(path, &bytes, 0o600)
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
    if current == record.previous_generation {
        return Err(format!(
            "Windows rollback target {} is already runtime/current",
            record.previous_generation
        ));
    }
    let target_binary = generations_dir
        .join(&record.previous_generation)
        .join("herdr-mcp.exe");
    let meta = fs::symlink_metadata(&target_binary).map_err(|_| {
        format!(
            "Windows rollback target generation {} is not installed under runtime/generations",
            record.previous_generation
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "Windows rollback target binary is not a regular file: {}",
            target_binary.display()
        ));
    }
    Ok(WindowsRollbackPlan {
        current_generation: current.to_owned(),
        target_binary,
        record,
    })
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
            previous_run_value: Some(r#""C:\herdr\herdr-mcp.exe" service start"#.to_owned()),
            previous_link_enabled: true,
            current_generation_bytes: Some(format!("{previous_generation}\n").into_bytes()),
            startup_shortcut_bytes: Some(b"lnk-bytes".to_vec()),
            link_enabled_bytes: Some(b"1\n".to_vec()),
            runtime_control_bytes: Some(b"{\"desired_active\":\"old\"}\n".to_vec()),
            runtime_status_bytes: Some(b"{\"active_generation\":\"old\"}\n".to_vec()),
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
    fn rollback_record_round_trips_and_rejects_corrupt_or_oversized_files() {
        let root = unique_dir("record-rt");
        let path = root.join(WINDOWS_ROLLBACK_FILE);
        assert_eq!(read_rollback_record(&path).unwrap(), None);

        let record = sample_record("rust-0123456789abcdef");
        write_rollback_record(&path, &record).unwrap();
        assert_eq!(read_rollback_record(&path).unwrap(), Some(record));

        fs::write(&path, b"{not json").unwrap();
        assert!(read_rollback_record(&path).is_err());

        fs::write(
            &path,
            br#"{"schema_version":99,"previous_generation":"rust-0123456789abcdef","previous_startup_shortcut":true,"previous_run_value":null,"previous_link_enabled":false}"#,
        )
        .unwrap();
        assert!(read_rollback_record(&path).is_err());

        fs::write(
            &path,
            br#"{"schema_version":1,"previous_generation":"../bad","previous_startup_shortcut":true,"previous_run_value":null,"previous_link_enabled":false}"#,
        )
        .unwrap();
        assert!(read_rollback_record(&path).is_err());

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
    fn plan_windows_rollback_accepts_valid_previous_generation() {
        let root = unique_dir("plan-ok");
        let gens = root.join("generations");
        let prev_gen = "rust-0123456789abcdef";
        let curr_gen = "rust-fedcba9876543210";
        fs::create_dir_all(gens.join(prev_gen)).unwrap();
        let target_exe = gens.join(prev_gen).join("herdr-mcp.exe");
        fs::write(&target_exe, b"old-exe").unwrap();

        let record = sample_record(prev_gen);
        let plan = plan_windows_rollback(Some(record.clone()), Some(curr_gen), &gens, false, false)
            .unwrap();
        assert_eq!(plan.current_generation, curr_gen);
        assert_eq!(plan.target_binary, target_exe);
        assert_eq!(plan.record, record);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_windows_rollback_refuses_when_no_previous_generation_exists() {
        let root = unique_dir("plan-none");
        let err = plan_windows_rollback(
            None,
            Some("rust-fedcba9876543210"),
            &root.join("generations"),
            false,
            false,
        )
        .unwrap_err();
        assert!(err.contains("no recorded previous generation"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_windows_rollback_hints_restore_split_after_split_cutover() {
        let root = unique_dir("plan-split-hint");
        let err = plan_windows_rollback(
            None,
            Some("rust-fedcba9876543210"),
            &root.join("generations"),
            false,
            true,
        )
        .unwrap_err();
        assert!(err.contains("--restore-split"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_windows_rollback_refuses_legacy_split_same_gen_and_missing_binary() {
        let root = unique_dir("plan-guards");
        let gens = root.join("generations");
        let prev_gen = "rust-0123456789abcdef";
        let curr_gen = "rust-fedcba9876543210";
        let record = sample_record(prev_gen);

        let legacy_err =
            plan_windows_rollback(Some(record.clone()), Some(curr_gen), &gens, true, false)
                .unwrap_err();
        assert!(legacy_err.contains("requires an installed Windows single host"));

        let same_err =
            plan_windows_rollback(Some(record.clone()), Some(prev_gen), &gens, false, false)
                .unwrap_err();
        assert!(same_err.contains("already runtime/current"));

        let missing_curr_err =
            plan_windows_rollback(Some(record.clone()), None, &gens, false, false).unwrap_err();
        assert!(missing_curr_err.contains("generation marker is missing"));

        let missing_bin_err =
            plan_windows_rollback(Some(record), Some(curr_gen), &gens, false, false).unwrap_err();
        assert!(missing_bin_err.contains("not installed under runtime/generations"));

        let _ = fs::remove_dir_all(&root);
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
}
