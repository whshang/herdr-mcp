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
// Consumed by the macOS legacy-bridge worker/tests and by the macOS|Linux update
// store bridge-claim guards; Windows has no consumer, so `test` is not part of
// the gate (it only exists to satisfy `any(macos, linux)`).
#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) const BRIDGE_CLAIM_DETAIL_PREFIX: &str = "legacy_bridge_claimed:";
#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) const BRIDGE_CHOSEN_DETAIL_PREFIX: &str = "legacy_bridge_chosen:";

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn is_bridge_tx_detail(detail: Option<&str>) -> bool {
    detail.is_some_and(|value| {
        value.starts_with(BRIDGE_CLAIM_DETAIL_PREFIX)
            || value.starts_with(BRIDGE_CHOSEN_DETAIL_PREFIX)
    })
}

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

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use crate::state_store::ro_snapshot::FileObjectIdentity;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreObjectIdentity {
    pub config_dir: FileObjectIdentity,
    pub update_dir: FileObjectIdentity,
    pub db_file: FileObjectIdentity,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateJobSnapshot {
    pub job: UpdateJobRecord,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub store_identity: StoreObjectIdentity,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishBridgeInstallOutcome {
    Finished,
    AlreadySucceeded,
    Conflict,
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn open_with_busy_timeout(
        paths: &RuntimePaths,
        busy_timeout: Duration,
    ) -> Result<Self, String> {
        Self::open_inner(paths, busy_timeout)
    }

    pub fn open(paths: &RuntimePaths) -> Result<Self, String> {
        Self::open_inner(paths, Duration::from_secs(5))
    }

    fn open_inner(paths: &RuntimePaths, busy_timeout: Duration) -> Result<Self, String> {
        let guard = maintenance_lock(paths, false)?;
        let dir = paths.config_dir.join("update");
        let path = dir.join("state.db");
        prepare_database_file(&path)?;
        let mut conn = Connection::open(&path)
            .map_err(|error| format!("cannot open update state database: {error}"))?;
        conn.busy_timeout(busy_timeout)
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn fail_owned_active_update_job(
        &mut self,
        job_id: &str,
        self_pid: u32,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        if self_pid == 0 {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start owned active job fail transaction: {error}"))?;
        if !before_write()? {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "UPDATE update_jobs
                 SET state = 'failed', detail = ?2, updated_at = ?3
                 WHERE job_id = ?1
                   AND state IN ('queued', 'installing')
                   AND worker_pid = ?4
                   AND (detail IS NULL OR (substr(detail, 1, length(?5)) != ?5 AND substr(detail, 1, length(?6)) != ?6))",
                params![
                    job_id,
                    bounded_detail(Some(detail)),
                    now_ms,
                    i64::from(self_pid),
                    BRIDGE_CLAIM_DETAIL_PREFIX,
                    BRIDGE_CHOSEN_DETAIL_PREFIX,
                ],
            )
            .map_err(|error| format!("cannot fail owned active update job: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit owned active job failure: {error}"))?;
        Ok(changed == 1)
    }

    #[cfg(target_os = "macos")]
    pub fn supersede_queued_job_if_unchanged(
        &mut self,
        expected: &UpdateJobRecord,
        self_pid: u32,
        expected_dead_worker_pid: Option<u32>,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        if self_pid == 0
            || expected_dead_worker_pid == Some(0)
            || expected.state != "queued"
            || expected
                .worker_pid
                .is_some_and(|pid| pid != self_pid && expected_dead_worker_pid != Some(pid))
            || expected
                .detail
                .as_deref()
                .is_some_and(|value| value.starts_with(BRIDGE_CLAIM_DETAIL_PREFIX))
        {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start supersede queued job transaction: {error}"))?;
        if !before_write()? {
            return Ok(false);
        }
        let schema_version = read_schema_version(&tx)?;
        let Some(current) = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read queued job for supersede: {error}"))?
        else {
            return Ok(false);
        };
        if current.state_schema_source != expected.state_schema_source
            || current.state_schema_target != expected.state_schema_target
        {
            return Ok(false);
        }
        let schema_where = schema_columns_where_clause(schema_version, 16, 17);
        let changed = tx
            .execute(
                &format!(
                    "UPDATE update_jobs
                     SET state = 'superseded',
                         detail = ?2,
                         worker_pid = COALESCE(worker_pid, ?3),
                         updated_at = ?4
                     WHERE job_id = ?1
                       AND state = 'queued'
                       AND version = ?5
                       AND target = ?6
                       AND asset_name = ?7
                       AND sha256 = ?8
                       AND binary_path = ?9
                       AND created_at = ?10
                       AND detail IS ?11
                       AND (detail IS NULL OR substr(detail, 1, length(?12)) != ?12)
                       AND (
                           (worker_pid IS ?13 AND updated_at = ?14 AND (worker_pid IS NULL OR worker_pid = ?3 OR (?15 IS NOT NULL AND worker_pid = ?15)))
                           OR (?13 IS NULL AND worker_pid = ?3 AND updated_at >= ?14)
                       )
                       AND {schema_where}"
                ),
                params![
                    expected.job_id,
                    bounded_detail(Some(detail)),
                    i64::from(self_pid),
                    now_ms,
                    expected.version,
                    expected.target,
                    expected.asset_name,
                    expected.sha256,
                    expected.binary_path,
                    expected.created_at,
                    expected.detail,
                    BRIDGE_CLAIM_DETAIL_PREFIX,
                    expected.worker_pid.map(i64::from),
                    expected.updated_at,
                    expected_dead_worker_pid.map(i64::from),
                    expected.state_schema_source,
                    expected.state_schema_target,
                ],
            )
            .map_err(|error| format!("cannot supersede queued update job: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit superseded update job: {error}"))?;
        Ok(changed == 1)
    }

    #[cfg(target_os = "macos")]
    fn reconcile_bridge_job_state_if_unchanged(
        &mut self,
        expected: &UpdateJobRecord,
        new_state: &str,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start bridge job reconcile transaction: {error}"))?;
        if !before_write()? {
            return Ok(false);
        }
        let schema_version = read_schema_version(&tx)?;
        let Some(current) = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read job for bridge reconcile: {error}"))?
        else {
            return Ok(false);
        };
        if current.state_schema_source != expected.state_schema_source
            || current.state_schema_target != expected.state_schema_target
        {
            return Ok(false);
        }
        let schema_where = schema_columns_where_clause(schema_version, 14, 15);
        let changed = tx
            .execute(
                &format!(
                    "UPDATE update_jobs
                     SET state = ?16,
                         detail = ?2,
                         updated_at = ?3
                     WHERE job_id = ?1
                       AND state = ?4
                       AND version = ?5
                       AND target = ?6
                       AND asset_name = ?7
                       AND sha256 = ?8
                       AND binary_path = ?9
                       AND created_at = ?10
                       AND updated_at = ?11
                       AND detail IS ?12
                       AND worker_pid IS ?13
                       AND {schema_where}"
                ),
                params![
                    expected.job_id,
                    bounded_detail(Some(detail)),
                    now_ms,
                    expected.state,
                    expected.version,
                    expected.target,
                    expected.asset_name,
                    expected.sha256,
                    expected.binary_path,
                    expected.created_at,
                    expected.updated_at,
                    expected.detail,
                    expected.worker_pid.map(i64::from),
                    expected.state_schema_source,
                    expected.state_schema_target,
                    new_state,
                ],
            )
            .map_err(|error| format!("cannot reconcile bridge update job: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit bridge job reconcile: {error}"))?;
        Ok(changed == 1)
    }

    #[cfg(target_os = "macos")]
    pub fn reconcile_handoff_in_progress_job_if_unchanged(
        &mut self,
        expected: &UpdateJobRecord,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        self.reconcile_bridge_job_state_if_unchanged(
            expected,
            "installing",
            detail,
            now_ms,
            before_write,
        )
    }

    #[cfg(target_os = "macos")]
    pub fn reconcile_chosen_job_if_unchanged(
        &mut self,
        expected: &UpdateJobRecord,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        self.reconcile_bridge_job_state_if_unchanged(
            expected,
            "program_chosen_pending_new_owner",
            detail,
            now_ms,
            before_write,
        )
    }

    #[cfg(target_os = "macos")]
    pub fn finish_bridge_install_if_unchanged(
        &mut self,
        expected: &UpdateJobRecord,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<FinishBridgeInstallOutcome, String> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start bridge finish transaction: {error}"))?;
        if !before_write()? {
            return Ok(FinishBridgeInstallOutcome::Conflict);
        }
        let schema_version = read_schema_version(&tx)?;
        let Some(current) = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read job for bridge finish: {error}"))?
        else {
            return Ok(FinishBridgeInstallOutcome::Conflict);
        };
        if current.version != expected.version
            || current.target != expected.target
            || current.asset_name != expected.asset_name
            || current.sha256 != expected.sha256
            || current.binary_path != expected.binary_path
            || current.created_at != expected.created_at
            || current.state_schema_source != expected.state_schema_source
            || current.state_schema_target != expected.state_schema_target
        {
            return Ok(FinishBridgeInstallOutcome::Conflict);
        }
        if current.state == "succeeded" {
            tx.commit()
                .map_err(|error| format!("cannot commit bridge finish check: {error}"))?;
            return Ok(FinishBridgeInstallOutcome::AlreadySucceeded);
        }
        let schema_where = schema_columns_where_clause(schema_version, 14, 15);
        let next_updated_at = now_ms.max(expected.updated_at.saturating_add(1));
        let changed = tx
            .execute(
                &format!(
                    "UPDATE update_jobs
                     SET state = 'succeeded',
                         detail = ?2,
                         worker_pid = NULL,
                         updated_at = ?3
                     WHERE job_id = ?1
                       AND state = ?4
                       AND version = ?5
                       AND target = ?6
                       AND asset_name = ?7
                       AND sha256 = ?8
                       AND binary_path = ?9
                       AND created_at = ?10
                       AND updated_at = ?11
                       AND detail IS ?12
                       AND worker_pid IS ?13
                       AND {schema_where}"
                ),
                params![
                    expected.job_id,
                    bounded_detail(Some(detail)),
                    next_updated_at,
                    expected.state,
                    expected.version,
                    expected.target,
                    expected.asset_name,
                    expected.sha256,
                    expected.binary_path,
                    expected.created_at,
                    expected.updated_at,
                    expected.detail,
                    expected.worker_pid.map(i64::from),
                    expected.state_schema_source,
                    expected.state_schema_target,
                ],
            )
            .map_err(|error| format!("cannot finish bridge update job: {error}"))?;
        if changed != 1 {
            return Ok(FinishBridgeInstallOutcome::Conflict);
        }
        migrate(&tx)?;
        tx.commit()
            .map_err(|error| format!("cannot commit bridge finish: {error}"))?;
        Ok(FinishBridgeInstallOutcome::Finished)
    }

    #[cfg(target_os = "macos")]
    pub fn claim_ordinary_queued_job_pid(
        &mut self,
        expected: &UpdateJobRecord,
        worker_pid: u32,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<Option<UpdateJobRecord>, String> {
        if worker_pid == 0
            || expected.state != "queued"
            || expected.worker_pid.is_some_and(|pid| pid != worker_pid)
            || is_bridge_tx_detail(expected.detail.as_deref())
        {
            return Ok(None);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start ordinary worker claim transaction: {error}"))?;
        if !before_write()? {
            return Ok(None);
        }
        let schema_version = read_schema_version(&tx)?;
        let Some(current) = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read ordinary job for claim: {error}"))?
        else {
            return Ok(None);
        };
        if current.state_schema_source != expected.state_schema_source
            || current.state_schema_target != expected.state_schema_target
        {
            return Ok(None);
        }
        let schema_where = schema_columns_where_clause(schema_version, 14, 15);
        let next_updated_at = now_ms.max(expected.updated_at.saturating_add(1));
        let changed = tx
            .execute(
                &format!(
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
                       AND updated_at = ?10
                       AND detail IS ?11
                       AND (detail IS NULL OR (substr(detail, 1, length(?12)) != ?12 AND substr(detail, 1, length(?16)) != ?16))
                       AND worker_pid IS ?13
                       AND (worker_pid IS NULL OR worker_pid = ?2)
                       AND {schema_where}"
                ),
                params![
                    expected.job_id,
                    i64::from(worker_pid),
                    next_updated_at,
                    expected.version,
                    expected.target,
                    expected.asset_name,
                    expected.sha256,
                    expected.binary_path,
                    expected.created_at,
                    expected.updated_at,
                    expected.detail,
                    BRIDGE_CLAIM_DETAIL_PREFIX,
                    expected.worker_pid.map(i64::from),
                    expected.state_schema_source,
                    expected.state_schema_target,
                    BRIDGE_CHOSEN_DETAIL_PREFIX,
                ],
            )
            .map_err(|error| format!("cannot conditionally claim ordinary update job: {error}"))?;
        if changed != 1 {
            return Ok(None);
        }
        let claimed = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .map_err(|error| format!("cannot re-read claimed ordinary update job: {error}"))?;
        tx.commit()
            .map_err(|error| format!("cannot commit ordinary worker claim: {error}"))?;
        Ok(Some(claimed))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn fail_stale_non_bridge_active_job(
        &mut self,
        expected: &UpdateJobRecord,
        detail: &str,
        now_ms: i64,
        before_write: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        if (expected.state != "queued" && expected.state != "installing")
            || is_bridge_tx_detail(expected.detail.as_deref())
        {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start stale active job fail transaction: {error}"))?;
        if !before_write()? {
            return Ok(false);
        }
        let schema_version = read_schema_version(&tx)?;
        let Some(current) = tx
            .query_row(
                &Self::job_query_on(&tx, "WHERE job_id = ?1")?,
                [expected.job_id.as_str()],
                decode_update_job,
            )
            .optional()
            .map_err(|error| format!("cannot read stale active job: {error}"))?
        else {
            return Ok(false);
        };
        if current.state_schema_source != expected.state_schema_source
            || current.state_schema_target != expected.state_schema_target
        {
            return Ok(false);
        }
        let schema_where = schema_columns_where_clause(schema_version, 15, 16);
        let changed = tx
            .execute(
                &format!(
                    "UPDATE update_jobs
                     SET state = 'failed', detail = ?2, updated_at = ?3
                     WHERE job_id = ?1
                       AND state = ?4
                       AND version = ?5
                       AND target = ?6
                       AND asset_name = ?7
                       AND sha256 = ?8
                       AND binary_path = ?9
                       AND created_at = ?10
                       AND updated_at = ?11
                       AND detail IS ?12
                       AND (detail IS NULL OR (substr(detail, 1, length(?13)) != ?13 AND substr(detail, 1, length(?17)) != ?17))
                       AND worker_pid IS ?14
                       AND {schema_where}"
                ),
                params![
                    expected.job_id,
                    bounded_detail(Some(detail)),
                    now_ms,
                    expected.state,
                    expected.version,
                    expected.target,
                    expected.asset_name,
                    expected.sha256,
                    expected.binary_path,
                    expected.created_at,
                    expected.updated_at,
                    expected.detail,
                    BRIDGE_CLAIM_DETAIL_PREFIX,
                    expected.worker_pid.map(i64::from),
                    expected.state_schema_source,
                    expected.state_schema_target,
                    BRIDGE_CHOSEN_DETAIL_PREFIX,
                ],
            )
            .map_err(|error| format!("cannot fail stale non-bridge active job: {error}"))?;
        tx.commit().map_err(|error| {
            format!("cannot commit stale non-bridge active job failure: {error}")
        })?;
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_existing_job(
        paths: &RuntimePaths,
        job_id: &str,
    ) -> Result<Option<UpdateJobRecord>, String> {
        Ok(Self::read_existing_job_snapshot(paths, job_id)?.map(|snapshot| snapshot.job))
    }

    /// Read a point-in-time snapshot of an existing update job without creating or mutating
    /// `update/state.db` or any sidecar (`-wal`/`-shm`/`-journal`), pinning path components and
    /// verifying store object identity before and after the read transaction.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn read_existing_job_snapshot(
        paths: &RuntimePaths,
        job_id: &str,
    ) -> Result<Option<UpdateJobSnapshot>, String> {
        for attempt in 0..2 {
            let Some(pinned) = unix_snapshot::pin_existing_store(paths)? else {
                return Ok(None);
            };
            let journal = unix_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-journal",
                "update state journal",
            )?;
            if journal.is_some_and(|st| st.st_size > 0) {
                return Err("update state database has an active rollback journal".to_owned());
            }
            let has_wal = unix_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-wal",
                "update state WAL",
            )?
            .is_some();
            let has_shm = unix_snapshot::inspect_optional_regular_at(
                &pinned.update_fd,
                "state.db-shm",
                "update state SHM",
            )?
            .is_some();

            if !has_wal && has_shm {
                return Err("update state database has -shm without -wal".to_owned());
            }

            let job = if has_wal && has_shm {
                match unix_snapshot::read_job_via_strict_ro_vfs(&pinned.db_path, |conn| {
                    Self::read_job_in_single_ro_tx(conn, job_id)
                }) {
                    Ok(job) => job,
                    Err(error) => {
                        let wal_now = unix_snapshot::inspect_optional_regular_at(
                            &pinned.update_fd,
                            "state.db-wal",
                            "update state WAL",
                        )?
                        .is_some();
                        let shm_now = unix_snapshot::inspect_optional_regular_at(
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
                match unix_snapshot::read_job_under_sqlite_exclusive_lock(
                    paths,
                    &pinned,
                    has_wal,
                    |conn| Self::read_job_in_single_ro_tx(conn, job_id),
                ) {
                    Ok(job) => job,
                    Err(unix_snapshot::LockedSnapshotOutcome::RetryLiveWal) if attempt == 0 => {
                        continue;
                    }
                    Err(unix_snapshot::LockedSnapshotOutcome::RetryLiveWal) => {
                        return Err(
                            "update state database transitioned concurrently during read"
                                .to_owned(),
                        );
                    }
                    Err(unix_snapshot::LockedSnapshotOutcome::Fatal(error)) => {
                        return Err(error);
                    }
                }
            };

            unix_snapshot::verify_store_identity(paths, pinned.identity)?;
            return Ok(job.map(|job| UpdateJobSnapshot {
                job,
                store_identity: pinned.identity,
            }));
        }
        Err("update state database changed concurrently during read".to_owned())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
    #[cfg(all(target_os = "macos", test))]
    pub(crate) fn open_and_claim_queued_job(
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        now_ms: i64,
    ) -> Result<(Self, UpdateJobRecord), String> {
        Self::open_and_claim_queued_job_inner(
            paths,
            expected,
            staged_identity,
            worker_pid,
            None,
            None,
            now_ms,
        )
    }

    /// Open an existing `UpdateStore` matching `expected.store_identity` and conditionally claim
    /// the single queued job for the compatibility bridge, recording a distinguishing `detail`
    /// marker in the same atomic `UPDATE` so continuation can prove the claim committed.
    #[cfg(target_os = "macos")]
    pub(crate) fn open_and_claim_bridge_queued_job(
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        expected_dead_worker_pid: Option<u32>,
        claim_detail: &str,
        now_ms: i64,
    ) -> Result<(Self, UpdateJobRecord), String> {
        Self::open_and_claim_queued_job_inner(
            paths,
            expected,
            staged_identity,
            worker_pid,
            expected_dead_worker_pid,
            Some(claim_detail),
            now_ms,
        )
    }

    #[cfg(target_os = "macos")]
    fn open_and_claim_queued_job_inner(
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        expected_dead_worker_pid: Option<u32>,
        claim_detail: Option<&str>,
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
        if expected_dead_worker_pid == Some(0) {
            return Err("invalid expected dead worker pid".to_owned());
        }
        if let Some(detail) = claim_detail
            && (detail.is_empty() || detail.len() > 512)
        {
            return Err("invalid update claim detail".to_owned());
        }
        let pinned = unix_snapshot::pin_existing_store(paths)?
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
        unix_snapshot::verify_store_identity(paths, expected.store_identity)?;
        let mut store = Self {
            conn,
            _guard: guard,
        };
        let claimed = store.claim_queued_job_inner(
            paths,
            expected,
            staged_identity,
            worker_pid,
            expected_dead_worker_pid,
            claim_detail,
            now_ms,
        )?;
        Ok((store, claimed))
    }

    /// Conditionally claim the single queued `expected.job` in one short `BEGIN IMMEDIATE`
    /// transaction after re-verifying store identity, optional staged binary identity, and every
    /// field of `expected.job`. Never modifies other jobs when zero rows match.
    #[cfg(target_os = "macos")]
    #[allow(clippy::too_many_arguments)]
    fn claim_queued_job_inner(
        &mut self,
        paths: &RuntimePaths,
        expected: &UpdateJobSnapshot,
        staged_identity: Option<FileObjectIdentity>,
        worker_pid: u32,
        expected_dead_worker_pid: Option<u32>,
        claim_detail: Option<&str>,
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
        if expected_dead_worker_pid == Some(0) {
            return Err("invalid expected dead worker pid".to_owned());
        }
        if let Some(detail) = claim_detail
            && (detail.is_empty() || detail.len() > 512)
        {
            return Err("invalid update claim detail".to_owned());
        }
        if expected
            .job
            .worker_pid
            .is_some_and(|pid| pid != worker_pid && expected_dead_worker_pid != Some(pid))
        {
            return Err(format!(
                "update job {} already belongs to worker pid {:?}",
                expected.job.job_id, expected.job.worker_pid
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("cannot start update claim transaction: {error}"))?;
        unix_snapshot::verify_store_identity(paths, expected.store_identity)?;
        if let Some(expected_staged) = staged_identity {
            unix_snapshot::verify_regular_file_identity(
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

        if !job_matches_for_claim(
            &expected.job,
            &current,
            worker_pid,
            expected_dead_worker_pid,
        ) {
            return Err(format!(
                "update job {} changed between snapshot read and claim",
                expected.job.job_id
            ));
        }

        let sql_dead_pid = expected
            .job
            .worker_pid
            .filter(|pid| expected_dead_worker_pid == Some(*pid))
            .map(i64::from);
        let next_detail = bounded_detail(claim_detail);
        let schema_where = schema_columns_where_clause(version, 14, 15);
        let changed = tx
            .execute(
                &format!(
                    "UPDATE update_jobs
                     SET worker_pid = ?2,
                         updated_at = ?3,
                         detail = COALESCE(?12, detail)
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
                           OR (?13 IS NOT NULL AND worker_pid = ?13 AND updated_at = ?11)
                       )
                       AND {schema_where}"
                ),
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
                    next_detail,
                    sql_dead_pid,
                    expected.job.state_schema_source,
                    expected.job.state_schema_target,
                ],
            )
            .map_err(|error| format!("cannot conditionally claim update job: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "conditional update job claim updated {changed} rows; refusing without mutating store"
            ));
        }

        unix_snapshot::verify_store_identity(paths, expected.store_identity)?;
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn schema_columns_where_clause(
    schema_version: i64,
    source_param: usize,
    target_param: usize,
) -> String {
    match schema_version {
        ..=1 => format!("?{source_param} IS NOT NULL AND ?{target_param} IS NOT NULL"),
        2 => format!("?{source_param} IS NOT NULL AND state_schema_target = ?{target_param}"),
        _ => {
            format!(
                "state_schema_source = ?{source_param} AND state_schema_target = ?{target_param}"
            )
        }
    }
}

#[cfg(target_os = "macos")]
fn job_matches_for_claim(
    expected: &UpdateJobRecord,
    current: &UpdateJobRecord,
    worker_pid: u32,
    expected_dead_worker_pid: Option<u32>,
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
            cur_pid == exp_pid
                && (exp_pid == worker_pid || expected_dead_worker_pid == Some(exp_pid))
                && current.updated_at == expected.updated_at
        }
        (Some(_), None) => false,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix_snapshot {
    #[cfg(target_os = "macos")]
    use super::FileObjectIdentity;
    use super::{RuntimePaths, StoreObjectIdentity};
    pub(super) use crate::state_store::ro_snapshot::{
        LockedSnapshotOutcome, identity_from_meta, identity_from_stat, inspect_optional_regular_at,
        open_locked_private_snapshot_connection, open_pinned_dir_tree,
        open_strict_ro_vfs_connection, validate_clean_absolute_path,
    };
    use rusqlite::Connection;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
    use std::fs;
    use std::path::{Path, PathBuf};

    const MAX_READ_DB_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_READ_WAL_BYTES: u64 = 32 * 1024 * 1024;

    pub(super) struct PinnedStore {
        _config_fd: fs::File,
        pub(super) update_fd: fs::File,
        _db_fd: fs::File,
        pub(super) db_path: PathBuf,
        pub(super) identity: StoreObjectIdentity,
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

    /// Verify store directory and `state.db` object identity WITHOUT opening or
    /// closing a second descriptor on `state.db`, preserving the held POSIX
    /// `PENDING_BYTE` record lock on `lock_fd`.
    pub(super) fn verify_store_identity_via_fd(
        paths: &RuntimePaths,
        expected: StoreObjectIdentity,
        lock_fd: &fs::File,
    ) -> Result<(), String> {
        validate_clean_absolute_path(&paths.config_dir, "config directory")?;
        let config_meta = fs::symlink_metadata(&paths.config_dir)
            .map_err(|error| format!("cannot inspect update state directory: {error}"))?;
        if config_meta.file_type().is_symlink() || !config_meta.is_dir() {
            return Err("update state path is not a real directory".to_owned());
        }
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
        if identity_from_stat(&config_stat) != expected.config_dir {
            return Err("update state store object identity changed".to_owned());
        }
        let update_fd = fs::File::from(
            openat(
                &config_fd,
                "update",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| {
                if error == rustix::io::Errno::NOENT {
                    "update state store disappeared".to_owned()
                } else {
                    format!("cannot open update state directory: {error}")
                }
            })?,
        );
        let update_stat = fstat(&update_fd)
            .map_err(|error| format!("cannot stat update state directory: {error}"))?;
        if FileType::from_raw_mode(update_stat.st_mode) != FileType::Directory {
            return Err("update state path is not a real directory".to_owned());
        }
        if identity_from_stat(&update_stat) != expected.update_dir {
            return Err("update state store object identity changed".to_owned());
        }
        let db_stat =
            statat(&update_fd, "state.db", AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
                if error == rustix::io::Errno::NOENT {
                    "update state store disappeared".to_owned()
                } else {
                    format!("cannot inspect update state database: {error}")
                }
            })?;
        if FileType::from_raw_mode(db_stat.st_mode) != FileType::RegularFile {
            return Err("update state database is not a real file".to_owned());
        }
        if identity_from_stat(&db_stat) != expected.db_file {
            return Err("update state store object identity changed".to_owned());
        }
        let lock_stat = fstat(lock_fd)
            .map_err(|error| format!("cannot stat locked update state database: {error}"))?;
        if FileType::from_raw_mode(lock_stat.st_mode) != FileType::RegularFile
            || identity_from_stat(&lock_stat) != expected.db_file
        {
            return Err("update state store object identity changed".to_owned());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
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

    pub(super) fn read_job_via_strict_ro_vfs<T>(
        db_path: &Path,
        read_fn: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        let conn = open_strict_ro_vfs_connection(db_path, "update state database")?;
        read_fn(&conn)
    }

    pub(super) fn read_job_under_sqlite_exclusive_lock<T>(
        paths: &RuntimePaths,
        pinned: &PinnedStore,
        has_wal: bool,
        read_fn: impl FnOnce(&Connection) -> Result<T, String>,
    ) -> Result<T, LockedSnapshotOutcome> {
        let (conn, _temp_guard) = open_locked_private_snapshot_connection(
            &pinned.update_fd,
            "state.db",
            pinned.identity.db_file,
            has_wal,
            |lock_fd| verify_store_identity_via_fd(paths, pinned.identity, lock_fd),
            MAX_READ_DB_BYTES,
            MAX_READ_WAL_BYTES,
            "update state database",
            false,
        )?;
        read_fn(&conn).map_err(LockedSnapshotOutcome::Fatal)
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

    #[cfg(target_os = "macos")]
    #[test]
    fn conditional_row_unchanged_updates_compare_schema_columns() {
        for changed_col in ["source", "target", "none"] {
            let (root, paths) = fixture();
            let mut store = UpdateStore::open(&paths).unwrap();
            let mut expected = job("upd-schema-cmp", "queued", 500);
            expected.detail = Some("verified candidate staged".to_owned());
            store.create_update_job(&expected).unwrap();
            if changed_col == "source" {
                store
                    .conn
                    .execute(
                        "UPDATE update_jobs SET state_schema_source = state_schema_source + 1 WHERE job_id = ?1",
                        [&expected.job_id],
                    )
                    .unwrap();
            } else if changed_col == "target" {
                store
                    .conn
                    .execute(
                        "UPDATE update_jobs SET state_schema_target = state_schema_target + 1 WHERE job_id = ?1",
                        [&expected.job_id],
                    )
                    .unwrap();
            }

            let pid = std::process::id();
            if changed_col == "none" {
                let claimed = store
                    .claim_ordinary_queued_job_pid(&expected, pid, 510, || Ok(true))
                    .unwrap();
                assert!(claimed.is_some());
                assert!(
                    !store
                        .supersede_queued_job_if_unchanged(
                            &expected,
                            pid + 1,
                            None,
                            "superseded",
                            520,
                            || Ok(true)
                        )
                        .unwrap()
                );

                let (root2, paths2) = fixture();
                let mut store2 = UpdateStore::open(&paths2).unwrap();
                store2.create_update_job(&expected).unwrap();
                assert!(
                    store2
                        .supersede_queued_job_if_unchanged(
                            &expected,
                            pid,
                            None,
                            "superseded",
                            520,
                            || Ok(true)
                        )
                        .unwrap()
                );
                let row2 = store2.update_job(&expected.job_id).unwrap().unwrap();
                assert_eq!(row2.state, "superseded");
                assert_eq!(row2.worker_pid, Some(pid));
                drop(store2);
                fs::remove_dir_all(root2).ok();

                let (root3, paths3) = fixture();
                let mut store3 = UpdateStore::open(&paths3).unwrap();
                store3.create_update_job(&expected).unwrap();
                assert!(
                    store3
                        .fail_stale_non_bridge_active_job(&expected, "stale", 530, || Ok(true))
                        .unwrap()
                );
                assert_eq!(
                    store3.update_job(&expected.job_id).unwrap().unwrap().state,
                    "failed"
                );
                drop(store3);
                fs::remove_dir_all(root3).ok();
            } else {
                let claimed = store
                    .claim_ordinary_queued_job_pid(&expected, pid, 510, || Ok(true))
                    .unwrap();
                let superseded = store
                    .supersede_queued_job_if_unchanged(
                        &expected,
                        pid,
                        None,
                        "superseded",
                        520,
                        || Ok(true),
                    )
                    .unwrap();
                let failed = store
                    .fail_stale_non_bridge_active_job(&expected, "stale", 530, || Ok(true))
                    .unwrap();
                assert!(claimed.is_none(), "changed_col={changed_col}");
                assert!(!superseded, "changed_col={changed_col}");
                assert!(!failed, "changed_col={changed_col}");
                let reconciled = store
                    .reconcile_chosen_job_if_unchanged(
                        &expected,
                        "legacy_bridge_chosen:epoch=1:serial=1:pair=c:edge_complete=confirmed",
                        540,
                        || Ok(true),
                    )
                    .unwrap();
                assert!(!reconciled, "changed_col={changed_col}");
            }
            drop(store);
            fs::remove_dir_all(root).ok();
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reconcile_chosen_job_if_unchanged_checks_all_columns_and_preserves_pid() {
        let (root, paths) = fixture();
        let mut store = UpdateStore::open(&paths).unwrap();
        let mut expected = job("upd-chosen-reconcile", "queued", 500);
        expected.detail = Some("legacy_bridge_claimed:epoch=500:serial=1:pair=abc".to_owned());
        expected.worker_pid = Some(4242);
        store.create_update_job(&expected).unwrap();

        assert!(
            !store
                .reconcile_chosen_job_if_unchanged(
                    &expected,
                    "legacy_bridge_chosen:epoch=500:serial=1:pair=abc:edge_complete=confirmed",
                    510,
                    || Ok(false),
                )
                .unwrap()
        );
        assert_eq!(
            store.update_job(&expected.job_id).unwrap().unwrap().state,
            "queued"
        );

        let mut wrong_pid = expected.clone();
        wrong_pid.worker_pid = Some(9999);
        assert!(
            !store
                .reconcile_chosen_job_if_unchanged(
                    &wrong_pid,
                    "legacy_bridge_chosen:epoch=500:serial=1:pair=abc:edge_complete=confirmed",
                    510,
                    || Ok(true),
                )
                .unwrap()
        );

        let mut wrong_detail = expected.clone();
        wrong_detail.detail = Some("other".to_owned());
        assert!(
            !store
                .reconcile_chosen_job_if_unchanged(
                    &wrong_detail,
                    "legacy_bridge_chosen:epoch=500:serial=1:pair=abc:edge_complete=confirmed",
                    510,
                    || Ok(true),
                )
                .unwrap()
        );

        assert!(
            store
                .reconcile_chosen_job_if_unchanged(
                    &expected,
                    "legacy_bridge_chosen:epoch=500:serial=1:pair=abc:edge_complete=confirmed",
                    520,
                    || Ok(true),
                )
                .unwrap()
        );
        let reconciled = store.update_job(&expected.job_id).unwrap().unwrap();
        assert_eq!(reconciled.state, "program_chosen_pending_new_owner");
        assert_eq!(reconciled.worker_pid, Some(4242));
        assert_eq!(reconciled.updated_at, 520);
        assert_eq!(
            reconciled.detail.as_deref(),
            Some("legacy_bridge_chosen:epoch=500:serial=1:pair=abc:edge_complete=confirmed")
        );
        drop(store);
        fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn supersede_queued_job_if_unchanged_preserves_expected_dead_pid_and_rejects_unmatched_pid() {
        let (root, paths) = fixture();
        let mut store = UpdateStore::open(&paths).unwrap();
        let dead_pid = std::process::id().saturating_add(10_000);
        let mut expected = job("upd-supersede-dead-pid", "queued", 500);
        expected.detail = Some("verified candidate staged".to_owned());
        expected.worker_pid = Some(dead_pid);
        store.create_update_job(&expected).unwrap();

        let self_pid = std::process::id();
        assert!(
            !store
                .supersede_queued_job_if_unchanged(
                    &expected,
                    self_pid,
                    None,
                    "superseded by j1",
                    510,
                    || Ok(true),
                )
                .unwrap()
        );
        assert!(
            !store
                .supersede_queued_job_if_unchanged(
                    &expected,
                    self_pid,
                    Some(dead_pid + 1),
                    "superseded by j1",
                    510,
                    || Ok(true),
                )
                .unwrap()
        );
        assert!(
            !store
                .supersede_queued_job_if_unchanged(
                    &expected,
                    self_pid,
                    Some(dead_pid),
                    "superseded by j1",
                    510,
                    || Ok(false),
                )
                .unwrap()
        );
        assert_eq!(
            store.update_job(&expected.job_id).unwrap().unwrap().state,
            "queued"
        );

        assert!(
            store
                .supersede_queued_job_if_unchanged(
                    &expected,
                    self_pid,
                    Some(dead_pid),
                    "superseded by j1",
                    520,
                    || Ok(true),
                )
                .unwrap()
        );
        let row = store.update_job(&expected.job_id).unwrap().unwrap();
        assert_eq!(row.state, "superseded");
        assert_eq!(row.worker_pid, Some(dead_pid));
        assert_eq!(row.updated_at, 520);
        drop(store);
        fs::remove_dir_all(root).ok();
    }
}
