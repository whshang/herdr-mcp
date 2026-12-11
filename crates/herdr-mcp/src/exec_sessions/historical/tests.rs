use super::*;
use crate::state_store::StateStore;
use rusqlite::OpenFlags;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Rig {
    root: PathBuf,
    live: PathBuf,
    frozen: PathBuf,
    spools: PathBuf,
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "h3-history-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let state = root.join("state");
        let store = StateStore::open_in_dir(&state, "state").unwrap();
        for id in [
            "es-ok",
            "es-missing",
            "es-wrong",
            "es-invalid",
            "es-partial",
            "es-symlink",
            "es-badlen",
            "es-active",
            "es-interrupted",
            "es-expired",
            "es-noend",
            "es-noexit",
            "es-conflict",
            "es-signal",
        ] {
            store.record_exec_running(id, 8765, Some(8765), 10).unwrap();
            if id != "es-active" {
                let phase = if id == "es-interrupted" {
                    "closed_before_restart"
                } else {
                    "closed"
                };
                store
                    .settle_exec_session(
                        id,
                        phase,
                        (id != "es-noend").then_some(20),
                        (!matches!(id, "es-noexit" | "es-signal")).then_some(0),
                        matches!(id, "es-conflict" | "es-signal").then_some("SIGTERM"),
                        if id == "es-expired" { 30 } else { 200 },
                    )
                    .unwrap();
            }
        }
        let live = state.join("state.db");
        let frozen = root.join("coherent.db");
        let db = Connection::open(&live).unwrap();
        db.execute("VACUUM INTO ?1", [frozen.to_str().unwrap()])
            .unwrap();
        drop(db);
        drop(store);
        let spools = state.join("exec-spools");
        fs::create_dir(&spools).unwrap();
        let out = Self {
            root,
            live,
            frozen,
            spools,
        };
        for id in [
            "es-ok",
            "es-active",
            "es-interrupted",
            "es-expired",
            "es-noend",
            "es-noexit",
            "es-conflict",
            "es-signal",
            "es-orphan",
            "es-partial",
        ] {
            out.spool(id, id, "YWNr", 3);
        }
        out.spool("es-wrong", "different", "YWNr", 3);
        out.spool("es-invalid", "es-invalid", "???", 3);
        out.spool("es-badlen", "es-badlen", "", 1);
        fs::write(out.spools.join("es_partial.tmp"), b"old writer").unwrap();
        std::os::unix::fs::symlink(
            out.spools.join("es_ok.spool"),
            out.spools.join("es_symlink.spool"),
        )
        .unwrap();
        out
    }
    fn spool(&self, name: &str, id: &str, stdout: &str, n: usize) {
        fs::write(self.spools.join(format!("{}.spool",marker_safe_id(name))),serde_json::to_vec(&serde_json::json!({"version":1,"session_id":id,"stdout_bytes":n,"stderr_bytes":0,"truncated":false,"stdout_tail":stdout,"stderr_tail":""})).unwrap()).unwrap();
    }
    fn ro(&self) -> Connection {
        Connection::open_with_flags(
            format!("file:{}?immutable=1", self.frozen.display()),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap()
    }
    fn view(&self, db: &Connection, id: &str) -> Result<Observation, HistoryError> {
        historical(db, &File::open(&self.spools).unwrap(), id, 50)
    }
}
// Compare every fixture file and mode, including absent-before/after sidecars and symlink targets.
fn inventory(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn walk(p: &Path, base: &Path, inv: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        for e in fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            let bytes = if m.is_file() {
                fs::read(&p).unwrap()
            } else if m.file_type().is_symlink() {
                fs::read_link(&p)
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec()
            } else {
                vec![]
            };
            inv.insert(
                p.strip_prefix(base).unwrap().into(),
                (m.permissions().mode(), bytes),
            );
            if m.is_dir() {
                walk(&p, base, inv);
            }
        }
    }
    let mut inv = BTreeMap::new();
    walk(root, root, &mut inv);
    inv
}
fn unchanged(a: &BTreeMap<PathBuf, (u32, Vec<u8>)>, b: &BTreeMap<PathBuf, (u32, Vec<u8>)>) {
    let paths: std::collections::BTreeSet<_> = a.keys().chain(b.keys()).collect();
    for path in paths {
        assert!(
            a.get(path) == b.get(path),
            "fixture path {path:?} differs; before/after mode and size = {:?}/{:?}",
            a.get(path).map(|(m, v)| (m, v.len())),
            b.get(path).map(|(m, v)| (m, v.len()))
        );
    }
}
#[test]
fn completed_and_missing_are_distinct_without_touching_quiet_files() {
    let f = Rig::new();
    let before = inventory(&f.root);
    {
        let db = f.ro();
        let Observation::Found(h) = f.view(&db, "es-ok").unwrap() else {
            panic!("expected closed history")
        };
        assert_eq!(
            (
                h.id.as_str(),
                h.started,
                h.ended,
                h.expires,
                h.exit_code,
                h.truncated
            ),
            ("es-ok", 10, 20, 200, Some(0), false)
        );
        assert_eq!(h.stdout_tail, b"ack");
        let Observation::Found(h) = f.view(&db, "es-signal").unwrap() else {
            panic!("missing observed signal")
        };
        assert_eq!((h.exit_code, h.signal.as_deref()), (None, Some("SIGTERM")));
        assert!(h.stderr_tail.is_empty());
        assert_eq!(f.view(&db, "es-absent").unwrap(), Observation::Missing);
    }
    unchanged(&before, &inventory(&f.root));
}
#[test]
fn incomplete_evidence_never_becomes_not_found_or_authority_to_recover() {
    let f = Rig::new();
    let before = inventory(&f.root);
    {
        let db = f.ro();
        for (id, reason) in [
            ("es-active", Reason::NotSettled),
            ("es-interrupted", Reason::NotSettled),
            ("es-noend", Reason::IncompleteRecord),
            ("es-noexit", Reason::IncompleteRecord),
            ("es-conflict", Reason::IncompleteRecord),
            ("es-expired", Reason::OutsideRetention),
            ("es-orphan", Reason::OrphanSpool),
            ("es-partial", Reason::PartialSpool),
            ("es-wrong", Reason::InvalidSpool),
            ("es-invalid", Reason::InvalidSpool),
            ("es-badlen", Reason::InvalidSpool),
            ("es-missing", Reason::MissingSpool),
        ] {
            assert_eq!(
                f.view(&db, id).unwrap(),
                Observation::Uncertain(reason),
                "{id}"
            );
        }
        assert!(matches!(
            f.view(&db, "es-symlink"),
            Err(HistoryError::Io(_))
        ));
        assert!(matches!(
            f.view(&db, "../out"),
            Err(HistoryError::InvalidId)
        ));
    }
    unchanged(&before, &inventory(&f.root));
}
#[test]
fn sql_failure_and_writable_source_are_errors_not_misses() {
    let f = Rig::new();
    let broken = f.root.join("no-schema.db");
    Connection::open(&broken)
        .unwrap()
        .execute_batch("CREATE TABLE different(x)")
        .unwrap();
    let before = inventory(&f.root);
    let db = Connection::open_with_flags(
        format!("file:{}?immutable=1", broken.display()),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    assert!(matches!(f.view(&db, "es-ok"), Err(HistoryError::Sql(_))));
    assert!(matches!(
        f.view(&Connection::open_in_memory().unwrap(), "es-ok"),
        Err(HistoryError::WritableConnection)
    ));
    drop(db);
    unchanged(&before, &inventory(&f.root));
}
#[test]
#[ignore = "explicit child of active_wal_ack_survives_history_projection"]
fn independent_writer() {
    let Some(p) = std::env::var_os("H3_HISTORY_TEST_DB") else {
        panic!("child fixture missing")
    };
    let db = Connection::open(p).unwrap();
    db.execute(
        "UPDATE exec_sessions SET started_at=11 WHERE session_id='es-active'",
        [],
    )
    .map(|n| assert_eq!(n, 1))
    .unwrap();
    assert_eq!(
        db.query_row(
            "SELECT started_at FROM exec_sessions WHERE session_id='es-active'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        11
    );
    println!("H3_HISTORY_ACK_11");
}
#[test]
fn active_wal_ack_survives_history_projection() {
    let f = Rig::new();
    let old = Connection::open(&f.live).unwrap();
    let mode: String = old
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    old.execute(
        "UPDATE exec_sessions SET started_at=9 WHERE session_id='es-active'",
        [],
    )
    .unwrap();
    let db = Connection::open_with_flags(&f.live, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(matches!(f.view(&db, "es-ok"), Ok(Observation::Found(_))));
    let reply = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exec_sessions::historical::tests::independent_writer",
            "--ignored",
            "--nocapture",
        ])
        .env("H3_HISTORY_TEST_DB", &f.live)
        .output()
        .unwrap();
    assert!(
        reply.status.success()
            && String::from_utf8_lossy(&reply.stdout).contains("H3_HISTORY_ACK_11")
    );
    assert_eq!(
        f.view(&db, "es-active").unwrap(),
        Observation::Uncertain(Reason::NotSettled)
    );
    assert_eq!(old.query_row("SELECT state,started_at,ended_at,expires_at FROM exec_sessions WHERE session_id='es-active'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,Option<i64>>(2)?,r.get::<_,Option<i64>>(3)?))).unwrap(),("running".into(),11,None,None));
    assert!(f.spools.join("es_active.spool").is_file());
}
