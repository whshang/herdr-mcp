//! Bounded copy-truncate log rotation for managed runtime logs (`server.log` and
//! `health-watchdog.log`).
//!
//! Managed service owners (`launchd` / `systemd` / background watchdog) hold
//! open append file descriptors to these logs across restarts, so rotating by
//! renaming the active file would leave the process writing to an unlinked or
//! rotated inode. Copy-truncate preserves the active file descriptor while
//! capping disk usage.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::paths::RuntimePaths;

pub(crate) const SERVER_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
pub(crate) const SERVER_LOG_BACKUPS: usize = 2;
pub(crate) const WATCHDOG_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const WATCHDOG_LOG_BACKUPS: usize = 2;

fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

/// Rotate `path` via copy-truncate when it is a regular file larger than
/// `max_bytes`, keeping at most `max_backups` numbered `.1`..`.N` backups.
pub(crate) fn rotate_log_copy_truncate(
    path: &Path,
    max_bytes: u64,
    max_backups: usize,
) -> io::Result<bool> {
    if max_bytes == 0 || max_backups == 0 {
        return Ok(false);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() <= max_bytes {
        return Ok(false);
    }

    for idx in (1..max_backups).rev() {
        let src = backup_path(path, idx);
        let dst = backup_path(path, idx + 1);
        if fs::symlink_metadata(&src).is_ok() {
            let _ = fs::rename(&src, &dst);
        }
    }

    let first_backup = backup_path(path, 1);
    fs::copy(path, &first_backup)?;
    let file = OpenOptions::new().write(true).truncate(true).open(path)?;
    file.sync_data()?;
    Ok(true)
}

/// Best-effort rotation of `server.log` and `health-watchdog.log` under
/// `paths.config_dir`.
pub(crate) fn rotate_runtime_logs(paths: &RuntimePaths) {
    let _ = rotate_log_copy_truncate(
        &paths.config_dir.join("server.log"),
        SERVER_LOG_MAX_BYTES,
        SERVER_LOG_BACKUPS,
    );
    let _ = rotate_log_copy_truncate(
        &paths.config_dir.join("health-watchdog.log"),
        WATCHDOG_LOG_MAX_BYTES,
        WATCHDOG_LOG_BACKUPS,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-log-rotate-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn copy_truncate_rotates_and_caps_backups() {
        let dir = unique_test_dir("caps");
        let log = dir.join("server.log");
        fs::write(&log, vec![b'a'; 128]).expect("write initial");

        assert!(rotate_log_copy_truncate(&log, 64, 2).expect("first rotate"));
        assert_eq!(fs::metadata(&log).expect("meta").len(), 0);
        assert_eq!(fs::metadata(backup_path(&log, 1)).expect("b1").len(), 128);

        fs::write(&log, vec![b'b'; 96]).expect("write second");
        assert!(rotate_log_copy_truncate(&log, 64, 2).expect("second rotate"));
        assert_eq!(fs::metadata(&log).expect("meta").len(), 0);
        assert_eq!(fs::metadata(backup_path(&log, 1)).expect("b1").len(), 96);
        assert_eq!(fs::metadata(backup_path(&log, 2)).expect("b2").len(), 128);

        fs::write(&log, vec![b'c'; 80]).expect("write third");
        assert!(rotate_log_copy_truncate(&log, 64, 2).expect("third rotate"));
        assert_eq!(fs::metadata(backup_path(&log, 1)).expect("b1").len(), 80);
        assert_eq!(fs::metadata(backup_path(&log, 2)).expect("b2").len(), 96);
        assert!(!backup_path(&log, 3).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_missing_small_and_symlink_logs() {
        let dir = unique_test_dir("skip");
        let missing = dir.join("missing.log");
        assert!(!rotate_log_copy_truncate(&missing, 64, 2).expect("missing"));

        let small = dir.join("small.log");
        fs::write(&small, b"ok").expect("write small");
        assert!(!rotate_log_copy_truncate(&small, 64, 2).expect("small"));

        #[cfg(unix)]
        {
            let target = dir.join("target.log");
            fs::write(&target, vec![b'x'; 128]).expect("write target");
            let link = dir.join("link.log");
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            assert!(!rotate_log_copy_truncate(&link, 64, 2).expect("symlink"));
            assert_eq!(fs::metadata(&target).expect("target").len(), 128);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
