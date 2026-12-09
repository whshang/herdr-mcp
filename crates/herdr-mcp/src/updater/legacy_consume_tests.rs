//! Test-only executable protocol. This database SIMULATES a separate trusted compare/consume
//! authority. Putting this SQLite file in a user's install would NOT provide that authority.
//! The local selector is only an effect; no caller-accessible marker, env bit or PID is proof.
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::{
    fs::{self, File},
    os::unix::{
        fs::{MetadataExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[derive(Debug, PartialEq, Eq)]
enum Deny {
    Absent,
    WrongInstall,
    Stale,
    Spent,
    WrongOwner,
    UnknownLayout,
    Failure,
}
type C<T> = Result<T, Deny>;
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    job: String,
    epoch: i64,
    pair: String,
}
struct TrustedReceipt {
    key: Key,
    install: String,
}
struct ObservedInstall {
    root: PathBuf,
    dir: File,
    id: String,
}
impl ObservedInstall {
    fn inspect(root: &Path) -> C<Self> {
        let path = fs::canonicalize(root).map_err(|_| Deny::WrongInstall)?;
        if path != root {
            return Err(Deny::WrongInstall);
        }
        let dir = File::open(&path).map_err(|_| Deny::WrongInstall)?;
        let m = dir.metadata().map_err(|_| Deny::WrongInstall)?;
        if !m.is_dir() {
            return Err(Deny::WrongInstall);
        }
        Ok(Self {
            root: path,
            dir,
            id: format!("{}:{}", m.dev(), m.ino()),
        })
    }
    fn present(&self) -> C<()> {
        let fd = self.dir.metadata().map_err(|_| Deny::WrongInstall)?;
        let on = fs::symlink_metadata(&self.root).map_err(|_| Deny::WrongInstall)?;
        if !on.is_dir() || (fd.dev(), fd.ino()) != (on.dev(), on.ino()) {
            return Err(Deny::WrongInstall);
        }
        Ok(())
    }
}
// A worker identity issued by this lab's launch supervisor, not input supplied by an updater.
struct Owner(String);
struct EndedOwner(Owner);
// Only the test supervisor that spawned this exact Child can construct an EndedOwner.
// The production design still needs an equivalent process-lifetime witness, not a PID lookup.
struct Supervised {
    child: Child,
    owner: Owner,
}
impl Supervised {
    fn reap(mut self) -> (EndedOwner, std::process::ExitStatus) {
        let status = self.child.wait().unwrap();
        (EndedOwner(self.owner), status)
    }
}
struct Lease {
    key: Key,
    install: String,
    owner: String,
    serial: i64,
}
struct Authority(PathBuf);
enum Effect {
    SelectTarget,
    AlreadySelected,
}
impl Authority {
    fn connection(&self) -> C<Connection> {
        let c = Connection::open_with_flags(&self.0, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|_| Deny::Failure)?;
        c.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| Deny::Failure)?;
        c.execute_batch("PRAGMA synchronous=FULL;")
            .map_err(|_| Deny::Failure)?;
        Ok(c)
    }
    fn receipt(&self, i: &ObservedInstall) -> C<TrustedReceipt> {
        let key = self
            .connection()?
            .query_row(
                "SELECT job,epoch,pair FROM active WHERE install=?1",
                [&i.id],
                |r| {
                    Ok(Key {
                        job: r.get(0)?,
                        epoch: r.get(1)?,
                        pair: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|_| Deny::Failure)?
            .ok_or(Deny::Absent)?;
        Ok(TrustedReceipt {
            key,
            install: i.id.clone(),
        })
    }
    fn txn<T>(&self, f: impl FnOnce(&Transaction<'_>) -> C<T>) -> C<T> {
        let mut c = self.connection()?;
        let t = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| Deny::Failure)?;
        let value = f(&t)?;
        t.commit().map_err(|_| Deny::Failure)?;
        Ok(value)
    }
    fn check<'a, 'b>(
        r: Option<&'a TrustedReceipt>,
        install: Option<&'b ObservedInstall>,
    ) -> C<(&'a TrustedReceipt, &'b ObservedInstall)> {
        let r = r.ok_or(Deny::Absent)?;
        let i = install.ok_or(Deny::WrongInstall)?;
        i.present()?;
        if i.id != r.install {
            return Err(Deny::WrongInstall);
        }
        Ok((r, i))
    }
    fn claim(
        &self,
        r: Option<&TrustedReceipt>,
        i: Option<&ObservedInstall>,
        owner: &Owner,
    ) -> C<Lease> {
        let (r, i) = Self::check(r, i)?;
        self.txn(|tx|{
          let (job,epoch,pair,state):(String,i64,String,String)=tx.query_row("SELECT job,epoch,pair,phase FROM active WHERE install=?1",[&i.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(|_|Deny::Failure)?.ok_or(Deny::Absent)?;
          if (job,epoch,pair)!=(r.key.job.clone(),r.key.epoch,r.key.pair.clone()){return Err(Deny::Stale)}
          if state!="issued"{return Err(Deny::Spent)}
          let n=tx.execute("UPDATE active SET phase='spent',owner=?1,serial=1 WHERE install=?2 AND epoch=?3 AND phase='issued'",params![owner.0,i.id,r.key.epoch]).map_err(|_|Deny::Failure)?;
          if n!=1{return Err(Deny::Spent)}
          tx.execute("INSERT INTO audit(install,epoch,event) VALUES(?1,?2,'consume')",params![i.id,r.key.epoch]).map_err(|_|Deny::Failure)?;
          Ok(Lease{key:r.key.clone(),install:i.id.clone(),owner:owner.0.clone(),serial:1})
        })
    }
    fn recover(
        &self,
        r: Option<&TrustedReceipt>,
        i: Option<&ObservedInstall>,
        dead: &EndedOwner,
        new: &Owner,
    ) -> C<Lease> {
        let (r, i) = Self::check(r, i)?;
        if dead.0.0 == new.0 {
            return Err(Deny::WrongOwner);
        }
        self.txn(|t|{
            let serial=t.query_row("UPDATE active SET owner=?1,serial=serial+1 WHERE install=?2 AND job=?3 AND epoch=?4 AND pair=?5 AND owner=?6 AND phase IN ('spent','applied') RETURNING serial",
              params![new.0,i.id,r.key.job,r.key.epoch,r.key.pair,dead.0.0],|r|r.get(0)).optional().map_err(|_|Deny::Failure)?.ok_or(Deny::WrongOwner)?;
            t.execute("INSERT INTO audit(install,epoch,event) VALUES(?1,?2,'recover')",params![i.id,r.key.epoch]).map_err(|_|Deny::Failure)?;
            Ok(Lease{key:r.key.clone(),install:i.id.clone(),owner:new.0.clone(),serial})
        })
    }
    // Authority serializes checking the active spend with the *actual one* file operation.
    // A previously returned lease is never sufficient on its own. The filesystem and DB are
    // not claimed to form one atomic commit. If interrupted after rename, re-entry finishes
    // in the forward direction and fsyncs the parent even if the target already matches.
    fn apply(&self, l: &Lease, i: &ObservedInstall, after_rename: impl FnOnce()) -> C<Effect> {
        i.present()?;
        if l.install != i.id {
            return Err(Deny::WrongInstall);
        }
        self.txn(|t|{
          let phase:Option<String>=t.query_row("SELECT phase FROM active WHERE install=?1 AND job=?2 AND epoch=?3 AND pair=?4 AND owner=?5 AND serial=?6",
            params![i.id,l.key.job,l.key.epoch,l.key.pair,l.owner,l.serial],|r|r.get(0)).optional().map_err(|_|Deny::Failure)?;
          let phase=phase.ok_or(Deny::WrongOwner)?;if !matches!(&phase[..],"spent"|"applied"){return Err(Deny::WrongOwner)}
          let ptr=i.root.join("current");let actual=fs::read_link(&ptr).map_err(|_|Deny::UnknownLayout)?;
          let result=if actual==Path::new("generations/b"){Effect::AlreadySelected}
          else if actual==Path::new("generations/a") && phase=="spent"{
              let next=i.root.join(format!(".next-{}",l.serial));symlink("generations/b",&next).map_err(|_|Deny::Failure)?;
              fs::rename(next,&ptr).map_err(|_|Deny::Failure)?;after_rename();Effect::SelectTarget
          }else{return Err(Deny::UnknownLayout)};
          i.dir.sync_all().map_err(|_|Deny::Failure)?;
          if phase!="applied"{
              t.execute("UPDATE active SET phase='applied' WHERE install=?1",[&i.id]).map_err(|_|Deny::Failure)?;
              t.execute("INSERT INTO audit(install,epoch,event) VALUES(?1,?2,'apply')",params![i.id,l.key.epoch]).map_err(|_|Deny::Failure)?;
          }Ok(result)
        })
    }
}
struct Rig {
    root: PathBuf,
    auth: Authority,
    install: ObservedInstall,
}
impl Rig {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "h3-install-cas-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let volume = root.join("install");
        for g in ["a", "b"] {
            fs::create_dir_all(volume.join("generations").join(g)).unwrap();
        }
        symlink("generations/a", volume.join("current")).unwrap();
        let inst = ObservedInstall::inspect(&volume).unwrap();
        let auth = Authority(root.join("external-authority.db"));
        let c = Connection::open(&auth.0).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE active(install TEXT PRIMARY KEY,job TEXT NOT NULL,epoch INTEGER NOT NULL,pair TEXT NOT NULL,phase TEXT NOT NULL,owner TEXT,serial INTEGER NOT NULL); CREATE TABLE audit(install TEXT,epoch INTEGER,event TEXT); CREATE UNIQUE INDEX one_spend ON audit(install,epoch) WHERE event='consume';").unwrap();
        c.execute(
            "INSERT INTO active VALUES(?1,'job-once',8,'fixture-qualified-pair','issued',NULL,0)",
            [&inst.id],
        )
        .unwrap();
        Self {
            root,
            auth,
            install: inst,
        }
    }
    fn count(&self, event: &str) -> i64 {
        self.auth
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM audit WHERE event=?1", [event], |r| {
                r.get(0)
            })
            .unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn legacy_consume_two_contenders_get_one_durable_spend_not_two_grants() {
    let rig = Rig::new();
    let auth = &rig.auth;
    let i = &rig.install;
    let r = auth.receipt(i).unwrap();
    let gate = std::sync::Barrier::new(3);
    let results = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            gate.wait();
            auth.claim(Some(&r), Some(i), &Owner("first".into()))
        });
        let b = scope.spawn(|| {
            gate.wait();
            auth.claim(Some(&r), Some(i), &Owner("second".into()))
        });
        gate.wait();
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(Deny::Spent)))
            .count(),
        1
    );
    assert_eq!(rig.count("consume"), 1);
    assert_eq!(
        fs::read_link(i.root.join("current")).unwrap(),
        Path::new("generations/a")
    );
    let reopened = Authority(auth.0.clone());
    assert!(matches!(
        reopened.claim(Some(&r), Some(i), &Owner("third".into())),
        Err(Deny::Spent)
    ));
}
#[test]
fn legacy_consume_missing_or_replayed_evidence_never_changes_selector() {
    let rig = Rig::new();
    let a = &rig.auth;
    let i = &rig.install;
    let r = a.receipt(i).unwrap();
    let owner = Owner("fixture".into());
    assert!(matches!(a.claim(None, Some(i), &owner), Err(Deny::Absent)));
    assert!(matches!(
        a.claim(Some(&r), None, &owner),
        Err(Deny::WrongInstall)
    ));
    let other = ObservedInstall::inspect(&rig.root).unwrap();
    assert!(matches!(
        a.claim(Some(&r), Some(&other), &owner),
        Err(Deny::WrongInstall)
    ));
    // Only the fixture issuer advances the trusted authority. A byte-identical stale local
    // receipt for the old attempt must NOT reacquire, even though job/ID/pair still match.
    a.connection()
        .unwrap()
        .execute("UPDATE active SET epoch=9 WHERE install=?1", [&i.id])
        .unwrap();
    assert!(matches!(
        a.claim(Some(&r), Some(i), &owner),
        Err(Deny::Stale)
    ));
    assert_eq!(rig.count("consume"), 0);
    assert_eq!(
        fs::read_link(i.root.join("current")).unwrap(),
        Path::new("generations/a")
    );
}
const HELPER: &str = "updater::legacy_consume_tests::legacy_consume_crash_child";
#[test]
#[ignore = "isolated child controlled by a private socket and real Child handle"]
fn legacy_consume_crash_child() {
    let fd: OwnedFd = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
    let mut stream = UnixStream::from(fd);
    let mut input = Vec::new();
    stream.read_to_end(&mut input).unwrap();
    let input: String = String::from_utf8(input).unwrap();
    let mut args = input.lines();
    let root = PathBuf::from(args.next().unwrap());
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("h3-install-cas-")
    );
    assert_eq!(
        root.parent().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    let when = args.next().unwrap();
    let owner = Owner(args.next().unwrap().into());
    let a = Authority(root.join("external-authority.db"));
    let i = ObservedInstall::inspect(&root.join("install")).unwrap();
    let r = a.receipt(&i).unwrap();
    let grant = a.claim(Some(&r), Some(&i), &owner).unwrap();
    match when {
        "after-spend" => std::process::exit(73),
        "after-rename" => {
            let _ = a.apply(&grant, &i, || std::process::exit(74));
            panic!("crash never fired")
        }
        _ => panic!("unknown fixture checkpoint"),
    }
}
fn crash_and_reenter(when: &str, expected: i32) {
    let rig = Rig::new();
    let i = &rig.install;
    let a = &rig.auth;
    let r = a.receipt(i).unwrap();
    // Unrelated real SQLite business store and independent connection ACK an event after
    // the fixture worker dies. Recovery knows only the install filesystem and authority.
    let db = rig.root.join("business.db");
    let writer = Connection::open(&db).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE messages(id INTEGER PRIMARY KEY,body TEXT);").unwrap();
    let (mut send, recv) = UnixStream::pair().unwrap();
    let owner = "test-supervised-1";
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", HELPER, "--test-threads=1"])
        .stdin(Stdio::from(OwnedFd::from(recv)))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    write!(send, "{}\n{when}\n{owner}\n", rig.root.display()).unwrap();
    send.shutdown(std::net::Shutdown::Write).unwrap();
    let (dead, status) = Supervised {
        child,
        owner: Owner(owner.into()),
    }
    .reap();
    assert_eq!(status.code(), Some(expected));
    let on_disk = fs::read_link(i.root.join("current")).unwrap();
    assert_eq!(
        on_disk,
        if when == "after-spend" {
            Path::new("generations/a")
        } else {
            Path::new("generations/b")
        }
    );
    writer
        .execute("INSERT INTO messages VALUES (1,'ack-before-reentry')", [])
        .unwrap();
    let snap = || {
        [
            "business.db",
            "business.db-wal",
            "business.db-shm",
            "business.db-journal",
        ]
        .map(|f| fs::read(rig.root.join(f)).ok())
    };
    let before = snap();
    let next = Owner("test-supervised-2".into());
    assert!(matches!(
        a.claim(Some(&r), Some(i), &next),
        Err(Deny::Spent)
    ));
    let regained = a.recover(Some(&r), Some(i), &dead, &next).unwrap();
    assert!(matches!(
        a.recover(Some(&r), Some(i), &dead, &Owner("test-supervised-3".into())),
        Err(Deny::WrongOwner)
    ));
    let stale = Lease {
        key: r.key.clone(),
        install: i.id.clone(),
        owner: owner.into(),
        serial: 1,
    };
    assert!(matches!(a.apply(&stale, i, || {}), Err(Deny::WrongOwner)));
    let result = a.apply(&regained, i, || {}).unwrap();
    assert!(matches!(
        (when, result),
        ("after-spend", Effect::SelectTarget) | ("after-rename", Effect::AlreadySelected)
    ));
    assert!(matches!(
        a.apply(&regained, i, || {}),
        Ok(Effect::AlreadySelected)
    ));
    assert!(before == snap());
    assert_eq!(rig.count("consume"), 1);
    assert_eq!(rig.count("recover"), 1);
    assert_eq!(rig.count("apply"), 1);
    writer
        .execute("INSERT INTO messages VALUES (2,'ack-after-reentry')", [])
        .unwrap();
    let after = snap();
    assert!(matches!(
        a.apply(&regained, i, || {}),
        Ok(Effect::AlreadySelected)
    ));
    assert!(after == snap());
    let reader = Connection::open(&db).unwrap();
    let n: i64 = reader
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
}
#[test]
fn legacy_consume_process_exit_after_spend_before_first_file_change() {
    crash_and_reenter("after-spend", 73)
}
#[test]
fn legacy_consume_process_exit_after_rename_before_durable_finish() {
    crash_and_reenter("after-rename", 74)
}
