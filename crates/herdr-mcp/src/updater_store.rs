use crate::paths::RuntimePaths;
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use rusqlite::params;
use rusqlite::{Connection, OptionalExtension};
use std::fs::{self, OpenOptions};
#[cfg(target_os = "macos")]
use std::io::Read;
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const UPDATE_STORE_SCHEMA_VERSION: i64 = 3;
const META_SCHEMA_VERSION: &str = "schema_version";

const UPDATE_STORE_MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS update_jobs (
    job_id       TEXT PRIMARY KEY NOT NULL,
    version      TEXT NOT NULL,
    target       TEXT NOT NULL,
    asset_name   TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    binary_path  TEXT NOT NULL,
    state        TEXT NOT NULL,
    detail       TEXT,
    worker_pid   INTEGER,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_update_jobs_created
    ON update_jobs(created_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_update_jobs_active
    ON update_jobs((1)) WHERE state IN ('queued', 'installing');
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateJobRecord {
    pub job_id: String,
    pub version: String,
    pub target: String,
    pub asset_name: String,
    pub sha256: String,
    pub binary_path: String,
    pub state_schema_source: i64,
    pub state_schema_target: i64,
    pub state: String,
    pub detail: Option<String>,
    pub worker_pid: Option<u32>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug)]
pub struct UpdateStore {
    conn: Connection,
    _guard: MaintenanceLock,
}

impl UpdateStore {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn finish_install(&self, job_id: &str, detail: &str, now: i64) -> Result<(), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        self.update_update_job(job_id, "succeeded", Some(detail), None, now)?;
        migrate(&tx)?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn open(paths: &RuntimePaths) -> Result<Self, String> {
        let guard = maintenance_lock(paths, false)?;
        let dir = paths.config_dir.join("update");
        let path = dir.join("state.db");
        prepare_database_file(&path)?;
        let mut conn = Connection::open(&path)
            .map_err(|error| format!("cannot open update state database: {error}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|error| format!("cannot configure update state timeout: {error}"))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .map_err(|error| format!("cannot configure update state database: {error}"))?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        )
        .map_err(|e| e.to_string())?;
        let version = read_schema_version(&tx)?;
        if version == 0 {
            migrate(&tx)?;
        } else if !(1..=UPDATE_STORE_SCHEMA_VERSION).contains(&version) {
            return Err(format!(
                "update state schema version {version} is newer than this binary supports ({UPDATE_STORE_SCHEMA_VERSION}); run herdr-mcp update repair"
            ));
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Self {
            conn,
            _guard: guard,
        })
    }

    fn job_query(&self, filter: &str) -> Result<String, String> {
        Self::job_query_on(&self.conn, filter)
    }

    fn job_query_on(conn: &Connection, filter: &str) -> Result<String, String> {
        let version = read_schema_version(conn)?;
        let source = if version >= 3 {
            "state_schema_source"
        } else {
            "coalesce(json_extract(meta.value, '$[0]'),15)"
        };
        let target = if version >= 2 {
            "state_schema_target"
        } else {
            "coalesce(json_extract(meta.value, '$[1]'),15)"
        };
        let join = if version < 3 {
            "LEFT JOIN meta ON meta.key='job-schema:' || job_id"
        } else {
            ""
        };
        Ok(format!(
            "SELECT job_id, version, target, asset_name, sha256, binary_path,
                          {source}, {target}, state, detail, worker_pid, created_at, updated_at
                    FROM update_jobs {join} {filter}"
        ))
    }

    #[cfg(test)]
    fn schema_version(&self) -> Result<i64, String> {
        read_schema_version(&self.conn)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub fn create_update_job(&self, record: &UpdateJobRecord) -> Result<(), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        let version = read_schema_version(&tx)?;
        let (columns, values) = match version {
            1 => ("", ""),
            2 => ("state_schema_target,", "?8,"),
            _ => ("state_schema_source, state_schema_target,", "?7, ?8,"),
        };
        if version < 3 {
            tx.execute(
                "INSERT INTO meta(key,value) VALUES ('job-schema:' || ?1,json_array(?2,?3))",
                params![
                    record.job_id,
                    record.state_schema_source,
                    record.state_schema_target
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            &format!(
                "INSERT INTO update_jobs (
                    job_id, version, target, asset_name, sha256, binary_path,
                    {columns} state, detail, worker_pid, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, {values} ?9, ?10, ?11, ?12, ?13)"
            ),
            params![
                record.job_id,
                record.version,
                record.target,
                record.asset_name,
                record.sha256,
                record.binary_path,
                record.state_schema_source,
                record.state_schema_target,
                record.state,
                bounded_detail(record.detail.as_deref()),
                record.worker_pid.map(i64::from),
                record.created_at,
                record.updated_at,
            ],
        )
        .map_err(|error| format!("cannot create update job: {error}"))?;
        tx.commit().map_err(|e| e.to_string())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub fn update_update_job(
        &self,
        job_id: &str,
        state: &str,
        detail: Option<&str>,
        worker_pid: Option<u32>,
        now_ms: i64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE update_jobs
                 SET state = ?2, detail = ?3,
                     worker_pid = COALESCE(?4, worker_pid), updated_at = ?5
                 WHERE job_id = ?1",
                params![
                    job_id,
                    state,
                    bounded_detail(detail),
                    worker_pid.map(i64::from),
                    now_ms,
                ],
            )
            .map_err(|error| format!("cannot update update job: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!("update job transition updated {changed} rows"))
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn fail_active_update_job(
        &self,
        job_id: &str,
        detail: &str,
        now_ms: i64,
    ) -> Result<bool, String> {
        let changed = self
            .conn
            .execute(
                "UPDATE update_jobs
                 SET state = 'failed', detail = ?2, updated_at = ?3
                 WHERE job_id = ?1 AND state IN ('queued', 'installing')",
                params![job_id, bounded_detail(Some(detail)), now_ms],
            )
            .map_err(|error| format!("cannot fail active update job: {error}"))?;
        Ok(changed == 1)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub fn set_update_worker_pid(
        &self,
        job_id: &str,
        worker_pid: u32,
        now_ms: i64,
    ) -> Result<(), String> {
        let changed = self
            .conn
            .execute(
                "UPDATE update_jobs SET worker_pid = ?2, updated_at = ?3 WHERE job_id = ?1",
                params![job_id, i64::from(worker_pid), now_ms],
            )
            .map_err(|error| format!("cannot record update worker pid: {error}"))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(format!(
                "update worker pid transition updated {changed} rows"
            ))
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub fn update_job(&self, job_id: &str) -> Result<Option<UpdateJobRecord>, String> {
        self.conn
            .query_row(
                &self.job_query("WHERE job_id = ?1")?,
                [job_id],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read update job: {error}"))
    }

    /// Read an existing update job without acquiring `maintenance.lock`, creating/chmodding/migrating
    /// `update/state.db`, or creating `-wal`/`-shm` sidecars in `update/`.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_existing_job(
        paths: &RuntimePaths,
        job_id: &str,
    ) -> Result<Option<UpdateJobRecord>, String> {
        const MAX_READ_DB_BYTES: u64 = 16 * 1024 * 1024;
        const MAX_READ_WAL_BYTES: u64 = 32 * 1024 * 1024;

        struct TempSnapshotDir(PathBuf);
        impl Drop for TempSnapshotDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn copy_regular_nofollow(
            src: &Path,
            dst: &Path,
            max_bytes: u64,
            label: &str,
        ) -> Result<bool, String> {
            match fs::symlink_metadata(src) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(format!("{label} is not a real file"));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(format!("cannot inspect {label}: {error}")),
            }
            let mut reader = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(src)
                .map_err(|error| format!("cannot open {label}: {error}"))?;
            let meta = reader
                .metadata()
                .map_err(|error| format!("cannot inspect opened {label}: {error}"))?;
            if !meta.is_file() {
                return Err(format!("{label} is not a real file"));
            }
            if meta.len() > max_bytes {
                return Err(format!("{label} exceeds maximum size"));
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            (&mut reader)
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
            std::io::Write::write_all(&mut writer, &bytes)
                .map_err(|error| format!("cannot write {label} snapshot: {error}"))?;
            Ok(true)
        }

        fn sqlite_file_uri(path: &Path) -> Result<String, String> {
            use std::fmt::Write;
            let raw = path
                .to_str()
                .ok_or_else(|| "snapshot path is not valid UTF-8".to_owned())?;
            let mut out = String::from("file:");
            for byte in raw.as_bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'~')
                {
                    out.push(*byte as char);
                } else {
                    let _ = write!(out, "%{byte:02X}");
                }
            }
            out.push_str("?immutable=1");
            Ok(out)
        }

        let update_dir = paths.config_dir.join("update");
        for dir in [&paths.config_dir, &update_dir] {
            let meta = fs::symlink_metadata(dir)
                .map_err(|error| format!("cannot inspect update state directory: {error}"))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("update state path is not a real directory".to_owned());
            }
        }
        let db_path = update_dir.join("state.db");
        match fs::symlink_metadata(&db_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err("update state database is not a real file".to_owned());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!("cannot inspect update state database: {error}"));
            }
        }

        static SNAP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temp_root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let seq = SNAP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let snap_dir = temp_root.join(format!(
            "herdr-update-ro-{}-{seq}-{}",
            std::process::id(),
            crate::updater::now_ms_i64()
        ));
        std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
            .create(&snap_dir)
            .map_err(|error| format!("cannot create read-only snapshot directory: {error}"))?;
        let _guard = TempSnapshotDir(snap_dir.clone());

        let snap_db = snap_dir.join("state.db");
        if !copy_regular_nofollow(
            &db_path,
            &snap_db,
            MAX_READ_DB_BYTES,
            "update state database",
        )? {
            return Ok(None);
        }
        let has_wal = copy_regular_nofollow(
            &update_dir.join("state.db-wal"),
            &snap_dir.join("state.db-wal"),
            MAX_READ_WAL_BYTES,
            "update state WAL",
        )?;

        let conn = if has_wal {
            Connection::open_with_flags(
                &snap_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        } else {
            let uri = sqlite_file_uri(&snap_db)?;
            Connection::open_with_flags(
                uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_URI
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        }
        .map_err(|error| format!("cannot open update state database snapshot: {error}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|error| format!("cannot configure update state timeout: {error}"))?;
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|error| format!("cannot enforce read-only update state query: {error}"))?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|error| format!("cannot start read-only update transaction: {error}"))?;
        let version = read_schema_version(&tx)?;
        if !(1..=UPDATE_STORE_SCHEMA_VERSION).contains(&version) {
            return Err("unsupported update schema".to_owned());
        }
        tx.query_row(
            &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
            [job_id],
            decode_update_job,
        )
        .optional()
        .map_err(|error| format!("cannot read update job: {error}"))
    }

    pub fn latest_update_job(&self) -> Result<Option<UpdateJobRecord>, String> {
        self.conn
            .query_row(
                &self.job_query("ORDER BY created_at DESC LIMIT 1")?,
                [],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read latest update job: {error}"))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn active_update_job(&self) -> Result<Option<UpdateJobRecord>, String> {
        self.conn
            .query_row(
                &self.job_query(
                    "WHERE state IN ('queued', 'installing') ORDER BY created_at DESC LIMIT 1",
                )?,
                [],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read active update job: {error}"))
    }
}

fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current = read_schema_version(tx)?;
    if current == 0 {
        tx.execute_batch(UPDATE_STORE_MIGRATION_V1)
            .map_err(|error| format!("update state migration v1 failed: {error}"))?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [META_SCHEMA_VERSION],
        )
        .map_err(|error| format!("cannot record update state schema version: {error}"))?;
    }
    if current < 2 {
        tx.execute(
            "ALTER TABLE update_jobs ADD COLUMN state_schema_target INTEGER NOT NULL DEFAULT 15",
            [],
        )
        .map_err(|error| format!("update state migration v2 failed: {error}"))?;
        tx.execute(
            "UPDATE meta SET value = '2' WHERE key = ?1",
            [META_SCHEMA_VERSION],
        )
        .map_err(|error| format!("cannot record update state schema version 2: {error}"))?;
    }
    if current < 3 {
        tx.execute(
            "ALTER TABLE update_jobs ADD COLUMN state_schema_source INTEGER NOT NULL DEFAULT 15",
            [],
        )
        .map_err(|error| format!("update state migration v3 failed: {error}"))?;
        tx.execute(
            "UPDATE meta SET value = '3' WHERE key = ?1",
            [META_SCHEMA_VERSION],
        )
        .map_err(|error| format!("cannot record update state schema version 3: {error}"))?;
        tx.execute_batch(
            "UPDATE update_jobs SET state_schema_source=json_extract(meta.value,'$[0]'),
                            state_schema_target=json_extract(meta.value,'$[1]')
                          FROM meta WHERE meta.key='job-schema:' || job_id",
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn read_schema_version(conn: &Connection) -> Result<i64, String> {
    let value = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_SCHEMA_VERSION],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("cannot read update state schema version: {error}"))?;
    match value {
        None => Ok(0),
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| format!("invalid update state schema version {value:?}")),
    }
}

#[derive(Debug)]
pub struct MaintenanceLock(fs::File);

impl Drop for MaintenanceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn maintenance_lock(paths: &RuntimePaths, exclusive: bool) -> Result<MaintenanceLock, String> {
    ensure_real_dir(&paths.config_dir)?;
    let dir = paths.config_dir.join("update");
    ensure_real_dir(&dir)?;
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let guard = options
        .open(dir.join("maintenance.lock"))
        .map_err(|e| e.to_string())?;
    if exclusive {
        guard.try_lock()
    } else {
        guard.try_lock_shared()
    }
    .map_err(|e| format!("update store is in use; cannot acquire maintenance lock: {e}"))?;
    Ok(MaintenanceLock(guard))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn refuse_active_job(conn: &Connection) -> Result<(), String> {
    let error = |e| format!("cannot verify update job lease: {e}");
    let mut statement = conn
        .prepare(
            "SELECT worker_pid, updated_at FROM update_jobs WHERE state IN ('queued','installing')",
        )
        .map_err(error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, Option<u32>>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(error)?;
    let now = crate::updater::now_ms_i64();
    for row in rows {
        let (pid, updated_at) = row.map_err(error)?;
        if crate::updater::update_job_is_live(pid, updated_at, now) {
            return Err("an active update job holds the single-writer lease; retry after the worker exits or the 30-second startup window expires".into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn archive_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let dir = parent.join(format!("{name}-{stamp}"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot create private archive: {e}"))?;
    Ok(dir)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn repair(paths: &RuntimePaths) -> Result<PathBuf, String> {
    let _guard = maintenance_lock(paths, true)?;
    let dir = paths.config_dir.join("update");
    let db = fs::canonicalize(&dir)
        .map_err(|e| e.to_string())?
        .join("state.db");
    let conn = Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("cannot open existing update store: {e}"))?;
    if read_schema_version(&conn)? <= UPDATE_STORE_SCHEMA_VERSION {
        return Err("update store is not newer than this binary; nothing archived".into());
    }
    refuse_active_job(&conn)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|e| format!("cannot consolidate update store journal: {e}"))?;
    if mode != "delete" {
        return Err("cannot consolidate update store journal".into());
    }
    conn.execute_batch("BEGIN EXCLUSIVE")
        .map_err(|e| e.to_string())?;
    refuse_active_job(&conn)?;
    let archive = archive_dir(&dir, "state-archive")?.join("state.db");
    fs::rename(db, &archive).map_err(|e| format!("cannot archive update store: {e}"))?;
    Ok(archive)
}

fn prepare_database_file(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err("update state database is not a real file".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|error| format!("cannot create update state database: {error}"))?;
            #[cfg(not(unix))]
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|error| format!("cannot create update state database: {error}"))?;
        }
        Err(error) => return Err(format!("cannot inspect update state database: {error}")),
    }
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot secure update state database: {error}"))?;
    Ok(())
}

fn ensure_real_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("update state path is not a real directory".to_owned());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|error| format!("cannot create update state directory: {error}"))?;
        }
        Err(error) => return Err(format!("cannot inspect update state directory: {error}")),
    }
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure update state directory: {error}"))?;
    Ok(())
}

fn decode_update_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<UpdateJobRecord> {
    let worker_pid = row
        .get::<_, Option<i64>>(10)?
        .and_then(|value| u32::try_from(value).ok());
    Ok(UpdateJobRecord {
        job_id: row.get(0)?,
        version: row.get(1)?,
        target: row.get(2)?,
        asset_name: row.get(3)?,
        sha256: row.get(4)?,
        binary_path: row.get(5)?,
        state_schema_source: row.get(6)?,
        state_schema_target: row.get(7)?,
        state: row.get(8)?,
        detail: row.get(9)?,
        worker_pid,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn bounded_detail(value: Option<&str>) -> Option<String> {
    value.map(|value| {
        let mut text = value.to_owned();
        if text.len() > 512 {
            text.truncate(512);
        }
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[cfg(unix)]
    #[test]
    fn released_maintenance_lock_allows_open_before_forked_child_exits() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (root, paths) = fixture();
        let guard = maintenance_lock(&paths, true).unwrap();
        assert!(UpdateStore::open(&paths).is_err());
        let (parent, child) = UnixStream::pair().unwrap();
        child
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let parent_fd = parent.as_raw_fd();
        let child_fd = child.as_raw_fd();
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe {
                libc::close(parent_fd);
                let mut byte = 0u8;
                let result = libc::read(child_fd, (&mut byte as *mut u8).cast(), 1);
                libc::_exit(if result == 0 { 0 } else { 1 });
            }
        }
        drop(child);
        drop(guard);
        let reopened = UpdateStore::open(&paths);
        parent.shutdown(std::net::Shutdown::Write).unwrap();
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(status, 0);
        drop(reopened.unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    fn fixture() -> (std::path::PathBuf, RuntimePaths) {
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-updater-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let config_dir = root.join("config");
        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: Some(root.join("herdr.sock")),
            config_dir,
        };
        (root, paths)
    }

    fn job(id: &str, state: &str, created_at: i64) -> UpdateJobRecord {
        UpdateJobRecord {
            job_id: id.to_owned(),
            version: "9.9.9".to_owned(),
            target: "aarch64-apple-darwin".to_owned(),
            asset_name: "herdr-mcp-9.9.9-aarch64-apple-darwin".to_owned(),
            sha256: "a".repeat(64),
            binary_path: "/tmp/herdr-mcp-candidate".to_owned(),
            state_schema_source: 15,
            state_schema_target: 15,
            state: state.to_owned(),
            detail: Some("x".repeat(900)),
            worker_pid: None,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn updater_state_is_isolated_durable_bounded_and_single_active() {
        let (root, paths) = fixture();
        {
            let store = UpdateStore::open(&paths).unwrap();
            assert_eq!(store.schema_version().unwrap(), 3);
            assert!(!paths.config_dir.join("state.db").exists());
            store
                .create_update_job(&job("upd-test-12345678", "queued", 10))
                .unwrap();
            assert!(
                store
                    .create_update_job(&job("upd-test-second", "queued", 11))
                    .is_err()
            );
            store
                .set_update_worker_pid("upd-test-12345678", 1234, 11)
                .unwrap();
            store
                .update_update_job(
                    "upd-test-12345678",
                    "installing",
                    Some(&"y".repeat(900)),
                    None,
                    12,
                )
                .unwrap();
            let record = store.latest_update_job().unwrap().unwrap();
            assert_eq!(record.state, "installing");
            assert_eq!(record.worker_pid, Some(1234));
            assert_eq!(record.detail.as_ref().unwrap().len(), 512);
            let url_columns = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('update_jobs') WHERE name LIKE '%url%'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap();
            assert_eq!(url_columns, 0);
        }
        let reopened = UpdateStore::open(&paths).unwrap();
        assert_eq!(
            reopened
                .update_job("upd-test-12345678")
                .unwrap()
                .unwrap()
                .state,
            "installing"
        );
        drop(reopened);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn updater_state_future_schema_fails_closed() {
        let (root, paths) = fixture();
        {
            let store = UpdateStore::open(&paths).unwrap();
            store
                .conn
                .execute(
                    "UPDATE meta SET value = '4' WHERE key = ?1",
                    [META_SCHEMA_VERSION],
                )
                .unwrap();
        }
        assert!(UpdateStore::open(&paths).unwrap_err().contains("newer"));
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let db = paths.config_dir.join("update/state.db");
            let conn = Connection::open(&db).unwrap();
            conn.execute("INSERT INTO update_jobs VALUES ('active','','','','','','queued',NULL,NULL,0,?1,15,15)",[crate::updater::now_ms_i64()]).unwrap();
            assert!(repair(&paths).unwrap_err().contains("lease"));
            conn.execute(
                "UPDATE update_jobs SET state='installing', updated_at=0, worker_pid=?1",
                [std::process::id()],
            )
            .unwrap();
            assert!(repair(&paths).unwrap_err().contains("lease"));
            conn.execute("UPDATE update_jobs SET worker_pid=NULL", [])
                .unwrap();
            drop(conn);
            let archived = repair(&paths).unwrap();
            assert_eq!(
                fs::metadata(archived.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            let archived = Connection::open(archived).unwrap();
            assert_eq!(read_schema_version(&archived).unwrap(), 4);
            assert_eq!(
                archived
                    .query_row("SELECT state FROM update_jobs", [], |row| row
                        .get::<_, String>(0))
                    .unwrap(),
                "installing"
            );
            assert!(
                UpdateStore::open(&paths)
                    .unwrap()
                    .latest_update_job()
                    .unwrap()
                    .is_none()
            );
        }
        fs::remove_dir_all(root).ok();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn failed_candidate_preserves_old_store_until_successful_install() {
        for version in [1, 2] {
            let (root, paths) = fixture();
            let dir = paths.config_dir.join("update");
            fs::create_dir_all(&dir).unwrap();
            let db = dir.join("state.db");
            let old = Connection::open(&db).unwrap();
            old.execute_batch(UPDATE_STORE_MIGRATION_V1).unwrap();
            old.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL)")
                .unwrap();
            if version == 2 {
                old.execute_batch("ALTER TABLE update_jobs ADD COLUMN state_schema_target INTEGER NOT NULL DEFAULT 15").unwrap();
            }
            old.execute(
                "INSERT INTO meta VALUES ('schema_version',?1)",
                [version.to_string()],
            )
            .unwrap();
            let store = UpdateStore::open(&paths).unwrap();
            let mut first = job("first", "queued", 1);
            first.state_schema_target = 16;
            store.create_update_job(&first).unwrap();
            assert_eq!(
                store
                    .active_update_job()
                    .unwrap()
                    .unwrap()
                    .state_schema_target,
                16
            );
            store
                .update_update_job("first", "failed", None, None, 2)
                .unwrap();
            assert_eq!(read_schema_version(&old).unwrap(), version);
            assert_eq!(
                old.query_row("SELECT state FROM update_jobs", [], |row| row
                    .get::<_, String>(0))
                    .unwrap(),
                "failed"
            );
            store
                .create_update_job(&job("second", "installing", 3))
                .unwrap();
            store.finish_install("second", "healthy", 4).unwrap();
            let current = UpdateStore::open(&paths).unwrap();
            assert_eq!(
                current.schema_version().unwrap(),
                UPDATE_STORE_SCHEMA_VERSION
            );
            assert_eq!(
                current
                    .update_job("first")
                    .unwrap()
                    .unwrap()
                    .state_schema_target,
                16
            );
            assert_eq!(
                current.latest_update_job().unwrap().unwrap().state,
                "succeeded"
            );
            drop((current, store, old));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn updater_state_refuses_symlink_database() {
        use std::os::unix::fs::symlink;

        let (root, paths) = fixture();
        fs::create_dir_all(paths.config_dir.join("update")).unwrap();
        let outside = root.join("outside.db");
        fs::write(&outside, b"not sqlite").unwrap();
        symlink(&outside, paths.config_dir.join("update/state.db")).unwrap();
        assert!(UpdateStore::open(&paths).is_err());
        fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    fn update_dir_digest_listing(dir: &Path) -> Vec<(String, String)> {
        use sha2::{Digest, Sha256};

        let mut entries = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let bytes = fs::read(entry.path()).unwrap();
                let digest = format!("{:x}", Sha256::digest(&bytes));
                (name, digest)
            })
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_existing_job_leaves_update_dir_byte_identical_without_wal_or_shm() {
        let (root, paths) = fixture();
        let store = UpdateStore::open(&paths).unwrap();
        let record = job("upd-zero-write-clean", "queued", 100);
        store.create_update_job(&record).unwrap();
        drop(store);

        let update_dir = paths.config_dir.join("update");
        assert!(!update_dir.join("state.db-wal").exists());
        assert!(!update_dir.join("state.db-shm").exists());
        let before = update_dir_digest_listing(&update_dir);

        let read = UpdateStore::read_existing_job(&paths, "upd-zero-write-clean")
            .unwrap()
            .unwrap();
        assert_eq!(read.job_id, "upd-zero-write-clean");
        assert_eq!(read.state, "queued");
        assert!(
            UpdateStore::read_existing_job(&paths, "upd-missing")
                .unwrap()
                .is_none()
        );
        assert_eq!(update_dir_digest_listing(&update_dir), before);
        assert!(!update_dir.join("state.db-wal").exists());
        assert!(!update_dir.join("state.db-shm").exists());

        fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_existing_job_reads_uncheckpointed_wal_without_mutating_update_dir() {
        let (root, paths) = fixture();
        let store = UpdateStore::open(&paths).unwrap();
        let record = job("upd-zero-write-wal", "queued", 200);
        store.create_update_job(&record).unwrap();

        let update_dir = paths.config_dir.join("update");
        assert!(update_dir.join("state.db-wal").exists());
        let before = update_dir_digest_listing(&update_dir);

        let read = UpdateStore::read_existing_job(&paths, "upd-zero-write-wal")
            .unwrap()
            .unwrap();
        assert_eq!(read.job_id, "upd-zero-write-wal");
        assert_eq!(read.state, "queued");
        assert_eq!(update_dir_digest_listing(&update_dir), before);

        drop(store);
        fs::remove_dir_all(root).ok();
    }
}
