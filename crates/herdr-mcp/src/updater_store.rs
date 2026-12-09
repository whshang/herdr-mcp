use crate::paths::RuntimePaths;
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use rusqlite::params;
use rusqlite::{Connection, OptionalExtension};
use std::fs::{self, OpenOptions};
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

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileObjectIdentity {
    pub dev: u64,
    pub ino: u64,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreObjectIdentity {
    pub config_dir: FileObjectIdentity,
    pub update_dir: FileObjectIdentity,
    pub db_file: FileObjectIdentity,
}

#[cfg(target_os = "macos")]
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateJobSnapshot {
    pub job: UpdateJobRecord,
    pub store_identity: StoreObjectIdentity,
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
        Ok(Self::read_existing_job_snapshot(paths, job_id)?.map(|snapshot| snapshot.job))
    }

    /// Read a point-in-time snapshot of an existing update job without creating or mutating
    /// `update/state.db` or any sidecar (`-wal`/`-shm`/`-journal`), pinning path components and
    /// verifying store object identity before and after the read transaction.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_existing_job_snapshot(
        paths: &RuntimePaths,
        job_id: &str,
    ) -> Result<Option<UpdateJobSnapshot>, String> {
        for attempt in 0..2 {
            let Some(pinned) = macos_snapshot::pin_existing_store(paths)? else {
                return Ok(None);
            };
            let journal = macos_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-journal",
                "update state journal",
            )?;
            if journal.is_some_and(|st| st.st_size > 0) {
                return Err("update state database has an active rollback journal".to_owned());
            }
            let has_wal = macos_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-wal",
                "update state WAL",
            )?
            .is_some();
            let has_shm = macos_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-shm",
                "update state SHM",
            )?
            .is_some();

            if !has_wal && has_shm {
                return Err("update state database has -shm without -wal".to_owned());
            }

            let job = if has_wal && has_shm {
                match macos_snapshot::read_job_via_strict_ro_vfs(&pinned.db_path, |conn| {
                    Self::read_job_in_single_ro_tx(conn, job_id)
                }) {
                    Ok(job) => job,
                    Err(error) => {
                        let wal_now = macos_snapshot::inspect_optional_regular_at(
                            &pinned.update_fd,
                            "state.db-wal",
                            "update state WAL",
                        )?
                        .is_some();
                        let shm_now = macos_snapshot::inspect_optional_regular_at(
                            &pinned.update_fd,
                            "state.db-shm",
                            "update state SHM",
                        )?
                        .is_some();
                        if attempt == 0 && (!wal_now || !shm_now) {
                            continue;
                        }
                        return Err(error);
                    }
                }
            } else {
                match macos_snapshot::read_job_under_sqlite_exclusive_lock(
                    paths,
                    &pinned,
                    has_wal,
                    |conn| Self::read_job_in_single_ro_tx(conn, job_id),
                ) {
                    Ok(job) => job,
                    Err(macos_snapshot::LockedSnapshotOutcome::RetryLiveWal) if attempt == 0 => {
                        continue;
                    }
                    Err(macos_snapshot::LockedSnapshotOutcome::RetryLiveWal) => {
                        return Err(
                            "update state database transitioned concurrently during read"
                                .to_owned(),
                        );
                    }
                    Err(macos_snapshot::LockedSnapshotOutcome::Fatal(error)) => {
                        return Err(error);
                    }
                }
            };

            macos_snapshot::verify_store_identity(paths, pinned.identity)?;
            return Ok(job.map(|job| UpdateJobSnapshot {
                job,
                store_identity: pinned.identity,
            }));
        }
        Err("update state database changed concurrently during read".to_owned())
    }

    #[cfg(target_os = "macos")]
    fn read_job_in_single_ro_tx(
        conn: &Connection,
        job_id: &str,
    ) -> Result<Option<UpdateJobRecord>, String> {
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

    /// Open an existing `UpdateStore` matching `expected.store_identity` and conditionally claim
    /// the single queued job in one short `BEGIN IMMEDIATE` transaction. Refuses without creating
    /// a store or marking any other job failed on zero rows or identity mismatch.
    #[cfg(target_os = "macos")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open_and_claim_queued_job(
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        now_ms: i64,
    ) -> Result<(Self, UpdateJobRecord), String> {
        if expected.job.state != "queued" {
            return Err(format!(
                "update job {} is {}, expected queued",
                expected.job.job_id, expected.job.state
            ));
        }
        if worker_pid == 0 {
            return Err("invalid update worker pid".to_owned());
        }
        let pinned = macos_snapshot::pin_existing_store(paths)?
            .ok_or_else(|| "update state database is missing".to_owned())?;
        if pinned.identity != expected.store_identity {
            return Err("update state store identity changed before claim".to_owned());
        }
        let guard = maintenance_lock(paths, false)?;
        let conn = Connection::open_with_flags(
            &pinned.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| format!("cannot open update state database for claim: {error}"))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|error| format!("cannot configure update state timeout: {error}"))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")
            .map_err(|error| format!("cannot configure update state database: {error}"))?;
        macos_snapshot::verify_store_identity(paths, expected.store_identity)?;
        let mut store = Self {
            conn,
            _guard: guard,
        };
        let claimed =
            store.claim_queued_job(paths, expected, staged_identity, worker_pid, now_ms)?;
        Ok((store, claimed))
    }

    /// Conditionally claim the single queued `expected.job` in one short `BEGIN IMMEDIATE`
    /// transaction after re-verifying store identity, optional staged binary identity, and every
    /// field of `expected.job`. Never modifies other jobs when zero rows match.
    #[cfg(target_os = "macos")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn claim_queued_job(
        &mut self,
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        now_ms: i64,
    ) -> Result<UpdateJobRecord, String> {
        if expected.job.state != "queued" {
            return Err(format!(
                "update job {} is {}, expected queued",
                expected.job.job_id, expected.job.state
            ));
        }
        if worker_pid == 0 {
            return Err("invalid update worker pid".to_owned());
        }
        if expected.job.worker_pid.is_some_and(|pid| pid != worker_pid) {
            return Err(format!(
                "update job {} already belongs to worker pid {:?}",
                expected.job.job_id, expected.job.worker_pid
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start update claim transaction: {error}"))?;
        macos_snapshot::verify_store_identity(paths, expected.store_identity)?;
        if let Some(expected_staged) = staged_identity {
            macos_snapshot::verify_regular_file_identity(
                Path::new(&expected.job.binary_path),
                expected_staged,
                "staged update binary",
            )?;
        }

        let version = read_schema_version(&tx)?;
        if !(1..=UPDATE_STORE_SCHEMA_VERSION).contains(&version) {
            return Err(format!(
                "update state schema version {version} is unsupported for claim"
            ));
        }
        let active_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM update_jobs WHERE state IN ('queued', 'installing')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| format!("cannot count active update jobs: {error}"))?;
        if active_count != 1 {
            return Err(format!(
                "expected 1 active update job before claim, found {active_count}"
            ));
        }

        let current = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read update job for claim: {error}"))?
            .ok_or_else(|| {
                format!(
                    "update job {} missing before conditional claim",
                    expected.job.job_id
                )
            })?;

        if !job_matches_for_claim(&expected.job, &current, worker_pid) {
            return Err(format!(
                "update job {} changed between snapshot read and claim",
                expected.job.job_id
            ));
        }

        let changed = tx
            .execute(
                "UPDATE update_jobs
                 SET worker_pid = ?2, updated_at = ?3
                 WHERE job_id = ?1
                   AND state = 'queued'
                   AND version = ?4
                   AND target = ?5
                   AND asset_name = ?6
                   AND sha256 = ?7
                   AND binary_path = ?8
                   AND created_at = ?9
                   AND detail IS ?10
                   AND (
                       (worker_pid IS NULL AND updated_at = ?11)
                       OR (worker_pid = ?2 AND updated_at >= ?11)
                   )",
                params![
                    expected.job.job_id,
                    i64::from(worker_pid),
                    now_ms,
                    expected.job.version,
                    expected.job.target,
                    expected.job.asset_name,
                    expected.job.sha256,
                    expected.job.binary_path,
                    expected.job.created_at,
                    expected.job.detail,
                    expected.job.updated_at,
                ],
            )
            .map_err(|error| format!("cannot conditionally claim update job: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "conditional update job claim updated {changed} rows; refusing without mutating store"
            ));
        }

        macos_snapshot::verify_store_identity(paths, expected.store_identity)?;
        let claimed = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job.job_id.as_str()],
                decode_update_job,
            )
            .map_err(|error| format!("cannot re-read claimed update job: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit conditional update job claim: {error}"))?;
        Ok(claimed)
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

#[cfg(target_os = "macos")]
fn job_matches_for_claim(
    expected: &UpdateJobRecord,
    current: &UpdateJobRecord,
    worker_pid: u32,
) -> bool {
    let common_match = current.job_id == expected.job_id
        && current.version == expected.version
        && current.target == expected.target
        && current.asset_name == expected.asset_name
        && current.sha256 == expected.sha256
        && current.binary_path == expected.binary_path
        && current.state_schema_source == expected.state_schema_source
        && current.state_schema_target == expected.state_schema_target
        && current.state == "queued"
        && current.detail == expected.detail
        && current.created_at == expected.created_at;
    if !common_match {
        return false;
    }
    match (expected.worker_pid, current.worker_pid) {
        (None, None) => current.updated_at == expected.updated_at,
        (None, Some(pid)) => pid == worker_pid && current.updated_at >= expected.updated_at,
        (Some(exp_pid), Some(cur_pid)) => {
            exp_pid == worker_pid
                && cur_pid == worker_pid
                && current.updated_at == expected.updated_at
        }
        (Some(_), None) => false,
    }
}

#[cfg(target_os = "macos")]
mod macos_snapshot {
    use super::{FileObjectIdentity, RuntimePaths, StoreObjectIdentity};
    use rusqlite::{Connection, ffi};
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

    const MAX_READ_DB_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_READ_WAL_BYTES: u64 = 32 * 1024 * 1024;
    const SQLITE_PENDING_BYTE: libc::off_t = 0x4000_0000;
    const SQLITE_PENDING_LEN: libc::off_t = 512;
    const STRICT_RO_VFS_NAME: &str = "herdr_strict_ro_unix";

    pub(super) struct PinnedStore {
        _config_fd: fs::File,
        pub(super) update_fd: fs::File,
        _db_fd: fs::File,
        pub(super) db_path: PathBuf,
        pub(super) identity: StoreObjectIdentity,
    }

    pub(super) enum LockedSnapshotOutcome {
        RetryLiveWal,
        Fatal(String),
    }

    struct TempSnapshotDir(PathBuf);
    impl Drop for TempSnapshotDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct PendingByteWriteLock(fs::File);
    impl Drop for PendingByteWriteLock {
        fn drop(&mut self) {
            let fl = libc::flock {
                l_start: SQLITE_PENDING_BYTE,
                l_len: SQLITE_PENDING_LEN,
                l_pid: 0,
                l_type: libc::F_UNLCK as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
            };
            unsafe {
                let _ = libc::fcntl(self.0.as_raw_fd(), libc::F_SETLK, &fl);
            }
        }
    }

    fn identity_from_meta(meta: &fs::Metadata) -> FileObjectIdentity {
        FileObjectIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    fn identity_from_stat(st: &Stat) -> FileObjectIdentity {
        FileObjectIdentity {
            dev: st.st_dev as u64,
            ino: st.st_ino,
        }
    }

    fn validate_clean_absolute_path(path: &Path, label: &str) -> Result<(), String> {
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

    fn open_pinned_dir_tree(real_dir: &Path, label: &str) -> Result<fs::File, String> {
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

    pub(super) fn pin_existing_store(paths: &RuntimePaths) -> Result<Option<PinnedStore>, String> {
        validate_clean_absolute_path(&paths.config_dir, "config directory")?;
        let config_meta = match fs::symlink_metadata(&paths.config_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err("update state path is not a real directory".to_owned());
                }
                meta
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!("cannot inspect update state directory: {error}"));
            }
        };
        let expected_config_id = identity_from_meta(&config_meta);
        let config_real = fs::canonicalize(&paths.config_dir)
            .map_err(|error| format!("cannot canonicalize config directory: {error}"))?;
        let real_meta = fs::symlink_metadata(&config_real)
            .map_err(|error| format!("cannot inspect canonical config directory: {error}"))?;
        if real_meta.file_type().is_symlink()
            || !real_meta.is_dir()
            || identity_from_meta(&real_meta) != expected_config_id
        {
            return Err("update state path changed during resolution".to_owned());
        }
        let config_fd = open_pinned_dir_tree(&config_real, "config directory")?;
        let config_stat = fstat(&config_fd)
            .map_err(|error| format!("cannot stat pinned config directory: {error}"))?;
        let config_id = identity_from_stat(&config_stat);
        if config_id != expected_config_id {
            return Err("config directory identity mismatch".to_owned());
        }

        let update_fd = match openat(
            &config_fd,
            "update",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => fs::File::from(fd),
            Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error)
                if error == rustix::io::Errno::LOOP || error == rustix::io::Errno::NOTDIR =>
            {
                return Err("update state path is not a real directory".to_owned());
            }
            Err(error) => {
                return Err(format!("cannot open update state directory: {error}"));
            }
        };
        let update_stat = fstat(&update_fd)
            .map_err(|error| format!("cannot stat update state directory: {error}"))?;
        if FileType::from_raw_mode(update_stat.st_mode) != FileType::Directory {
            return Err("update state path is not a real directory".to_owned());
        }

        let db_fd = match openat(
            &update_fd,
            "state.db",
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => fs::File::from(fd),
            Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) if error == rustix::io::Errno::LOOP => {
                return Err("update state database is not a real file".to_owned());
            }
            Err(error) => {
                return Err(format!("cannot open update state database: {error}"));
            }
        };
        let db_stat =
            fstat(&db_fd).map_err(|error| format!("cannot stat update state database: {error}"))?;
        if FileType::from_raw_mode(db_stat.st_mode) != FileType::RegularFile {
            return Err("update state database is not a real file".to_owned());
        }

        Ok(Some(PinnedStore {
            _config_fd: config_fd,
            update_fd,
            _db_fd: db_fd,
            db_path: config_real.join("update").join("state.db"),
            identity: StoreObjectIdentity {
                config_dir: config_id,
                update_dir: identity_from_stat(&update_stat),
                db_file: identity_from_stat(&db_stat),
            },
        }))
    }

    pub(super) fn verify_store_identity(
        paths: &RuntimePaths,
        expected: StoreObjectIdentity,
    ) -> Result<(), String> {
        let current = pin_existing_store(paths)?
            .ok_or_else(|| "update state store disappeared".to_owned())?;
        if current.identity != expected {
            return Err("update state store object identity changed".to_owned());
        }
        Ok(())
    }

    pub(super) fn verify_regular_file_identity(
        path: &Path,
        expected: FileObjectIdentity,
        label: &str,
    ) -> Result<(), String> {
        validate_clean_absolute_path(path, label)?;
        let meta = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot inspect {label}: {error}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("{label} is not a real file"));
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("{label} has no parent directory"))?;
        let name = path
            .file_name()
            .ok_or_else(|| format!("{label} has no file name"))?;
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|error| format!("cannot inspect {label} parent directory: {error}"))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(format!("{label} parent is not a real directory"));
        }
        let parent_real = fs::canonicalize(parent)
            .map_err(|error| format!("cannot canonicalize {label} parent directory: {error}"))?;
        let parent_real_meta = fs::symlink_metadata(&parent_real)
            .map_err(|error| format!("cannot inspect canonical {label} parent: {error}"))?;
        if identity_from_meta(&parent_real_meta) != identity_from_meta(&parent_meta) {
            return Err(format!("{label} parent changed during resolution"));
        }
        let parent_fd = open_pinned_dir_tree(&parent_real, label)?;
        let fd = fs::File::from(
            openat(
                &parent_fd,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| format!("cannot open {label}: {error}"))?,
        );
        let st = fstat(&fd).map_err(|error| format!("cannot stat {label}: {error}"))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(format!("{label} is not a real file"));
        }
        if identity_from_stat(&st) != expected {
            return Err(format!("{label} object identity changed"));
        }
        Ok(())
    }

    pub(super) fn inspect_optional_regular_at(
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

    fn sqlite_file_uri(path: &Path, query: &str) -> Result<String, String> {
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

    pub(super) fn read_job_via_strict_ro_vfs<T>(
        db_path: &Path,
        read_fn: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        ensure_strict_ro_vfs_registered()?;
        let uri = sqlite_file_uri(db_path, "mode=ro&readonly_shm=1")?;
        let conn = Connection::open_with_flags_and_vfs(
            uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            STRICT_RO_VFS_NAME,
        )
        .map_err(|error| format!("cannot open update state database read-only: {error}"))?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .map_err(|error| format!("cannot disable close checkpoint on read-only open: {error}"))?;
        read_fn(&conn)
    }

    pub(super) fn read_job_under_sqlite_exclusive_lock<T>(
        paths: &RuntimePaths,
        pinned: &PinnedStore,
        has_wal: bool,
        read_fn: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, LockedSnapshotOutcome> {
        let lock_fd = fs::File::from(
            openat(
                &pinned.update_fd,
                "state.db",
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| {
                LockedSnapshotOutcome::Fatal(format!(
                    "cannot open update state database for exclusive read probe: {error}"
                ))
            })?,
        );
        let lock_stat = fstat(&lock_fd).map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!("cannot stat update state database: {error}"))
        })?;
        if identity_from_stat(&lock_stat) != pinned.identity.db_file {
            return Err(LockedSnapshotOutcome::Fatal(
                "update state database changed before exclusive lock".to_owned(),
            ));
        }

        let fl = libc::flock {
            l_start: SQLITE_PENDING_BYTE,
            l_len: SQLITE_PENDING_LEN,
            l_pid: 0,
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        let lock_rc = unsafe { libc::fcntl(lock_fd.as_raw_fd(), libc::F_SETLK, &fl) };
        if lock_rc != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            if matches!(raw, Some(libc::EAGAIN | libc::EACCES)) {
                let wal_now = inspect_optional_regular_at(
                    &pinned.update_fd,
                    "state.db-wal",
                    "update state WAL",
                )
                .map_err(LockedSnapshotOutcome::Fatal)?
                .is_some();
                let shm_now = inspect_optional_regular_at(
                    &pinned.update_fd,
                    "state.db-shm",
                    "update state SHM",
                )
                .map_err(LockedSnapshotOutcome::Fatal)?
                .is_some();
                if wal_now && shm_now {
                    return Err(LockedSnapshotOutcome::RetryLiveWal);
                }
                return Err(LockedSnapshotOutcome::Fatal(
                    "update state database is locked by an active connection without WAL SHM"
                        .to_owned(),
                ));
            }
            return Err(LockedSnapshotOutcome::Fatal(format!(
                "cannot acquire exclusive read lock on update state database: {err}"
            )));
        }
        let mut locked = PendingByteWriteLock(lock_fd);

        verify_store_identity(paths, pinned.identity).map_err(LockedSnapshotOutcome::Fatal)?;
        let shm_now =
            inspect_optional_regular_at(&pinned.update_fd, "state.db-shm", "update state SHM")
                .map_err(LockedSnapshotOutcome::Fatal)?
                .is_some();
        if shm_now {
            drop(locked);
            return Err(LockedSnapshotOutcome::RetryLiveWal);
        }
        let journal_now = inspect_optional_regular_at(
            &pinned.update_fd,
            "state.db-journal",
            "update state journal",
        )
        .map_err(LockedSnapshotOutcome::Fatal)?;
        if journal_now.is_some_and(|st| st.st_size > 0) {
            return Err(LockedSnapshotOutcome::Fatal(
                "update state database has an active rollback journal".to_owned(),
            ));
        }

        static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);
        let temp_root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let snap_dir = temp_root.join(format!(
            "herdr-update-ro-{}-{seq}-{}",
            std::process::id(),
            crate::updater::now_ms_i64()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&snap_dir)
            .map_err(|error| {
                LockedSnapshotOutcome::Fatal(format!(
                    "cannot create read-only snapshot directory: {error}"
                ))
            })?;
        let _temp_guard = TempSnapshotDir(snap_dir.clone());

        let snap_db = snap_dir.join("state.db");
        copy_locked_file_to_private(
            &mut locked.0,
            &snap_db,
            MAX_READ_DB_BYTES,
            "update state database",
        )
        .map_err(LockedSnapshotOutcome::Fatal)?;

        let copied_wal = if has_wal {
            match openat(
                &pinned.update_fd,
                "state.db-wal",
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    let mut wal_file = fs::File::from(fd);
                    copy_locked_file_to_private(
                        &mut wal_file,
                        &snap_dir.join("state.db-wal"),
                        MAX_READ_WAL_BYTES,
                        "update state WAL",
                    )
                    .map_err(LockedSnapshotOutcome::Fatal)?;
                    true
                }
                Err(error) if error == rustix::io::Errno::NOENT => false,
                Err(error) => {
                    return Err(LockedSnapshotOutcome::Fatal(format!(
                        "cannot open update state WAL: {error}"
                    )));
                }
            }
        } else {
            false
        };

        drop(locked);

        let conn = if copied_wal {
            Connection::open_with_flags(
                &snap_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        } else {
            let uri =
                sqlite_file_uri(&snap_db, "immutable=1").map_err(LockedSnapshotOutcome::Fatal)?;
            Connection::open_with_flags(
                uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_URI
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        }
        .map_err(|error| {
            LockedSnapshotOutcome::Fatal(format!(
                "cannot open update state database snapshot: {error}"
            ))
        })?;
        read_fn(&conn).map_err(LockedSnapshotOutcome::Fatal)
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

    unsafe extern "C" fn ro_io_shm_unmap(
        file: *mut ffi::sqlite3_file,
        _delete_flag: c_int,
    ) -> c_int {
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

    #[cfg(target_os = "macos")]
    #[derive(Debug, PartialEq, Eq)]
    struct DirEntrySnapshot {
        name: String,
        dev: u64,
        ino: u64,
        len: u64,
        mtime_sec: i64,
        mtime_nsec: i64,
        sha256: String,
    }

    #[cfg(target_os = "macos")]
    fn backdate_dir_mtimes(dir: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let now = unsafe { libc::time(std::ptr::null_mut()) };
        let ts = [
            libc::timespec {
                tv_sec: now - 10,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: now - 10,
                tv_nsec: 0,
            },
        ];
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let cpath = CString::new(entry.path().as_os_str().as_bytes()).unwrap();
            let rc = unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    cpath.as_ptr(),
                    ts.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            assert_eq!(rc, 0);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_dir_full_snapshot(dir: &Path) -> Vec<DirEntrySnapshot> {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::MetadataExt;

        let mut entries = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let bytes = fs::read(&path).unwrap();
                DirEntrySnapshot {
                    name,
                    dev: meta.dev(),
                    ino: meta.ino(),
                    len: meta.len(),
                    mtime_sec: meta.mtime(),
                    mtime_nsec: meta.mtime_nsec(),
                    sha256: format!("{:x}", Sha256::digest(&bytes)),
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    #[cfg(target_os = "macos")]
    fn paths_for_root(root: &Path) -> RuntimePaths {
        let config_dir = root.join("config");
        RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: Some(root.join("herdr.sock")),
            config_dir,
        }
    }

    #[cfg(target_os = "macos")]
    fn staged_file_identity(path: &Path) -> FileObjectIdentity {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).unwrap();
        FileObjectIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clean_store_snapshot_and_conditional_claim_succeeds_without_side_effects() {
        let (root, paths) = fixture();
        fs::create_dir_all(&root).unwrap();
        let staged = root.join("candidate-bin");
        fs::write(&staged, b"candidate-bytes").unwrap();
        let staged_id = staged_file_identity(&staged);

        {
            let store = UpdateStore::open(&paths).unwrap();
            let mut rec = job("upd-clean-claim", "queued", 100);
            rec.binary_path = staged.to_string_lossy().into_owned();
            store.create_update_job(&rec).unwrap();
        }

        let update_dir = paths.config_dir.join("update");
        assert!(!update_dir.join("state.db-wal").exists());
        assert!(!update_dir.join("state.db-shm").exists());
        backdate_dir_mtimes(&update_dir);
        let before = update_dir_full_snapshot(&update_dir);

        let snap = UpdateStore::read_existing_job_snapshot(&paths, "upd-clean-claim")
            .unwrap()
            .unwrap();
        assert_eq!(snap.job.job_id, "upd-clean-claim");
        assert_eq!(snap.job.state, "queued");
        assert_eq!(snap.job.worker_pid, None);
        assert_eq!(update_dir_full_snapshot(&update_dir), before);
        assert!(!update_dir.join("state.db-wal").exists());
        assert!(!update_dir.join("state.db-shm").exists());

        let (store, claimed) =
            UpdateStore::open_and_claim_queued_job(&paths, &snap, Some(staged_id), 4321, 150)
                .unwrap();
        assert_eq!(claimed.worker_pid, Some(4321));
        assert_eq!(claimed.updated_at, 150);
        assert_eq!(claimed.state, "queued");
        assert_eq!(
            store.update_job("upd-clean-claim").unwrap().unwrap(),
            claimed
        );

        drop(store);
        fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_wal_concurrent_writer_snapshot_and_claim_leaves_no_side_effects() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};

        if let Ok(child_root) = std::env::var("HERDR_STORE_TEST_CHILD_ROOT") {
            let paths = paths_for_root(Path::new(&child_root));
            let store = UpdateStore::open(&paths).unwrap();
            store
                .create_update_job(&job("upd-live-1", "queued", 100))
                .unwrap();
            println!("HERDR_CHILD_READY_1");
            std::io::stdout().flush().unwrap();

            let mut lines = BufReader::new(std::io::stdin()).lines();
            assert_eq!(lines.next().unwrap().unwrap(), "NEXT");

            store
                .conn
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            store
                .update_update_job("upd-live-1", "failed", Some("superseded"), None, 150)
                .unwrap();
            store
                .create_update_job(&job("upd-live-2", "queued", 200))
                .unwrap();
            println!("HERDR_CHILD_READY_2");
            std::io::stdout().flush().unwrap();

            assert_eq!(lines.next().unwrap().unwrap(), "DONE");
            let current = store.update_job("upd-live-2").unwrap().unwrap();
            println!("HERDR_CHILD_CLAIMED:{}", current.worker_pid.unwrap_or(0));
            std::io::stdout().flush().unwrap();
            return;
        }

        fn wait_child_signal(out: &mut BufReader<std::process::ChildStdout>, expected: &str) {
            let mut line = String::new();
            loop {
                line.clear();
                let n = out.read_line(&mut line).unwrap();
                assert!(n > 0, "child exited before sending {expected}");
                if line.trim_end() == expected {
                    return;
                }
            }
        }

        let (root, paths) = fixture();
        fs::create_dir_all(&root).unwrap();
        let test_path = format!(
            "{}::live_wal_concurrent_writer_snapshot_and_claim_leaves_no_side_effects",
            module_path!()
                .split_once("::")
                .map_or(module_path!(), |(_, rest)| rest)
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(&test_path)
            .arg("--nocapture")
            .env("HERDR_STORE_TEST_CHILD_ROOT", &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();

        let mut child_in = child.stdin.take().unwrap();
        let mut child_out = BufReader::new(child.stdout.take().unwrap());
        wait_child_signal(&mut child_out, "HERDR_CHILD_READY_1");

        let update_dir = paths.config_dir.join("update");
        assert!(update_dir.join("state.db-wal").exists());
        assert!(update_dir.join("state.db-shm").exists());
        backdate_dir_mtimes(&update_dir);
        let before_1 = update_dir_full_snapshot(&update_dir);

        let snap_1 = UpdateStore::read_existing_job_snapshot(&paths, "upd-live-1")
            .unwrap()
            .unwrap();
        assert_eq!(snap_1.job.job_id, "upd-live-1");
        assert_eq!(snap_1.job.state, "queued");
        assert_eq!(update_dir_full_snapshot(&update_dir), before_1);

        writeln!(child_in, "NEXT").unwrap();
        child_in.flush().unwrap();
        wait_child_signal(&mut child_out, "HERDR_CHILD_READY_2");

        backdate_dir_mtimes(&update_dir);
        let before_2 = update_dir_full_snapshot(&update_dir);
        let snap_2 = UpdateStore::read_existing_job_snapshot(&paths, "upd-live-2")
            .unwrap()
            .unwrap();
        assert_eq!(snap_2.job.job_id, "upd-live-2");
        assert_eq!(snap_2.job.state, "queued");
        assert_eq!(snap_2.job.worker_pid, None);
        assert_eq!(update_dir_full_snapshot(&update_dir), before_2);

        let (claimed_store, claimed) =
            UpdateStore::open_and_claim_queued_job(&paths, &snap_2, None, 7777, 305).unwrap();
        assert_eq!(claimed.job_id, "upd-live-2");
        assert_eq!(claimed.worker_pid, Some(7777));
        assert_eq!(claimed.updated_at, 305);
        drop(claimed_store);

        writeln!(child_in, "DONE").unwrap();
        child_in.flush().unwrap();
        wait_child_signal(&mut child_out, "HERDR_CHILD_CLAIMED:7777");
        assert!(child.wait().unwrap().success());

        fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn conditional_claim_refuses_when_job_store_or_staged_replaced_without_failing_other_jobs() {
        // Subcase A: original job replaced with another queued job between read and claim.
        {
            let (root, paths) = fixture();
            let store = UpdateStore::open(&paths).unwrap();
            store
                .create_update_job(&job("upd-orig", "queued", 100))
                .unwrap();
            drop(store);

            let snap = UpdateStore::read_existing_job_snapshot(&paths, "upd-orig")
                .unwrap()
                .unwrap();

            let store = UpdateStore::open(&paths).unwrap();
            store
                .update_update_job("upd-orig", "failed", Some("replaced"), None, 110)
                .unwrap();
            store
                .create_update_job(&job("upd-other", "queued", 120))
                .unwrap();
            drop(store);

            assert!(
                UpdateStore::open_and_claim_queued_job(&paths, &snap, None, 8888, 130).is_err()
            );
            let verify = UpdateStore::open(&paths).unwrap();
            let other = verify.update_job("upd-other").unwrap().unwrap();
            assert_eq!(other.state, "queued");
            assert_eq!(other.worker_pid, None);
            drop(verify);
            fs::remove_dir_all(root).ok();
        }

        // Subcase B: same job_id mutated (already claimed by another PID) between read and claim.
        {
            let (root, paths) = fixture();
            let store = UpdateStore::open(&paths).unwrap();
            store
                .create_update_job(&job("upd-raced", "queued", 200))
                .unwrap();
            drop(store);

            let snap = UpdateStore::read_existing_job_snapshot(&paths, "upd-raced")
                .unwrap()
                .unwrap();

            let store = UpdateStore::open(&paths).unwrap();
            store.set_update_worker_pid("upd-raced", 1111, 210).unwrap();
            drop(store);

            assert!(
                UpdateStore::open_and_claim_queued_job(&paths, &snap, None, 2222, 220).is_err()
            );
            let verify = UpdateStore::open(&paths).unwrap();
            let current = verify.update_job("upd-raced").unwrap().unwrap();
            assert_eq!(current.state, "queued");
            assert_eq!(current.worker_pid, Some(1111));
            drop(verify);
            fs::remove_dir_all(root).ok();
        }

        // Subcase C: state.db file replaced via rename between read and claim.
        {
            let (root, paths) = fixture();
            let store = UpdateStore::open(&paths).unwrap();
            store
                .create_update_job(&job("upd-swap-db", "queued", 300))
                .unwrap();
            drop(store);

            let snap = UpdateStore::read_existing_job_snapshot(&paths, "upd-swap-db")
                .unwrap()
                .unwrap();

            let alt_root = root.join("alt");
            let alt_paths = paths_for_root(&alt_root);
            let alt_store = UpdateStore::open(&alt_paths).unwrap();
            alt_store
                .create_update_job(&job("upd-swap-db", "queued", 300))
                .unwrap();
            drop(alt_store);
            fs::rename(
                alt_paths.config_dir.join("update/state.db"),
                paths.config_dir.join("update/state.db"),
            )
            .unwrap();

            assert!(
                UpdateStore::open_and_claim_queued_job(&paths, &snap, None, 3333, 310).is_err()
            );
            let verify = UpdateStore::open(&paths).unwrap();
            let current = verify.update_job("upd-swap-db").unwrap().unwrap();
            assert_eq!(current.state, "queued");
            assert_eq!(current.worker_pid, None);
            drop(verify);
            fs::remove_dir_all(root).ok();
        }

        // Subcase D: staged binary file replaced via rename between read and claim.
        {
            let (root, paths) = fixture();
            fs::create_dir_all(&root).unwrap();
            let staged = root.join("candidate-bin");
            fs::write(&staged, b"v1").unwrap();
            let staged_id = staged_file_identity(&staged);

            let store = UpdateStore::open(&paths).unwrap();
            let mut rec = job("upd-swap-bin", "queued", 400);
            rec.binary_path = staged.to_string_lossy().into_owned();
            store.create_update_job(&rec).unwrap();
            drop(store);

            let snap = UpdateStore::read_existing_job_snapshot(&paths, "upd-swap-bin")
                .unwrap()
                .unwrap();

            let staged_alt = root.join("candidate-bin.alt");
            fs::write(&staged_alt, b"v2").unwrap();
            fs::rename(&staged_alt, &staged).unwrap();

            assert!(
                UpdateStore::open_and_claim_queued_job(&paths, &snap, Some(staged_id), 4444, 410)
                    .is_err()
            );
            let verify = UpdateStore::open(&paths).unwrap();
            let current = verify.update_job("upd-swap-bin").unwrap().unwrap();
            assert_eq!(current.state, "queued");
            assert_eq!(current.worker_pid, None);
            drop(verify);
            fs::remove_dir_all(root).ok();
        }
    }
}
