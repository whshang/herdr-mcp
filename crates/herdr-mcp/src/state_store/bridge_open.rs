//! Deliberately unreachable from normal launch. A point-in-time snapshot is not by itself
//! evidence of current admission, stable path ownership, or compatibility of concurrent writers.
use super::*;
use rusqlite::{OpenFlags, config::DbConfig};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Id(u64, u64);
fn id(p: &Path) -> Result<Id, String> {
    let m = std::fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    if m.file_type().is_symlink() {
        return Err("bridge path aliases another object".into());
    }
    Ok(Id(m.dev(), m.ino()))
}
/// No production constructor: a platform authority must bind the admitted install, store,
/// supported writer set, and a coherent detached snapshot containing all WAL-committed data.
/// A cached digest, env switch, old job or schema number cannot create this witness.
pub(crate) struct BridgeStoreWitness {
    dir: std::path::PathBuf,
    dir_id: Id,
    db: Id,
    snapshot: std::path::PathBuf,
    snapshot_sha: String,
}
fn schema_shape(c: &Connection) -> Result<Vec<(String, String, String, String)>, String> {
    let mut s=c.prepare("SELECT type,name,tbl_name,coalesce(sql,'') FROM sqlite_schema ORDER BY type,name,tbl_name,sql").map_err(|e|e.to_string())?;
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}
fn digest(p: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = File::open(p).map_err(|e| e.to_string())?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 256 * 1024 * 1024 {
        return Err("unsupported detached snapshot".into());
    }
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > meta.len() {
            return Err("snapshot changed".into());
        }
        h.update(&buf[..n]);
    }
    if size != meta.len() {
        return Err("snapshot changed".into());
    }
    Ok(format!("{:x}", h.finalize()))
}
impl BridgeStoreWitness {
    fn pin(&self, dir: &Path) -> Result<std::path::PathBuf, String> {
        let path = dir.join("state.db");
        if dir != self.dir
            || dir.canonicalize().map_err(|e| e.to_string())? != dir
            || id(dir)? != self.dir_id
            || id(&path)? != self.db
        {
            return Err("bridge live store identity changed".into());
        }
        let mut h = [0u8; 20];
        let f = File::open(&path).map_err(|e| e.to_string())?;
        let meta = f.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || Id(meta.dev(), meta.ino()) != self.db {
            return Err("bridge store is not the recorded regular file".into());
        }
        f.read_exact_at(&mut h, 0).map_err(|e| e.to_string())?;
        if &h[..16] != b"SQLite format 3\0" || h[18..20] != [2, 2] {
            return Err("bridge refuses a journal-mode transition".into());
        }
        let mut present = 0;
        for suffix in ["-wal", "-shm", "-journal"] {
            let side = dir.join(format!("state.db{suffix}"));
            match std::fs::symlink_metadata(side) {
                Ok(m) if m.is_file() && suffix != "-journal" => {
                    present += 1;
                }
                Ok(_) => return Err("bridge refuses a hot/unknown sidecar layout".into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if present == 1 {
            return Err("bridge refuses incomplete WAL/SHM layout".into());
        }
        Ok(path)
    }
    fn validate_detached(&self) -> Result<(), String> {
        let path = &self.snapshot;
        let object = id(path)?;
        if path.canonicalize().map_err(|e| e.to_string())? != *path
            || path.starts_with(&self.dir)
            || id(path)? == self.db
            || digest(path)? != self.snapshot_sha
        {
            return Err("detached snapshot identity mismatch".into());
        }
        // An immutable SQLite open ignores WAL. The snapshot must already be a checkpointed,
        // self-contained export in independent storage, never a byte copy of a live main DB.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut side = path.as_os_str().to_os_string();
            side.push(suffix);
            match std::fs::symlink_metadata(side) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err("detached snapshot has unresolved sidecar".into()),
            }
        }
        let mut u = url::Url::from_file_path(path).map_err(|_| "invalid snapshot path")?;
        u.set_query(Some("mode=ro&immutable=1"));
        let inspect = Connection::open_with_flags(
            u.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|e| e.to_string())?;
        if schema::i64_schema_version(&inspect).map_err(|e| e.to_string())? != SCHEMA_VERSION {
            return Err("bridge incompatible numbered schema".into());
        }
        let expected = StateStore::open(":memory:")?;
        if schema_shape(&inspect)? != schema_shape(&expected.conn)? {
            return Err("bridge requires auxiliary/schema repair".into());
        }
        let has_exec: bool = inspect
            .query_row("SELECT EXISTS(SELECT 1 FROM exec_sessions)", [], |r| {
                r.get(0)
            })
            .map_err(|e| e.to_string())?;
        if has_exec {
            return Err("bridge exec recovery not qualified".into());
        }
        let stale: bool = inspect
            .query_row(HAS_STALE_BROWSER_SESSION_LOCATORS_SQL, [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if stale {
            return Err("bridge requires locator cleanup".into());
        }
        if id(path)? != object || digest(path)? != self.snapshot_sha {
            return Err("detached snapshot changed during inspection".into());
        }
        Ok(())
    }
}
// Actual normal StateStore backend, but no creating, migrating, pruning, journal-mode
// PRAGMA or application reads against the live file before handing the open connection back.
pub(crate) struct EmptyRecoveryStore(StateStore);
impl EmptyRecoveryStore {
    pub(crate) fn into_store(self) -> StateStore {
        self.0
    }
}
pub(crate) fn open_compat_startup_pair(
    dir: &Path,
    proof: &BridgeStoreWitness,
) -> Result<(StateStore, EmptyRecoveryStore), String> {
    proof.pin(dir)?;
    proof.validate_detached()?;
    let spool = dir.join("exec-spools");
    let meta =
        std::fs::symlink_metadata(&spool).map_err(|_| "bridge requires preexisting exec spool")?;
    if !meta.is_dir()
        || meta.mode() & 0o777 != 0o700
        || std::fs::read_dir(&spool)
            .map_err(|e| e.to_string())?
            .next()
            .is_some()
    {
        return Err("bridge requires empty existing exec spool".into());
    }
    Ok((
        open_pinned(dir, proof)?,
        EmptyRecoveryStore(open_pinned(dir, proof)?),
    ))
}
#[cfg(test)]
pub(crate) fn open_existing_for_admitted_bridge(
    dir: &Path,
    proof: &BridgeStoreWitness,
) -> Result<StateStore, String> {
    proof.pin(dir)?;
    proof.validate_detached()?;
    open_pinned(dir, proof)
}
fn open_pinned(dir: &Path, proof: &BridgeStoreWitness) -> Result<StateStore, String> {
    let path = proof.pin(dir)?;
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS as u64))
        .map_err(|e| e.to_string())?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)
        .map_err(|e| e.to_string())?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|e| e.to_string())?;
    proof.pin(dir)?;
    Ok(StateStore {
        path: Some(path),
        conn,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        _temp_snapshot: None,
        unregistered_source_turns: Vec::new(),
        request_ledger: crate::request_ledger::RequestLedger::default(),
        durable_boot_id: crate::durable_request_ledger::new_durable_boot_id(),
    })
}
#[cfg(test)]
pub(super) fn fixture_witness(dir: &Path, snapshot: &Path) -> BridgeStoreWitness {
    BridgeStoreWitness {
        dir: dir.into(),
        dir_id: id(dir).unwrap(),
        db: id(&dir.join("state.db")).unwrap(),
        snapshot: snapshot.into(),
        snapshot_sha: digest(snapshot).unwrap(),
    }
}
