//! Shared strict read-only SQLite snapshot reader and `PENDING_BYTE` lock proof.
//!
//! Never creates, truncates, checkpoints, or deletes files or `-wal`/`-shm`
//! sidecars in the source directory. When `-wal` and `-shm` both exist, reads
//! directly through a registered strict read-only SQLite VFS (`readonly_shm=1`,
//! `xWrite`/`xTruncate`/`xDelete` -> `SQLITE_READONLY`, `xShmMap(extend!=0)` ->
//! `SQLITE_READONLY`, exclusive `xShmLock` -> `SQLITE_READONLY`, and forced
//! `SQLITE_READONLY` on `xShmMap` so SQLite stays in `WAL_SHM_RDONLY` even in
//! the same process as an RW writer). When `-shm` is absent, proves absence of
//! concurrent writers with a `F_WRLCK` on SQLite's `PENDING_BYTE` range before
//! copying into a private mode-`0700` temp directory.
//!
//! # POSIX Record-Lock Discipline
//!
//! On Linux, `F_OFD_SETLK` is attempted first (with `F_SETLK` fallback on `EINVAL`).
//! On macOS (which lacks `F_OFD_SETLK`), `F_SETLK` is process-scoped:
//! 1. **Single-fd invariant while locked**: POSIX `fcntl(F_SETLK)` releases all
//!    locks held by the process on an inode whenever *any* descriptor to that
//!    inode is closed. While `PendingByteWriteLock` is held, callers and identity
//!    checks MUST NOT open or close any second descriptor to the database inode
//!    (identity checks use `statat` on the directory fd and `fstat` on the
//!    lock-holding fd).
//! 2. **Same-process SQLite connections**: A process-scoped lock cannot conflict
//!    with another SQLite connection open in the same process, and closing a
//!    same-process connection on the same file would drop the lock. Callers MUST
//!    NOT hold any open `StateStore`, `UpdateStore`, or `rusqlite::Connection`
//!    to the target database while invoking `ro_snapshot` readers.

use rusqlite::{Connection, OptionalExtension, config::DbConfig, ffi};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, fstat, openat, statat};
use std::ffi::{c_int, c_void};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SQLITE_PENDING_BYTE: libc::off_t = 0x4000_0000;
const SQLITE_PENDING_LEN: libc::off_t = 512;
const STRICT_RO_VFS_NAME: &str = "herdr_strict_ro_unix";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileObjectIdentity {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Debug)]
pub(crate) struct TempSnapshotDir(PathBuf);

impl Drop for TempSnapshotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) enum LockedSnapshotOutcome {
    RetryLiveWal,
    Fatal(String),
}

pub(crate) struct PinnedDb {
    _dir_fd: fs::File,
    pub(crate) dir_fd: fs::File,
    _db_fd: fs::File,
    pub(crate) db_path: PathBuf,
    pub(crate) dir_id: FileObjectIdentity,
    pub(crate) db_id: FileObjectIdentity,
}

/// Holds the `PENDING_BYTE` write lock (`F_OFD_SETLK` on Linux when supported,
/// `F_SETLK` on macOS) and every file descriptor opened during the locked window.
///
/// # Drop Order Invariant
///
/// On macOS (`F_SETLK` is process-scoped), closing *any* file descriptor that
/// refers to the locked database inode releases the process's record lock on
/// that inode. Because Rust runs `Drop::drop(&mut self)` before dropping any
/// struct fields, `Drop::drop` explicitly unlocks `self.file` FIRST and only
/// afterwards does the compiler drop `self.file` and `self.retained_fds` (in
/// field declaration order). Pushing every descriptor opened while the lock is
/// held (such as `-wal` before its `fstat` alias check) into `retained_fds`
/// guarantees that even if `-wal` turns out to be a hardlink to the database
/// inode or returns an error mid-copy, its descriptor is never closed while the
/// `PENDING_BYTE` lock is still held.
struct PendingByteWriteLock {
    file: fs::File,
    lock_cmd: c_int,
    retained_fds: Vec<fs::File>,
}

impl PendingByteWriteLock {
    fn retain_fd(&mut self, fd: fs::File) -> &mut fs::File {
        self.retained_fds.push(fd);
        self.retained_fds
            .last_mut()
            .expect("just pushed retained fd")
    }
}

impl Drop for PendingByteWriteLock {
    fn drop(&mut self) {
        // Explicit F_UNLCK runs here BEFORE `self.file` and `self.retained_fds`
        // are dropped, so no descriptor close can prematurely drop F_SETLK.
        let fl = libc::flock {
            l_start: SQLITE_PENDING_BYTE,
            l_len: SQLITE_PENDING_LEN,
            l_pid: 0,
            l_type: libc::F_UNLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        unsafe {
            let _ = libc::fcntl(self.file.as_raw_fd(), self.lock_cmd, &fl);
        }
    }
}

fn acquire_pending_byte_write_lock(
    lock_fd: fs::File,
) -> Result<PendingByteWriteLock, std::io::Error> {
    let fl = libc::flock {
        l_start: SQLITE_PENDING_BYTE,
        l_len: SQLITE_PENDING_LEN,
        l_pid: 0,
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    #[cfg(target_os = "linux")]
    {
        let ofd_rc = unsafe { libc::fcntl(lock_fd.as_raw_fd(), libc::F_OFD_SETLK, &fl) };
        if ofd_rc == 0 {
            return Ok(PendingByteWriteLock {
                file: lock_fd,
                lock_cmd: libc::F_OFD_SETLK,
                retained_fds: Vec::new(),
            });
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINVAL) {
            return Err(err);
        }
    }
    let lock_rc = unsafe { libc::fcntl(lock_fd.as_raw_fd(), libc::F_SETLK, &fl) };
    if lock_rc == 0 {
        Ok(PendingByteWriteLock {
            file: lock_fd,
            lock_cmd: libc::F_SETLK,
            retained_fds: Vec::new(),
        })
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingByteLockTestPoint {
    AfterVerifyBeforeCopy,
    BeforeWalOpen,
    OnWalAliasRefusalBeforeUnlock,
    AfterCopyBeforeUnlock,
}

#[cfg(test)]
type PendingByteLockHookFn = Box<dyn FnMut(PendingByteLockTestPoint)>;

#[cfg(test)]
std::thread_local! {
    static PENDING_BYTE_LOCK_TEST_HOOK: std::cell::RefCell<Option<PendingByteLockHookFn>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) struct PendingByteLockHookGuard;

#[cfg(test)]
impl PendingByteLockHookGuard {
    pub(crate) fn install(hook: impl FnMut(PendingByteLockTestPoint) + 'static) -> Self {
        PENDING_BYTE_LOCK_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for PendingByteLockHookGuard {
    fn drop(&mut self) {
        PENDING_BYTE_LOCK_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
fn fire_pending_byte_lock_hook(point: PendingByteLockTestPoint) {
    PENDING_BYTE_LOCK_TEST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(point);
        }
    });
}

pub(crate) fn identity_from_meta(meta: &fs::Metadata) -> FileObjectIdentity {
    FileObjectIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[allow(clippy::unnecessary_cast)]
pub(crate) fn identity_from_stat(st: &Stat) -> FileObjectIdentity {
    FileObjectIdentity {
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
    }
}

pub(crate) fn validate_clean_absolute_path(path: &Path, label: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{label} must be an absolute path"));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!("{label} must not contain '..'"));
        }
    }
    Ok(())
}

pub(crate) fn open_pinned_dir_tree(real_dir: &Path, label: &str) -> Result<fs::File, String> {
    let mut dir = fs::File::from(
        openat(
            rustix::fs::CWD,
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot open root for {label}: {error}"))?,
    );
    for component in real_dir.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let next = openat(
                    &dir,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|error| {
                    format!(
                        "cannot pin directory component {} for {label}: {error}",
                        name.to_string_lossy()
                    )
                })?;
                dir = fs::File::from(next);
            }
            _ => return Err(format!("{label} contains invalid path component")),
        }
    }
    Ok(dir)
}

pub(crate) fn inspect_optional_regular_at(
    dir_fd: &fs::File,
    name: &str,
    label: &str,
) -> Result<Option<Stat>, String> {
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return Err(format!("{label} is not a real file"));
            }
            Ok(Some(st))
        }
        Err(error) if error == rustix::io::Errno::NOENT => Ok(None),
        Err(error) => Err(format!("cannot inspect {label}: {error}")),
    }
}

pub(crate) fn sqlite_file_uri(path: &Path, query: &str) -> Result<String, String> {
    use std::fmt::Write;
    let raw = path
        .to_str()
        .ok_or_else(|| "database path is not valid UTF-8".to_owned())?;
    let mut out = String::from("file:");
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    if !query.is_empty() {
        out.push('?');
        out.push_str(query);
    }
    Ok(out)
}

pub(crate) fn open_strict_ro_vfs_connection(
    db_path: &Path,
    label: &str,
) -> Result<Connection, String> {
    ensure_strict_ro_vfs_registered()?;
    let uri = sqlite_file_uri(db_path, "mode=ro&readonly_shm=1")?;
    let conn = Connection::open_with_flags_and_vfs(
        uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        STRICT_RO_VFS_NAME,
    )
    .map_err(|error| format!("cannot open {label} read-only: {error}"))?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|error| {
            format!("cannot disable close checkpoint on read-only {label} open: {error}")
        })?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|error| format!("cannot configure {label} timeout: {error}"))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|error| format!("cannot enforce read-only {label} query: {error}"))?;
    Ok(conn)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_locked_private_snapshot_connection(
    dir_fd: &fs::File,
    db_name: &str,
    db_identity: FileObjectIdentity,
    has_wal: bool,
    verify_identity: impl Fn(&fs::File) -> Result<(), String>,
    max_db_bytes: u64,
    max_wal_bytes: u64,
    label: &str,
    for_vacuum_rw: bool,
) -> Result<(Connection, TempSnapshotDir), LockedSnapshotOutcome> {
    let wal_name = format!("{db_name}-wal");
    let shm_name = format!("{db_name}-shm");
    let journal_name = format!("{db_name}-journal");

    let lock_fd = fs::File::from(
        openat(
            dir_fd,
            db_name,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!(
                "cannot open {label} for exclusive read probe: {error}"
            ))
        })?,
    );
    let lock_stat = fstat(&lock_fd)
        .map_err(|error| LockedSnapshotOutcome::Fatal(format!("cannot stat {label}: {error}")))?;
    if identity_from_stat(&lock_stat) != db_identity {
        return Err(LockedSnapshotOutcome::Fatal(format!(
            "{label} changed before exclusive lock"
        )));
    }

    let mut locked = match acquire_pending_byte_write_lock(lock_fd) {
        Ok(locked) => locked,
        Err(err) => {
            let raw = err.raw_os_error();
            if matches!(raw, Some(libc::EAGAIN | libc::EACCES)) {
                let wal_now =
                    inspect_optional_regular_at(dir_fd, &wal_name, &format!("{label} WAL"))
                        .map_err(LockedSnapshotOutcome::Fatal)?
                        .is_some();
                let shm_now =
                    inspect_optional_regular_at(dir_fd, &shm_name, &format!("{label} SHM"))
                        .map_err(LockedSnapshotOutcome::Fatal)?
                        .is_some();
                if !for_vacuum_rw && wal_now && shm_now {
                    return Err(LockedSnapshotOutcome::RetryLiveWal);
                }
                return Err(LockedSnapshotOutcome::Fatal(format!(
                    "{label} is locked by an active connection without WAL SHM"
                )));
            }
            return Err(LockedSnapshotOutcome::Fatal(format!(
                "cannot acquire exclusive read lock on {label}: {err}"
            )));
        }
    };

    // Single-fd invariant: `verify_identity` must NOT open/close another fd on `db_identity`.
    verify_identity(&locked.file).map_err(LockedSnapshotOutcome::Fatal)?;
    let shm_now = inspect_optional_regular_at(dir_fd, &shm_name, &format!("{label} SHM"))
        .map_err(LockedSnapshotOutcome::Fatal)?
        .is_some();
    if shm_now {
        drop(locked);
        if !for_vacuum_rw {
            return Err(LockedSnapshotOutcome::RetryLiveWal);
        }
        return Err(LockedSnapshotOutcome::Fatal(format!(
            "{label} has an active WAL SHM writer; refusing snapshot"
        )));
    }
    let journal_now =
        inspect_optional_regular_at(dir_fd, &journal_name, &format!("{label} journal"))
            .map_err(LockedSnapshotOutcome::Fatal)?;
    if journal_now.is_some_and(|st| st.st_size > 0) {
        return Err(LockedSnapshotOutcome::Fatal(format!(
            "{label} has an active rollback journal"
        )));
    }

    #[cfg(test)]
    fire_pending_byte_lock_hook(PendingByteLockTestPoint::AfterVerifyBeforeCopy);

    static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);
    let temp_root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let snap_dir = temp_root.join(format!(
        "herdr-sqlite-ro-{}-{seq}-{now_ms}",
        std::process::id()
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&snap_dir)
        .map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!(
                "cannot create read-only snapshot directory: {error}"
            ))
        })?;
    let temp_guard = TempSnapshotDir(snap_dir.clone());

    let snap_db = snap_dir.join(db_name);
    copy_locked_file_to_private(&mut locked.file, &snap_db, max_db_bytes, label)
        .map_err(LockedSnapshotOutcome::Fatal)?;

    let copied_wal = if has_wal {
        let wal_stat = inspect_optional_regular_at(dir_fd, &wal_name, &format!("{label} WAL"))
            .map_err(LockedSnapshotOutcome::Fatal)?;
        if let Some(st) = wal_stat {
            if identity_from_stat(&st) == db_identity {
                #[cfg(test)]
                fire_pending_byte_lock_hook(
                    PendingByteLockTestPoint::OnWalAliasRefusalBeforeUnlock,
                );
                return Err(LockedSnapshotOutcome::Fatal(format!(
                    "{label} WAL aliases the database file"
                )));
            }
            #[cfg(test)]
            fire_pending_byte_lock_hook(PendingByteLockTestPoint::BeforeWalOpen);
            match openat(
                dir_fd,
                &wal_name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    // Retain the opened fd inside `locked` BEFORE inspecting or
                    // returning: if `-wal` was swapped to a hardlink of `db_name`
                    // after `statat`, closing it before unlocking `locked` would
                    // drop macOS's process-scoped `F_SETLK` on `db_identity`.
                    let wal_file = locked.retain_fd(fs::File::from(fd));
                    let opened_wal_stat = fstat(&*wal_file).map_err(|error| {
                        LockedSnapshotOutcome::Fatal(format!(
                            "cannot stat opened {label} WAL: {error}"
                        ))
                    })?;
                    if FileType::from_raw_mode(opened_wal_stat.st_mode) != FileType::RegularFile {
                        return Err(LockedSnapshotOutcome::Fatal(format!(
                            "{label} WAL is not a real file"
                        )));
                    }
                    if identity_from_stat(&opened_wal_stat) == db_identity {
                        #[cfg(test)]
                        fire_pending_byte_lock_hook(
                            PendingByteLockTestPoint::OnWalAliasRefusalBeforeUnlock,
                        );
                        return Err(LockedSnapshotOutcome::Fatal(format!(
                            "{label} WAL aliases the database file"
                        )));
                    }
                    copy_locked_file_to_private(
                        wal_file,
                        &snap_dir.join(&wal_name),
                        max_wal_bytes,
                        &format!("{label} WAL"),
                    )
                    .map_err(LockedSnapshotOutcome::Fatal)?;
                    true
                }
                Err(error) if error == rustix::io::Errno::NOENT => false,
                Err(error) if error == rustix::io::Errno::LOOP => {
                    return Err(LockedSnapshotOutcome::Fatal(format!(
                        "{label} WAL is not a real file"
                    )));
                }
                Err(error) => {
                    return Err(LockedSnapshotOutcome::Fatal(format!(
                        "cannot open {label} WAL: {error}"
                    )));
                }
            }
        } else {
            false
        }
    } else {
        false
    };

    #[cfg(test)]
    fire_pending_byte_lock_hook(PendingByteLockTestPoint::AfterCopyBeforeUnlock);

    drop(locked);

    let conn = if for_vacuum_rw || copied_wal {
        Connection::open_with_flags(
            &snap_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!("cannot open {label} snapshot: {error}"))
        })?
    } else {
        let uri = sqlite_file_uri(&snap_db, "immutable=1").map_err(LockedSnapshotOutcome::Fatal)?;
        Connection::open_with_flags(
            uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!("cannot open immutable {label} snapshot: {error}"))
        })?
    };

    conn.busy_timeout(Duration::from_secs(5)).map_err(|error| {
        LockedSnapshotOutcome::Fatal(format!(
            "cannot configure {label} snapshot timeout: {error}"
        ))
    })?;
    if !for_vacuum_rw {
        if copied_wal {
            conn.query_row("SELECT 1 FROM sqlite_schema LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map_err(|error| {
                LockedSnapshotOutcome::Fatal(format!(
                    "cannot replay {label} snapshot sidecar: {error}"
                ))
            })?;
        }
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|error| {
                LockedSnapshotOutcome::Fatal(format!(
                    "cannot enforce query_only on {label} snapshot: {error}"
                ))
            })?;
    }

    Ok((conn, temp_guard))
}

pub(crate) fn pin_existing_db(
    dir: &Path,
    db_name: &str,
    label: &str,
) -> Result<Option<PinnedDb>, String> {
    if !dir.is_absolute() {
        // Callers may pass either an absolute path or a path that has not been
        // checked yet; validate after checking existence? Require absolute path
        // for security, matching updater_store.rs.
        return Err(format!("{label} directory must be an absolute path"));
    }
    validate_clean_absolute_path(dir, &format!("{label} directory"))?;
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("{label} directory is not a real directory"));
            }
            meta
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot inspect {label} directory: {error}"));
        }
    };
    let expected_dir_id = identity_from_meta(&dir_meta);
    let real_dir = fs::canonicalize(dir)
        .map_err(|error| format!("cannot canonicalize {label} directory: {error}"))?;
    let real_meta = fs::symlink_metadata(&real_dir)
        .map_err(|error| format!("cannot inspect canonical {label} directory: {error}"))?;
    if real_meta.file_type().is_symlink()
        || !real_meta.is_dir()
        || identity_from_meta(&real_meta) != expected_dir_id
    {
        return Err(format!("{label} directory changed during resolution"));
    }
    let dir_fd = open_pinned_dir_tree(&real_dir, &format!("{label} directory"))?;
    let dir_stat =
        fstat(&dir_fd).map_err(|error| format!("cannot stat pinned {label} directory: {error}"))?;
    let dir_id = identity_from_stat(&dir_stat);
    if dir_id != expected_dir_id {
        return Err(format!("{label} directory identity mismatch"));
    }

    let db_fd = match openat(
        &dir_fd,
        db_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(fd) => fs::File::from(fd),
        Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
        Err(error) if error == rustix::io::Errno::LOOP => {
            return Err(format!("{label} is not a real file"));
        }
        Err(error) => {
            return Err(format!("cannot open {label}: {error}"));
        }
    };
    let db_stat = fstat(&db_fd).map_err(|error| format!("cannot stat {label}: {error}"))?;
    if FileType::from_raw_mode(db_stat.st_mode) != FileType::RegularFile {
        return Err(format!("{label} is not a real file"));
    }

    // Also hold a duplicate dir_fd or re-use dir_fd directly; we return a dup'd handle
    // or simply expose dir_fd while keeping _dir_fd unnecessary since dir_fd IS the pinned fd.
    let dir_fd_dup = dir_fd
        .try_clone()
        .map_err(|error| format!("cannot clone pinned {label} directory handle: {error}"))?;
    Ok(Some(PinnedDb {
        _dir_fd: dir_fd,
        dir_fd: dir_fd_dup,
        _db_fd: db_fd,
        db_path: real_dir.join(db_name),
        dir_id,
        db_id: identity_from_stat(&db_stat),
    }))
}

/// Verify directory and database object identity WITHOUT opening/closing a second
/// file descriptor on `db_name`, preserving any held POSIX `F_SETLK` record lock.
fn verify_pinned_db_identity_via_fd(
    dir: &Path,
    db_name: &str,
    expected: &PinnedDb,
    lock_fd: Option<&fs::File>,
    label: &str,
) -> Result<(), String> {
    validate_clean_absolute_path(dir, &format!("{label} directory"))?;
    let dir_meta = fs::symlink_metadata(dir)
        .map_err(|error| format!("{label} disappeared during read: {error}"))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(format!("{label} directory is not a real directory"));
    }
    let expected_dir_id = identity_from_meta(&dir_meta);
    let real_dir = fs::canonicalize(dir)
        .map_err(|error| format!("cannot canonicalize {label} directory: {error}"))?;
    let real_meta = fs::symlink_metadata(&real_dir)
        .map_err(|error| format!("cannot inspect canonical {label} directory: {error}"))?;
    if real_meta.file_type().is_symlink()
        || !real_meta.is_dir()
        || identity_from_meta(&real_meta) != expected_dir_id
    {
        return Err(format!("{label} directory changed during resolution"));
    }
    let dir_fd = open_pinned_dir_tree(&real_dir, &format!("{label} directory"))?;
    let dir_stat =
        fstat(&dir_fd).map_err(|error| format!("cannot stat pinned {label} directory: {error}"))?;
    let dir_id = identity_from_stat(&dir_stat);
    if dir_id != expected.dir_id {
        return Err(format!("{label} object identity changed"));
    }
    let db_stat = statat(&dir_fd, db_name, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
        if error == rustix::io::Errno::NOENT {
            format!("{label} disappeared during read")
        } else {
            format!("cannot inspect {label}: {error}")
        }
    })?;
    if FileType::from_raw_mode(db_stat.st_mode) != FileType::RegularFile {
        return Err(format!("{label} is not a real file"));
    }
    if identity_from_stat(&db_stat) != expected.db_id {
        return Err(format!("{label} object identity changed"));
    }
    if let Some(fd) = lock_fd {
        let fd_stat = fstat(fd).map_err(|error| format!("cannot stat locked {label}: {error}"))?;
        if FileType::from_raw_mode(fd_stat.st_mode) != FileType::RegularFile
            || identity_from_stat(&fd_stat) != expected.db_id
        {
            return Err(format!("{label} object identity changed"));
        }
    }
    Ok(())
}

pub(crate) fn read_existing_db_in_single_ro_tx<T>(
    dir: &Path,
    db_name: &str,
    max_db_bytes: u64,
    max_wal_bytes: u64,
    label: &str,
    mut read_fn: impl FnMut(&Connection) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let wal_name = format!("{db_name}-wal");
    let shm_name = format!("{db_name}-shm");
    let journal_name = format!("{db_name}-journal");

    for attempt in 0..2 {
        let Some(pinned) = pin_existing_db(dir, db_name, label)? else {
            return Ok(None);
        };
        let journal = inspect_optional_regular_at(
            &pinned.dir_fd,
            &journal_name,
            &format!("{label} journal"),
        )?;
        if journal.is_some_and(|st| st.st_size > 0) {
            return Err(format!("{label} has an active rollback journal"));
        }
        let has_wal =
            inspect_optional_regular_at(&pinned.dir_fd, &wal_name, &format!("{label} WAL"))?
                .is_some();
        let has_shm =
            inspect_optional_regular_at(&pinned.dir_fd, &shm_name, &format!("{label} SHM"))?
                .is_some();

        if !has_wal && has_shm {
            return Err(format!("{label} has -shm without -wal"));
        }

        let value = if has_wal && has_shm {
            let result = (|| -> Result<T, String> {
                let conn = open_strict_ro_vfs_connection(&pinned.db_path, label)?;
                let tx = conn.unchecked_transaction().map_err(|error| {
                    format!("cannot start read-only {label} transaction: {error}")
                })?;
                read_fn(&tx)
            })();
            match result {
                Ok(value) => value,
                Err(error) => {
                    let wal_now = inspect_optional_regular_at(
                        &pinned.dir_fd,
                        &wal_name,
                        &format!("{label} WAL"),
                    )?
                    .is_some();
                    let shm_now = inspect_optional_regular_at(
                        &pinned.dir_fd,
                        &shm_name,
                        &format!("{label} SHM"),
                    )?
                    .is_some();
                    if attempt == 0 && (!wal_now || !shm_now) {
                        continue;
                    }
                    return Err(error);
                }
            }
        } else {
            match open_locked_private_snapshot_connection(
                &pinned.dir_fd,
                db_name,
                pinned.db_id,
                has_wal,
                |lock_fd| {
                    verify_pinned_db_identity_via_fd(dir, db_name, &pinned, Some(lock_fd), label)
                },
                max_db_bytes,
                max_wal_bytes,
                label,
                false,
            ) {
                Ok((conn, _temp_dir)) => {
                    let tx = conn.unchecked_transaction().map_err(|error| {
                        format!("cannot start read-only {label} transaction: {error}")
                    })?;
                    read_fn(&tx)?
                }
                Err(LockedSnapshotOutcome::RetryLiveWal) if attempt == 0 => {
                    continue;
                }
                Err(LockedSnapshotOutcome::RetryLiveWal) => {
                    return Err(format!("{label} transitioned concurrently during read"));
                }
                Err(LockedSnapshotOutcome::Fatal(error)) => return Err(error),
            }
        };

        verify_pinned_db_identity_via_fd(dir, db_name, &pinned, None, label)?;
        return Ok(Some(value));
    }
    Err(format!("{label} changed concurrently during read"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn open_existing_db_readonly_connection(
    dir: &Path,
    db_name: &str,
    max_db_bytes: u64,
    max_wal_bytes: u64,
    label: &str,
) -> Result<(Connection, Option<TempSnapshotDir>), String> {
    let wal_name = format!("{db_name}-wal");
    let shm_name = format!("{db_name}-shm");
    let journal_name = format!("{db_name}-journal");

    for attempt in 0..2 {
        let Some(pinned) = pin_existing_db(dir, db_name, label)? else {
            return Err(format!("{label} is missing"));
        };
        let journal = inspect_optional_regular_at(
            &pinned.dir_fd,
            &journal_name,
            &format!("{label} journal"),
        )?;
        if journal.is_some_and(|st| st.st_size > 0) {
            return Err(format!("{label} has an active rollback journal"));
        }
        let has_wal =
            inspect_optional_regular_at(&pinned.dir_fd, &wal_name, &format!("{label} WAL"))?
                .is_some();
        let has_shm =
            inspect_optional_regular_at(&pinned.dir_fd, &shm_name, &format!("{label} SHM"))?
                .is_some();
        if !has_wal && has_shm {
            return Err(format!("{label} has -shm without -wal"));
        }

        let (conn, temp_dir) = if has_wal && has_shm {
            match open_strict_ro_vfs_connection(&pinned.db_path, label) {
                Ok(conn) => (conn, None),
                Err(error) => {
                    let wal_now = inspect_optional_regular_at(
                        &pinned.dir_fd,
                        &wal_name,
                        &format!("{label} WAL"),
                    )?
                    .is_some();
                    let shm_now = inspect_optional_regular_at(
                        &pinned.dir_fd,
                        &shm_name,
                        &format!("{label} SHM"),
                    )?
                    .is_some();
                    if attempt == 0 && (!wal_now || !shm_now) {
                        continue;
                    }
                    return Err(error);
                }
            }
        } else {
            match open_locked_private_snapshot_connection(
                &pinned.dir_fd,
                db_name,
                pinned.db_id,
                has_wal,
                |lock_fd| {
                    verify_pinned_db_identity_via_fd(dir, db_name, &pinned, Some(lock_fd), label)
                },
                max_db_bytes,
                max_wal_bytes,
                label,
                false,
            ) {
                Ok((conn, temp_dir)) => (conn, Some(temp_dir)),
                Err(LockedSnapshotOutcome::RetryLiveWal) if attempt == 0 => {
                    continue;
                }
                Err(LockedSnapshotOutcome::RetryLiveWal) => {
                    return Err(format!("{label} transitioned concurrently during open"));
                }
                Err(LockedSnapshotOutcome::Fatal(error)) => return Err(error),
            }
        };

        verify_pinned_db_identity_via_fd(dir, db_name, &pinned, None, label)?;
        return Ok((conn, temp_dir));
    }
    Err(format!("{label} changed concurrently during open"))
}

pub(crate) fn open_existing_db_for_vacuum(
    db_path: &Path,
    max_db_bytes: u64,
    max_wal_bytes: u64,
    label: &str,
) -> Result<(Connection, TempSnapshotDir), String> {
    let dir = db_path
        .parent()
        .ok_or_else(|| format!("{label} path has no parent directory"))?;
    let db_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{label} path has invalid filename"))?;
    let pinned = pin_existing_db(dir, db_name, label)?
        .ok_or_else(|| format!("{label} {} does not exist", db_path.display()))?;
    let journal = inspect_optional_regular_at(
        &pinned.dir_fd,
        &format!("{db_name}-journal"),
        &format!("{label} journal"),
    )?;
    if journal.is_some_and(|st| st.st_size > 0) {
        return Err(format!("{label} has an active rollback journal"));
    }
    let has_wal = inspect_optional_regular_at(
        &pinned.dir_fd,
        &format!("{db_name}-wal"),
        &format!("{label} WAL"),
    )?
    .is_some();
    let has_shm = inspect_optional_regular_at(
        &pinned.dir_fd,
        &format!("{db_name}-shm"),
        &format!("{label} SHM"),
    )?
    .is_some();
    if has_shm {
        return Err(format!(
            "{label} has an active WAL SHM file; refusing vacuum snapshot"
        ));
    }
    match open_locked_private_snapshot_connection(
        &pinned.dir_fd,
        db_name,
        pinned.db_id,
        has_wal,
        |lock_fd| verify_pinned_db_identity_via_fd(dir, db_name, &pinned, Some(lock_fd), label),
        max_db_bytes,
        max_wal_bytes,
        label,
        true,
    ) {
        Ok(pair) => {
            verify_pinned_db_identity_via_fd(dir, db_name, &pinned, None, label)?;
            Ok(pair)
        }
        Err(LockedSnapshotOutcome::RetryLiveWal) => Err(format!(
            "{label} gained an active WAL SHM writer during vacuum snapshot"
        )),
        Err(LockedSnapshotOutcome::Fatal(error)) => Err(error),
    }
}

fn copy_locked_file_to_private(
    reader: &mut fs::File,
    dst: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<(), String> {
    let meta = reader
        .metadata()
        .map_err(|error| format!("cannot inspect opened {label}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("{label} is not a real file"));
    }
    if meta.len() > max_bytes {
        return Err(format!("{label} exceeds maximum size"));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("cannot seek {label}: {error}"))?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds maximum size"));
    }
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)
        .map_err(|error| format!("cannot stage {label} snapshot: {error}"))?;
    writer
        .write_all(&bytes)
        .map_err(|error| format!("cannot write {label} snapshot: {error}"))?;
    Ok(())
}

#[repr(C)]
struct StrictRoFile {
    base: ffi::sqlite3_file,
    real: *mut ffi::sqlite3_file,
}

static BASE_UNIX_VFS: OnceLock<usize> = OnceLock::new();
static STRICT_RO_VFS_REG: OnceLock<Result<(), String>> = OnceLock::new();

const fn make_ro_io_methods(version: c_int) -> ffi::sqlite3_io_methods {
    ffi::sqlite3_io_methods {
        iVersion: version,
        xClose: Some(ro_io_close),
        xRead: Some(ro_io_read),
        xWrite: Some(ro_io_write),
        xTruncate: Some(ro_io_truncate),
        xSync: Some(ro_io_sync),
        xFileSize: Some(ro_io_file_size),
        xLock: Some(ro_io_lock),
        xUnlock: Some(ro_io_unlock),
        xCheckReservedLock: Some(ro_io_check_reserved_lock),
        xFileControl: Some(ro_io_file_control),
        xSectorSize: Some(ro_io_sector_size),
        xDeviceCharacteristics: Some(ro_io_device_characteristics),
        xShmMap: if version >= 2 {
            Some(ro_io_shm_map)
        } else {
            None
        },
        xShmLock: if version >= 2 {
            Some(ro_io_shm_lock)
        } else {
            None
        },
        xShmBarrier: if version >= 2 {
            Some(ro_io_shm_barrier)
        } else {
            None
        },
        xShmUnmap: if version >= 2 {
            Some(ro_io_shm_unmap)
        } else {
            None
        },
        xFetch: if version >= 3 {
            Some(ro_io_fetch)
        } else {
            None
        },
        xUnfetch: if version >= 3 {
            Some(ro_io_unfetch)
        } else {
            None
        },
    }
}

static RO_IO_METHODS_V1: ffi::sqlite3_io_methods = make_ro_io_methods(1);
static RO_IO_METHODS_V2: ffi::sqlite3_io_methods = make_ro_io_methods(2);
static RO_IO_METHODS_V3: ffi::sqlite3_io_methods = make_ro_io_methods(3);

fn ensure_strict_ro_vfs_registered() -> Result<(), String> {
    STRICT_RO_VFS_REG
        .get_or_init(|| {
            let base = unsafe { ffi::sqlite3_vfs_find(c"unix".as_ptr()) };
            if base.is_null() {
                return Err("SQLite unix VFS is unavailable".to_owned());
            }
            let _ = BASE_UNIX_VFS.set(base as usize);
            let mut vfs = unsafe { *base };
            vfs.szOsFile = std::mem::size_of::<StrictRoFile>() as c_int;
            vfs.zName = c"herdr_strict_ro_unix".as_ptr();
            vfs.pNext = ptr::null_mut();
            vfs.xOpen = Some(ro_vfs_open);
            vfs.xDelete = Some(ro_vfs_delete);
            let vfs_ptr = Box::into_raw(Box::new(vfs));
            let rc = unsafe { ffi::sqlite3_vfs_register(vfs_ptr, 0) };
            if rc != ffi::SQLITE_OK {
                unsafe {
                    drop(Box::from_raw(vfs_ptr));
                }
                return Err(format!("cannot register strict read-only VFS: rc={rc}"));
            }
            Ok(())
        })
        .clone()
}

unsafe extern "C" fn ro_vfs_open(
    _vfs: *mut ffi::sqlite3_vfs,
    z_name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    if z_name.is_null() || file.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let Some(&base_addr) = BASE_UNIX_VFS.get() else {
        return ffi::SQLITE_CANTOPEN;
    };
    let base = base_addr as *mut ffi::sqlite3_vfs;
    let Some(base_open) = (unsafe { (*base).xOpen }) else {
        return ffi::SQLITE_CANTOPEN;
    };
    let stripped = (flags
        & !(ffi::SQLITE_OPEN_READWRITE
            | ffi::SQLITE_OPEN_CREATE
            | ffi::SQLITE_OPEN_EXCLUSIVE
            | ffi::SQLITE_OPEN_DELETEONCLOSE))
        | ffi::SQLITE_OPEN_READONLY;

    let sz = unsafe { (*base).szOsFile };
    let real = unsafe { ffi::sqlite3_malloc(sz) } as *mut ffi::sqlite3_file;
    if real.is_null() {
        return ffi::SQLITE_NOMEM;
    }
    unsafe {
        ptr::write_bytes(real as *mut u8, 0, sz as usize);
    }

    let mut base_out_flags: c_int = 0;
    let rc = unsafe { base_open(base, z_name, real, stripped, &mut base_out_flags) };
    if rc != ffi::SQLITE_OK {
        unsafe {
            ffi::sqlite3_free(real.cast());
        }
        return rc;
    }
    if !out_flags.is_null() {
        unsafe {
            *out_flags = base_out_flags;
        }
    }

    let rf = file.cast::<StrictRoFile>();
    unsafe {
        (*rf).base.pMethods = ptr::null();
        (*rf).real = real;
        let real_methods = (*real).pMethods;
        if !real_methods.is_null() {
            (*rf).base.pMethods = match (*real_methods).iVersion {
                v if v >= 3 => &RO_IO_METHODS_V3,
                2 => &RO_IO_METHODS_V2,
                _ => &RO_IO_METHODS_V1,
            };
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn ro_vfs_delete(
    _vfs: *mut ffi::sqlite3_vfs,
    _z_name: *const std::ffi::c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe fn real_file(file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
    unsafe { (*file.cast::<StrictRoFile>()).real }
}

unsafe extern "C" fn ro_io_close(file: *mut ffi::sqlite3_file) -> c_int {
    let rf = file.cast::<StrictRoFile>();
    let real = unsafe { (*rf).real };
    if real.is_null() {
        return ffi::SQLITE_OK;
    }
    let rc = match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xClose) } {
        Some(f) => unsafe { f(real) },
        None => ffi::SQLITE_OK,
    };
    unsafe {
        (*rf).real = ptr::null_mut();
        ffi::sqlite3_free(real.cast());
    }
    rc
}

unsafe extern "C" fn ro_io_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amt: c_int,
    ofst: ffi::sqlite3_int64,
) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xRead) } {
        Some(f) => unsafe { f(real, buf, amt, ofst) },
        None => ffi::SQLITE_IOERR_READ,
    }
}

unsafe extern "C" fn ro_io_write(
    _file: *mut ffi::sqlite3_file,
    _buf: *const c_void,
    _amt: c_int,
    _ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn ro_io_truncate(
    _file: *mut ffi::sqlite3_file,
    _size: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn ro_io_sync(_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn ro_io_file_size(
    file: *mut ffi::sqlite3_file,
    size: *mut ffi::sqlite3_int64,
) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xFileSize) } {
        Some(f) => unsafe { f(real, size) },
        None => ffi::SQLITE_IOERR_FSTAT,
    }
}

unsafe extern "C" fn ro_io_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xLock) } {
        Some(f) => unsafe { f(real, level) },
        None => ffi::SQLITE_IOERR_LOCK,
    }
}

unsafe extern "C" fn ro_io_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xUnlock) } {
        Some(f) => unsafe { f(real, level) },
        None => ffi::SQLITE_IOERR_UNLOCK,
    }
}

unsafe extern "C" fn ro_io_check_reserved_lock(
    file: *mut ffi::sqlite3_file,
    res_out: *mut c_int,
) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xCheckReservedLock) } {
        Some(f) => unsafe { f(real, res_out) },
        None => ffi::SQLITE_IOERR_CHECKRESERVEDLOCK,
    }
}

unsafe extern "C" fn ro_io_file_control(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    if op == ffi::SQLITE_FCNTL_SIZE_HINT {
        return ffi::SQLITE_NOTFOUND;
    }
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xFileControl) } {
        Some(f) => unsafe { f(real, op, arg) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn ro_io_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xSectorSize) } {
        Some(f) => unsafe { f(real) },
        None => 4096,
    }
}

unsafe extern "C" fn ro_io_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe {
        (*real)
            .pMethods
            .as_ref()
            .and_then(|m| m.xDeviceCharacteristics)
    } {
        Some(f) => unsafe { f(real) },
        None => 0,
    }
}

unsafe extern "C" fn ro_io_shm_map(
    file: *mut ffi::sqlite3_file,
    pg: c_int,
    pgsz: c_int,
    extend: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    if extend != 0 {
        return ffi::SQLITE_READONLY;
    }
    let real = unsafe { real_file(file) };
    let Some(f) = (unsafe { (*real).pMethods.as_ref().and_then(|m| m.xShmMap) }) else {
        return ffi::SQLITE_IOERR_SHMMAP;
    };
    let rc = unsafe { f(real, pg, pgsz, 0, pp) };
    // Force WAL_SHM_RDONLY even if an RW connection in the same process already mapped pShmNode.
    if rc == ffi::SQLITE_OK {
        ffi::SQLITE_READONLY
    } else {
        rc
    }
}

unsafe extern "C" fn ro_io_shm_lock(
    file: *mut ffi::sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    if (flags & ffi::SQLITE_SHM_LOCK) != 0 && (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0 {
        return ffi::SQLITE_READONLY;
    }
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xShmLock) } {
        Some(f) => unsafe { f(real, offset, n, flags) },
        None => ffi::SQLITE_IOERR_SHMLOCK,
    }
}

unsafe extern "C" fn ro_io_shm_barrier(file: *mut ffi::sqlite3_file) {
    let real = unsafe { real_file(file) };
    if let Some(f) = unsafe { (*real).pMethods.as_ref().and_then(|m| m.xShmBarrier) } {
        unsafe { f(real) };
    }
}

unsafe extern "C" fn ro_io_shm_unmap(file: *mut ffi::sqlite3_file, _delete_flag: c_int) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xShmUnmap) } {
        Some(f) => unsafe { f(real, 0) },
        None => ffi::SQLITE_OK,
    }
}

unsafe extern "C" fn ro_io_fetch(
    file: *mut ffi::sqlite3_file,
    ofst: ffi::sqlite3_int64,
    amt: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xFetch) } {
        Some(f) => unsafe { f(real, ofst, amt, pp) },
        None => {
            if !pp.is_null() {
                unsafe {
                    *pp = ptr::null_mut();
                }
            }
            ffi::SQLITE_OK
        }
    }
}

unsafe extern "C" fn ro_io_unfetch(
    file: *mut ffi::sqlite3_file,
    ofst: ffi::sqlite3_int64,
    p: *mut c_void,
) -> c_int {
    let real = unsafe { real_file(file) };
    match unsafe { (*real).pMethods.as_ref().and_then(|m| m.xUnfetch) } {
        Some(f) => unsafe { f(real, ofst, p) },
        None => ffi::SQLITE_OK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_RO_LOCK_TEST: AtomicU64 = AtomicU64::new(0);

    #[test]
    #[ignore = "isolated external-process probe for PENDING_BYTE lock lifetime"]
    fn pending_byte_lock_probe_child() {
        let db_path = PathBuf::from(std::env::var_os("HERDR_TEST_LOCK_PROBE_DB").unwrap());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        let mut fl_get = libc::flock {
            l_start: SQLITE_PENDING_BYTE,
            l_len: SQLITE_PENDING_LEN,
            l_pid: 0,
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        let get_rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl_get) };
        assert_eq!(
            get_rc,
            0,
            "F_GETLK failed: {}",
            std::io::Error::last_os_error()
        );

        let fl_try = libc::flock {
            l_start: SQLITE_PENDING_BYTE,
            l_len: SQLITE_PENDING_LEN,
            l_pid: 0,
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        let set_rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl_try) };
        if set_rc == 0 {
            let fl_un = libc::flock {
                l_start: SQLITE_PENDING_BYTE,
                l_len: SQLITE_PENDING_LEN,
                l_pid: 0,
                l_type: libc::F_UNLCK as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
            };
            unsafe {
                let _ = libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl_un);
            }
            println!("LOCK_STATUS=free");
        } else {
            let err = std::io::Error::last_os_error();
            assert!(
                matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)),
                "unexpected F_SETLK error: {err}"
            );
            println!("LOCK_STATUS=held:{}", fl_get.l_pid);
        }
    }

    fn probe_pending_byte_lock_external(db_path: &Path) -> String {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                "state_store::ro_snapshot::tests::pending_byte_lock_probe_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HERDR_TEST_LOCK_PROBE_DB", db_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("external lock probe timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "probe failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout
            .lines()
            .find_map(|line| line.split_once("LOCK_STATUS=").map(|(_, rest)| rest))
            .unwrap_or_else(|| panic!("missing LOCK_STATUS in probe output: {stdout}"))
            .trim()
            .to_owned()
    }

    #[test]
    fn pending_byte_lock_stays_held_in_external_process_across_entire_snapshot_copy() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(
                "herdr-ro-lock-lifetime-{}-{}",
                std::process::id(),
                NEXT_RO_LOCK_TEST.fetch_add(1, Ordering::Relaxed)
            ));
        let config_dir = root.join("config");
        let state_db = config_dir.join("state.db");

        // 1. Test StateStore snapshot read (`state.db` without -wal/-shm).
        {
            let store = crate::state_store::StateStore::open_in_dir(&config_dir, "state").unwrap();
            drop(store);
            assert!(
                !config_dir.join("state.db-shm").exists(),
                "cleanly closed StateStore must not leave -shm"
            );

            let observed: Rc<RefCell<Vec<(PendingByteLockTestPoint, String)>>> =
                Rc::new(RefCell::new(Vec::new()));
            let observed_clone = Rc::clone(&observed);
            let probe_path = state_db.clone();
            let _guard = PendingByteLockHookGuard::install(move |point| {
                let status = probe_pending_byte_lock_external(&probe_path);
                observed_clone.borrow_mut().push((point, status));
            });

            let schema = read_existing_db_in_single_ro_tx(
                &config_dir,
                "state.db",
                16 * 1024 * 1024,
                32 * 1024 * 1024,
                "state database",
                |conn| {
                    crate::state_store::schema::i64_schema_version(conn).map_err(|e| e.to_string())
                },
            )
            .unwrap();
            assert_eq!(schema, Some(crate::state_store::SCHEMA_VERSION));

            let points = observed.borrow();
            assert_eq!(
                points.len(),
                2,
                "expected both lock checkpoints: {points:?}"
            );
            assert_eq!(points[0].0, PendingByteLockTestPoint::AfterVerifyBeforeCopy);
            assert_eq!(points[1].0, PendingByteLockTestPoint::AfterCopyBeforeUnlock);
            for (point, status) in points.iter() {
                assert!(
                    status.starts_with("held:"),
                    "external probe saw `{status}` instead of held at {point:?}"
                );
                #[cfg(target_os = "macos")]
                assert_eq!(status, &format!("held:{}", std::process::id()));
            }
        }
        assert_eq!(probe_pending_byte_lock_external(&state_db), "free");

        // 2. Test UpdateStore snapshot read (`update/state.db` without -wal/-shm).
        let paths = crate::paths::RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: None,
            config_dir: config_dir.clone(),
        };
        let update_db = config_dir.join("update").join("state.db");
        {
            let store = crate::updater_store::UpdateStore::open(&paths).unwrap();
            drop(store);
            assert!(
                !config_dir.join("update").join("state.db-shm").exists(),
                "cleanly closed UpdateStore must not leave -shm"
            );

            let observed: Rc<RefCell<Vec<(PendingByteLockTestPoint, String)>>> =
                Rc::new(RefCell::new(Vec::new()));
            let observed_clone = Rc::clone(&observed);
            let probe_path = update_db.clone();
            let _guard = PendingByteLockHookGuard::install(move |point| {
                let status = probe_pending_byte_lock_external(&probe_path);
                observed_clone.borrow_mut().push((point, status));
            });

            let snap = crate::updater_store::UpdateStore::read_existing_job_snapshot(
                &paths,
                "upd-missing",
            )
            .unwrap();
            assert!(snap.is_none());

            let points = observed.borrow();
            assert_eq!(
                points.len(),
                2,
                "expected both lock checkpoints: {points:?}"
            );
            assert_eq!(points[0].0, PendingByteLockTestPoint::AfterVerifyBeforeCopy);
            assert_eq!(points[1].0, PendingByteLockTestPoint::AfterCopyBeforeUnlock);
            for (point, status) in points.iter() {
                assert!(
                    status.starts_with("held:"),
                    "external probe saw `{status}` instead of held at {point:?}"
                );
                #[cfg(target_os = "macos")]
                assert_eq!(status, &format!("held:{}", std::process::id()));
            }
        }
        assert_eq!(probe_pending_byte_lock_external(&update_db), "free");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_byte_lock_refuses_toctou_wal_hardlink_without_dropping_lock() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(
                "herdr-ro-wal-toctou-{}-{}",
                std::process::id(),
                NEXT_RO_LOCK_TEST.fetch_add(1, Ordering::Relaxed)
            ));
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let db_path = config_dir.join("state.db");
        let wal_path = config_dir.join("state.db-wal");
        let shm_path = config_dir.join("state.db-shm");

        // Create a WAL-mode database with an uncheckpointed -wal and no -shm.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO kv (k, v) VALUES ('k1', 'in_wal');",
            )
            .unwrap();
        }
        if shm_path.exists() {
            fs::remove_file(&shm_path).unwrap();
        }
        assert!(wal_path.is_file(), "expected real -wal file");

        let observed: Rc<RefCell<Vec<(PendingByteLockTestPoint, String)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let observed_clone = Rc::clone(&observed);
        let swap_db = db_path.clone();
        let swap_wal = wal_path.clone();
        let probe_db = db_path.clone();
        let _guard = PendingByteLockHookGuard::install(move |point| match point {
            PendingByteLockTestPoint::BeforeWalOpen => {
                fs::remove_file(&swap_wal).unwrap();
                fs::hard_link(&swap_db, &swap_wal).unwrap();
            }
            PendingByteLockTestPoint::OnWalAliasRefusalBeforeUnlock => {
                let status = probe_pending_byte_lock_external(&probe_db);
                observed_clone.borrow_mut().push((point, status));
            }
            PendingByteLockTestPoint::AfterVerifyBeforeCopy
            | PendingByteLockTestPoint::AfterCopyBeforeUnlock => {}
        });

        let err = read_existing_db_in_single_ro_tx(
            &config_dir,
            "state.db",
            16 * 1024 * 1024,
            32 * 1024 * 1024,
            "state database",
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(
            err.contains("WAL aliases the database file"),
            "unexpected error: {err}"
        );

        let points = observed.borrow();
        assert_eq!(points.len(), 1, "expected alias refusal hook: {points:?}");
        assert_eq!(
            points[0].0,
            PendingByteLockTestPoint::OnWalAliasRefusalBeforeUnlock
        );
        assert!(
            points[0].1.starts_with("held:"),
            "lock dropped early on alias refusal: {:?}",
            points[0]
        );
        #[cfg(target_os = "macos")]
        assert_eq!(points[0].1, format!("held:{}", std::process::id()));

        assert_eq!(probe_pending_byte_lock_external(&db_path), "free");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_byte_lock_copies_real_wal_under_held_lock() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(
                "herdr-ro-wal-copy-{}-{}",
                std::process::id(),
                NEXT_RO_LOCK_TEST.fetch_add(1, Ordering::Relaxed)
            ));
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let db_path = config_dir.join("state.db");
        let wal_path = config_dir.join("state.db-wal");
        let shm_path = config_dir.join("state.db-shm");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO kv (k, v) VALUES ('wal_only_key', 'wal_only_value');",
            )
            .unwrap();
        }
        if shm_path.exists() {
            fs::remove_file(&shm_path).unwrap();
        }
        let wal_bytes_before = fs::read(&wal_path).unwrap();
        assert!(!wal_bytes_before.is_empty(), "expected non-empty -wal");
        assert!(!shm_path.exists());

        let observed: Rc<RefCell<Vec<(PendingByteLockTestPoint, String)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let observed_clone = Rc::clone(&observed);
        let probe_db = db_path.clone();
        let _guard = PendingByteLockHookGuard::install(move |point| {
            let status = probe_pending_byte_lock_external(&probe_db);
            observed_clone.borrow_mut().push((point, status));
        });

        let val: Option<String> = read_existing_db_in_single_ro_tx(
            &config_dir,
            "state.db",
            16 * 1024 * 1024,
            32 * 1024 * 1024,
            "state database",
            |conn| {
                conn.query_row("SELECT v FROM kv WHERE k = 'wal_only_key'", [], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        assert_eq!(val.as_deref(), Some("wal_only_value"));

        let points = observed.borrow();
        assert_eq!(
            points.iter().map(|(point, _)| *point).collect::<Vec<_>>(),
            vec![
                PendingByteLockTestPoint::AfterVerifyBeforeCopy,
                PendingByteLockTestPoint::BeforeWalOpen,
                PendingByteLockTestPoint::AfterCopyBeforeUnlock,
            ]
        );
        for (point, status) in points.iter() {
            assert!(
                status.starts_with("held:"),
                "external probe saw `{status}` instead of held at {point:?}"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(status, &format!("held:{}", std::process::id()));
        }
        assert_eq!(probe_pending_byte_lock_external(&db_path), "free");
        assert!(!shm_path.exists());
        assert_eq!(fs::read(&wal_path).unwrap(), wal_bytes_before);
        let _ = fs::remove_dir_all(&root);
    }
}
