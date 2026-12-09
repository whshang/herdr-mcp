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
        self.apply_generations(
            l,
            i,
            Path::new("generations/a"),
            Path::new("generations/b"),
            after_rename,
        )
    }
    fn apply_generations(
        &self,
        l: &Lease,
        i: &ObservedInstall,
        source_target: &Path,
        target_target: &Path,
        after_rename: impl FnOnce(),
    ) -> C<Effect> {
        i.present()?;
        if l.install != i.id {
            return Err(Deny::WrongInstall);
        }
        self.txn(|t| {
            let phase: Option<String> = t
                .query_row(
                    "SELECT phase FROM active WHERE install=?1 AND job=?2 AND epoch=?3 AND pair=?4 AND owner=?5 AND serial=?6",
                    params![i.id, l.key.job, l.key.epoch, l.key.pair, l.owner, l.serial],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| Deny::Failure)?;
            let phase = phase.ok_or(Deny::WrongOwner)?;
            if !matches!(&phase[..], "spent" | "applied") {
                return Err(Deny::WrongOwner);
            }
            let ptr = i.root.join("current");
            let actual = fs::read_link(&ptr).map_err(|_| Deny::UnknownLayout)?;
            let result = if actual == target_target {
                Effect::AlreadySelected
            } else if actual == source_target && phase == "spent" {
                let next = i.root.join(format!(".next-{}", l.serial));
                symlink(target_target, &next).map_err(|_| Deny::Failure)?;
                fs::rename(next, &ptr).map_err(|_| Deny::Failure)?;
                after_rename();
                Effect::SelectTarget
            } else {
                return Err(Deny::UnknownLayout);
            };
            i.dir.sync_all().map_err(|_| Deny::Failure)?;
            if phase != "applied" {
                t.execute(
                    "UPDATE active SET phase='applied' WHERE install=?1",
                    [&i.id],
                )
                .map_err(|_| Deny::Failure)?;
                t.execute(
                    "INSERT INTO audit(install,epoch,event) VALUES(?1,?2,'apply')",
                    params![i.id, l.key.epoch],
                )
                .map_err(|_| Deny::Failure)?;
            }
            Ok(result)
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

pub(super) mod joined {
    use super::*;
    use crate::updater::{
        edge_cas::{EdgeCasClient, EdgeCasRequest},
        legacy_pair::{
            ActiveAttempt, Envelope, LiveAttempt, OnDisk, Refusal, VerifiedProofSummary,
            verified_target_manifest_after_sigstore_for_test, verify_after_sigstore_for_test,
            verify_claimed,
        },
        legacy_worker::{self, Choice, LayoutTransaction, ProofSource},
        sha256_bytes,
    };
    use crate::updater_store::UpdateStore;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::process::ExitCode;
    use std::rc::Rc;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };
    use url::Url;

    const SOURCE_BYTES: &[u8] = b"isolated-stock-1.4.1-artifact";
    const TARGET_BYTES: &[u8] = b"isolated-bridge-1.5.0-artifact";
    const PLATFORM: &str = "aarch64-apple-darwin";
    const STOCK_COMMIT: &str = "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03";

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorkerCase {
        VerifiedBridge,
        MissingAttestation,
        ConflictingQualification,
        ProvenNotChosen,
        UncertainCommit,
        UnclaimedJob,
    }

    struct EnvGuard(Vec<(&'static str, Option<OsString>)>);
    impl EnvGuard {
        fn set(pairs: &[(&'static str, &std::ffi::OsStr)]) -> Self {
            let saved = pairs
                .iter()
                .map(|(key, val)| {
                    let prev = std::env::var_os(key);
                    unsafe { std::env::set_var(key, val) };
                    (*key, prev)
                })
                .collect();
            Self(saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, prev) in self.0.drain(..).rev() {
                unsafe {
                    match prev {
                        Some(val) => std::env::set_var(key, val),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    struct JoinedRig {
        root: PathBuf,
        config: PathBuf,
        plist: PathBuf,
        plist_bytes: Vec<u8>,
        gen_a: String,
        gen_b: String,
        job_id: String,
        auth: Authority,
        install: ObservedInstall,
        writer: crate::state_store::StateStore,
        _env: EnvGuard,
    }
    impl Drop for JoinedRig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn test_manifest(version: &str, commit: &str, bytes: &[u8]) -> Value {
        let c = crate::contract::identity().unwrap();
        let tag = format!("v{version}");
        let name = format!("herdr-mcp-{version}-{PLATFORM}");
        json!({
            "schema_version": crate::release_trust::MANIFEST_SCHEMA_VERSION,
            "product": "herdr-mcp",
            "state_schema": crate::state_store::SCHEMA_VERSION,
            "version": version,
            "tag": tag,
            "release_identity": {
                "tag": tag,
                "source_commit": commit,
                "source_ref": format!("refs/tags/{tag}"),
            },
            "repository_identity": {
                "repository": crate::release_trust::RELEASE_REPOSITORY,
                "repository_id": crate::release_trust::RELEASE_REPOSITORY_ID,
            },
            "provenance": {
                "predicate_type": crate::release_trust::SLSA_PROVENANCE_V1,
                "attestation": crate::release_trust::GITHUB_ARTIFACT_ATTESTATION,
                "bundle_media_type": crate::release_trust::SIGSTORE_BUNDLE_V03,
                "workflow": crate::release_trust::RELEASE_WORKFLOW,
                "workflow_name": crate::release_trust::RELEASE_WORKFLOW_NAME,
                "issuer": crate::release_trust::RELEASE_ISSUER,
                "runner_environment": crate::release_trust::RELEASE_RUNNER_ENVIRONMENT,
            },
            "contract": { "epoch": c.epoch, "hash": c.hash, "tool_count": c.tool_count },
            "assets": [{
                "name": name,
                "target": PLATFORM,
                "size": bytes.len(),
                "sha256": sha256_bytes(bytes),
                "url": format!(
                    "https://github.com/{}/releases/download/{tag}/{name}",
                    crate::release_trust::RELEASE_REPOSITORY
                ),
            }]
        })
    }

    fn ledger_snapshot(config: &Path) -> [Option<Vec<u8>>; 4] {
        [
            "state.db",
            "state.db-wal",
            "state.db-shm",
            "state.db-journal",
        ]
        .map(|name| fs::read(config.join(name)).ok())
    }

    fn ack_count(config: &Path, marker: &str) -> i64 {
        let conn = Connection::open_with_flags(
            config.join("state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT count(*) FROM service_events WHERE action='joined_bridge_ack' AND outcome=?1",
            [marker],
            |r| r.get(0),
        )
        .unwrap()
    }

    impl JoinedRig {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "h3-worker-joined-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let home = root.join("home");
            let config = root.join("config");
            fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
            fs::create_dir_all(&config).unwrap();
            let instance = "joined-test";
            let gen_a = format!("rust-{}", &sha256_bytes(SOURCE_BYTES)[..16]);
            let gen_b = format!("rust-{}", &sha256_bytes(TARGET_BYTES)[..16]);
            let gen_a_bin = config
                .join("runtime/generations")
                .join(&gen_a)
                .join("herdr-mcp");
            let gen_b_bin = config
                .join("runtime/generations")
                .join(&gen_b)
                .join("herdr-mcp");
            fs::create_dir_all(gen_a_bin.parent().unwrap()).unwrap();
            fs::create_dir_all(gen_b_bin.parent().unwrap()).unwrap();
            fs::write(&gen_a_bin, SOURCE_BYTES).unwrap();
            fs::write(&gen_b_bin, TARGET_BYTES).unwrap();
            fs::set_permissions(&gen_a_bin, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&gen_b_bin, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(
                Path::new("generations").join(&gen_a),
                config.join("runtime/current"),
            )
            .unwrap();

            // Authentic markerless v1.4.1 SplitCandidateV1 LaunchAgent plist.
            let label = crate::instance::InstanceId::parse(instance)
                .unwrap()
                .service_label();
            let plist = home
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist"));
            let current_bin = config.join("runtime/current/herdr-mcp");
            let plist_xml = format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                    "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                    "<plist version=\"1.0\"><dict>\n",
                    "<key>Label</key><string>{}</string>\n",
                    "<key>ProgramArguments</key><array><string>{}</string><string>candidate</string><string>--port</string><string>45871</string></array>\n",
                    "<key>EnvironmentVariables</key><dict>\n",
                    "<key>HERDR_MCP_SERVICE_IMPL</key><string>rust-v1</string>\n",
                    "<key>HERDR_MCP_RUNTIME_GENERATION</key><string>{}</string>\n",
                    "<key>HERDR_MCP_CONFIG_DIR</key><string>{}</string>\n",
                    "<key>HERDR_MCP_STATE_DIR</key><string>{}</string>\n",
                    "<key>HERDR_MCP_TCC_BROKER</key><string>1</string>\n",
                    "</dict>\n",
                    "</dict></plist>\n"
                ),
                label,
                current_bin.display(),
                gen_a,
                config.display(),
                config.display()
            );
            let plist_bytes = plist_xml.into_bytes();
            fs::write(&plist, &plist_bytes).unwrap();
            let parsed_instance = crate::instance::InstanceId::parse(instance).unwrap();
            assert_eq!(
                crate::service_manager::inspect_service_artifacts(&home, &config, &parsed_instance)
                    .service_layout,
                Some(crate::service_manager::ServiceLayout::SplitCandidateV1)
            );

            // Independent real SQLite/WAL business DB writer open across the worker route.
            let writer = crate::state_store::StateStore::open_in_dir(&config, "state").unwrap();
            writer
                .record_service_event("joined_bridge_ack", "pre-worker", None, 100, Some("v141"))
                .unwrap();

            let target_sha = sha256_bytes(TARGET_BYTES);
            let job_id = format!("upd-1000-100-{}", &target_sha[..8]);
            let staged_bin = config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate");
            fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
            fs::write(&staged_bin, TARGET_BYTES).unwrap();
            fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o700)).unwrap();

            let env_guard = EnvGuard::set(&[
                ("HOME", home.as_os_str()),
                ("HERDR_MCP_CONFIG_DIR", config.as_os_str()),
                ("HERDR_MCP_INSTANCE", std::ffi::OsStr::new(instance)),
                ("HERDR_MCP_STATE_DIR", config.as_os_str()),
                ("HERDR_MCP_DEV_STATE_DIR", root.join("dev").as_os_str()),
                ("HERDR_SOCKET_PATH", root.join("herdr.sock").as_os_str()),
            ]);
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let schema = crate::state_store::SCHEMA_VERSION;
            UpdateStore::open(&paths)
                .unwrap()
                .create_update_job(&crate::updater_store::UpdateJobRecord {
                    job_id: job_id.clone(),
                    version: "1.5.0".into(),
                    target: PLATFORM.into(),
                    asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                    sha256: target_sha,
                    binary_path: staged_bin.to_string_lossy().into_owned(),
                    state_schema_source: schema,
                    state_schema_target: schema,
                    state: "queued".into(),
                    detail: Some("verified candidate staged".into()),
                    worker_pid: None,
                    created_at: 1000,
                    updated_at: 1000,
                })
                .unwrap();

            let install = ObservedInstall::inspect(&config.join("runtime")).unwrap();
            let auth = Authority(root.join("external-authority.db"));
            let c = Connection::open(&auth.0).unwrap();
            c.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                 CREATE TABLE active(install TEXT PRIMARY KEY,job TEXT NOT NULL,epoch INTEGER NOT NULL,pair TEXT NOT NULL,phase TEXT NOT NULL,owner TEXT,serial INTEGER NOT NULL);
                 CREATE TABLE audit(install TEXT,epoch INTEGER,event TEXT);
                 CREATE UNIQUE INDEX one_spend ON audit(install,epoch) WHERE event='consume';",
            )
            .unwrap();
            c.execute(
                "INSERT INTO active VALUES(?1,?2,12,?3,'issued',NULL,0)",
                params![install.id, job_id, "bridge-pair"],
            )
            .unwrap();

            Self {
                root,
                config,
                plist,
                plist_bytes,
                gen_a,
                gen_b,
                job_id,
                auth,
                install,
                writer,
                _env: env_guard,
            }
        }

        fn count_audit(&self, event: &str) -> i64 {
            self.auth
                .connection()
                .unwrap()
                .query_row("SELECT count(*) FROM audit WHERE event=?1", [event], |r| {
                    r.get(0)
                })
                .unwrap()
        }
    }

    fn snapshot_dir_tree(root: &Path) -> Vec<(String, bool, Option<Vec<u8>>)> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, bool, Option<Vec<u8>>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.push((rel, true, None));
                    walk(base, &path, out);
                } else {
                    out.push((rel, false, Some(fs::read(&path).unwrap())));
                }
            }
        }
        let mut out = Vec::new();
        if root.exists() {
            walk(root, root, &mut out);
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn capture_stdout<T>(run: impl FnOnce() -> T) -> (T, String) {
        let _ = std::io::stdout().flush();
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let saved_stdout = unsafe { libc::dup(1) };
        assert!(saved_stdout >= 0);
        assert_eq!(unsafe { libc::dup2(fds[1], 1) }, 1);
        unsafe { libc::close(fds[1]) };
        let read_file = unsafe { File::from_raw_fd(fds[0]) };
        let reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let mut reader = read_file;
            let _ = std::io::Read::read_to_string(&mut reader, &mut buf);
            buf
        });
        struct RestoreStdout(i32);
        impl Drop for RestoreStdout {
            fn drop(&mut self) {
                let _ = std::io::stdout().flush();
                unsafe {
                    libc::dup2(self.0, 1);
                    libc::close(self.0);
                }
            }
        }
        let _restore = RestoreStdout(saved_stdout);
        let result = run();
        drop(_restore);
        let captured = reader.join().unwrap();
        (result, captured)
    }

    fn parse_bridge_json(stdout: &str) -> Value {
        let mut search_from = 0;
        while let Some(offset) = stdout[search_from..].find('{') {
            let start = search_from + offset;
            let mut stream =
                serde_json::Deserializer::from_str(&stdout[start..]).into_iter::<Value>();
            if let Some(Ok(val)) = stream.next()
                && val.get("state").and_then(Value::as_str)
                    == Some("program_chosen_pending_new_owner")
            {
                return val;
            }
            search_from = start + 1;
        }
        panic!("expected bridge JSON output in stdout, got: {stdout:?}");
    }

    struct LabProofSource {
        case: WorkerCase,
        claimed_job_id: String,
        config: PathBuf,
        instance: String,
        gen_a: String,
        gen_b: String,
        auth: Authority,
        install: ObservedInstall,
        restored: Rc<AtomicBool>,
        source_manifest: Vec<u8>,
        target_manifest: Vec<u8>,
        qualification: Vec<u8>,
    }

    impl LabProofSource {
        fn new(rig: &JoinedRig, case: WorkerCase, restored: Rc<AtomicBool>) -> Self {
            let s = test_manifest("1.4.1", STOCK_COMMIT, SOURCE_BYTES);
            let mut t = test_manifest("1.5.0", &"b".repeat(40), TARGET_BYTES);
            let mut q = json!({
                "profile": "stock-1.4.1-split-v1",
                "platform": PLATFORM,
                "source_sha256": sha256_bytes(SOURCE_BYTES),
                "target_sha256": sha256_bytes(TARGET_BYTES),
                "state_schema": crate::state_store::SCHEMA_VERSION,
                "control_hash": crate::contract::identity().unwrap().hash,
                "data": "bidirectional-same-store-no-rewind",
                "auth": "existing-broker-identity-no-prompt",
                "layout": "split-candidate-no-host-migration",
                "link": "preserve-existing-owner-and-credentials"
            });
            if case == WorkerCase::ConflictingQualification {
                q["auth"] = json!("prompt-required");
            }
            let q_bytes = serde_json::to_vec(&q).unwrap();
            t["legacy_compatible_pairs"] = json!([{
                "platform": PLATFORM,
                "source_commit": STOCK_COMMIT,
                "source_sha256": sha256_bytes(SOURCE_BYTES),
                "target_sha256": sha256_bytes(TARGET_BYTES),
                "qualification_sha256": sha256_bytes(&q_bytes)
            }]);
            let qualifier = sha256_bytes(&q_bytes);
            rig.auth
                .connection()
                .unwrap()
                .execute(
                    "UPDATE active SET pair=?1 WHERE install=?2",
                    params![qualifier, rig.install.id],
                )
                .unwrap();
            let claimed_job_id = if case == WorkerCase::UnclaimedJob {
                "upd-other-job-00000000".to_owned()
            } else {
                rig.job_id.clone()
            };
            Self {
                case,
                claimed_job_id,
                config: rig.config.clone(),
                instance: "joined-test".to_owned(),
                gen_a: rig.gen_a.clone(),
                gen_b: rig.gen_b.clone(),
                auth: Authority(rig.auth.0.clone()),
                install: ObservedInstall::inspect(&rig.config.join("runtime")).unwrap(),
                restored,
                source_manifest: serde_json::to_vec(&s).unwrap(),
                target_manifest: serde_json::to_vec(&t).unwrap(),
                qualification: q_bytes,
            }
        }
    }

    struct LabTx {
        case: WorkerCase,
        auth: Authority,
        lease: Lease,
        install: ObservedInstall,
        source_target: PathBuf,
        target_target: PathBuf,
        restored: Rc<AtomicBool>,
    }

    impl LayoutTransaction for LabTx {
        fn choose(&self) -> Result<Choice, String> {
            match self.case {
                WorkerCase::VerifiedBridge => {
                    self.auth
                        .apply_generations(
                            &self.lease,
                            &self.install,
                            &self.source_target,
                            &self.target_target,
                            || {},
                        )
                        .map_err(|e| format!("{e:?}"))?;
                    Ok(Choice::DurablePendingOwner)
                }
                WorkerCase::ProvenNotChosen => Ok(Choice::ProvenNotChosen),
                WorkerCase::UncertainCommit => Err("indeterminate_commit_state".to_owned()),
                _ => unreachable!("non-executable case should fail in verify"),
            }
        }
        fn restore_program_selection(&self) -> Result<(), String> {
            let tmp = self.install.root.join(".restore-current");
            let _ = fs::remove_file(&tmp);
            symlink(&self.source_target, &tmp).map_err(|e| e.to_string())?;
            fs::rename(&tmp, self.install.root.join("current")).map_err(|e| e.to_string())?;
            self.install.dir.sync_all().map_err(|e| e.to_string())?;
            self.restored.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    impl ProofSource for LabProofSource {
        fn claimed_job(&self) -> &str {
            &self.claimed_job_id
        }
        fn verify(
            &self,
            paths: &crate::paths::RuntimePaths,
            job: &crate::updater_store::UpdateJobRecord,
        ) -> Result<VerifiedProofSummary, Refusal> {
            let cfg_file = File::open(&paths.config_dir).map_err(|_| Refusal::LocalIdentity)?;
            let store_file = File::open(paths.config_dir.join("state.db"))
                .map_err(|_| Refusal::LocalIdentity)?;
            let installed_path = paths
                .config_dir
                .join("runtime/generations")
                .join(&self.gen_a)
                .join("herdr-mcp");
            let installed_file = File::open(&installed_path).map_err(|_| Refusal::LocalIdentity)?;
            let staged_file = File::open(&job.binary_path).map_err(|_| Refusal::LocalIdentity)?;
            let live = LiveAttempt::for_test(
                job.job_id.clone(),
                self.instance.clone(),
                paths.config_dir.clone(),
                &cfg_file,
                &store_file,
                802,
                sha256_bytes(SOURCE_BYTES),
                File::open(&installed_path).map_err(|_| Refusal::LocalIdentity)?,
                923,
                sha256_bytes(TARGET_BYTES),
                File::open(&job.binary_path).map_err(|_| Refusal::LocalIdentity)?,
                crate::service_manager::ServiceLayout::SplitCandidateV1,
                self.gen_a.clone(),
                12,
            )?;
            let active = ActiveAttempt::for_test(job.job_id.clone(), &cfg_file, 12)?;
            let disk = OnDisk {
                instance: &self.instance,
                config_path: &paths.config_dir,
                config: &cfg_file,
                business_store: &store_file,
                installed: &installed_file,
                staged: &staged_file,
                layout: crate::service_manager::ServiceLayout::SplitCandidateV1,
                generation: &self.gen_a,
            };
            let verified = match self.case {
                WorkerCase::MissingAttestation => {
                    let unrelated = include_bytes!("../../testdata/github-attestation-alpha3.json");
                    verify_claimed(
                        Envelope {
                            bytes: &self.source_manifest,
                            manifest_attestation: b"",
                            binary_attestation: unrelated,
                        },
                        Envelope {
                            bytes: &self.target_manifest,
                            manifest_attestation: unrelated,
                            binary_attestation: unrelated,
                        },
                        &self.qualification,
                        Some(&live),
                        Some(&active),
                        &disk,
                        job,
                    )
                }
                _ => verify_after_sigstore_for_test(
                    &self.source_manifest,
                    &self.target_manifest,
                    &self.qualification,
                    Some(&live),
                    Some(&active),
                    &disk,
                    job,
                ),
            }?;
            Ok(verified.summary())
        }
        fn consume<'a>(
            &'a self,
            proof: &VerifiedProofSummary,
        ) -> Result<Box<dyn LayoutTransaction + 'a>, String> {
            assert_eq!(proof.qualifier_sha256(), sha256_bytes(&self.qualification));
            let receipt = self
                .auth
                .receipt(&self.install)
                .map_err(|e| format!("{e:?}"))?;
            assert_eq!(proof.job_id(), receipt.key.job);
            assert_eq!(proof.epoch() as i64, receipt.key.epoch);
            assert_eq!(proof.qualifier_sha256(), receipt.key.pair);
            let owner = Owner(format!("worker-{}", proof.job_id()));
            let lease = self
                .auth
                .claim(Some(&receipt), Some(&self.install), &owner)
                .map_err(|e| format!("{e:?}"))?;
            Ok(Box::new(LabTx {
                case: self.case,
                auth: Authority(self.auth.0.clone()),
                lease,
                install: ObservedInstall::inspect(&self.config.join("runtime"))
                    .map_err(|e| format!("{e:?}"))?,
                source_target: PathBuf::from("generations").join(&self.gen_a),
                target_target: PathBuf::from("generations").join(&self.gen_b),
                restored: Rc::clone(&self.restored),
            }))
        }
    }

    pub(crate) fn run_joined_public(case: WorkerCase) {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let restored = Rc::new(AtomicBool::new(false));
        let source = Rc::new(LabProofSource::new(&rig, case, Rc::clone(&restored)));
        let before_ledger = ledger_snapshot(&rig.config);
        let before_update = snapshot_dir_tree(&rig.config.join("update"));
        let (result, stdout) = capture_stdout(|| {
            legacy_worker::with_lab(source.clone(), || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
        assert!(before_ledger == ledger_snapshot(&rig.config));
        assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
        assert_eq!(ack_count(&rig.config, "pre-worker"), 1);

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let job_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(job_after.state, "queued");
        assert_eq!(job_after.worker_pid, None);

        match case {
            WorkerCase::VerifiedBridge => {
                assert_eq!(result.unwrap(), ExitCode::from(75));
                let parsed = parse_bridge_json(&stdout);
                assert_eq!(parsed["job"], rig.job_id);
                assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
                assert_eq!(parsed["business_admitted"], false);
                assert_eq!(
                    fs::read_link(rig.config.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&rig.gen_b)
                );
                assert_eq!(rig.count_audit("consume"), 1);
                assert_eq!(rig.count_audit("apply"), 1);
                assert!(!restored.load(Ordering::SeqCst));

                // Independent open WAL writer ACKs after program selection while DB bytes
                // were untouched by the worker; both pre- and post-worker ACKs are readable.
                rig.writer
                    .record_service_event(
                        "joined_bridge_ack",
                        "post-choice",
                        None,
                        200,
                        Some("v141"),
                    )
                    .unwrap();
                assert_eq!(ack_count(&rig.config, "pre-worker"), 1);
                assert_eq!(ack_count(&rig.config, "post-choice"), 1);

                // Replay of the exact same job is refused fail-closed (`local_identity` because
                // `runtime/current` already switched, and CAS `claim` rejects `Spent`) with no mutation.
                let replay_ledger = ledger_snapshot(&rig.config);
                let replay = legacy_worker::with_lab(source, || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                });
                assert_eq!(replay.unwrap_err(), "legacy_bridge_refused:local_identity");
                let receipt = rig.auth.receipt(&rig.install).unwrap();
                assert!(matches!(
                    rig.auth
                        .claim(Some(&receipt), Some(&rig.install), &Owner("replay".into())),
                    Err(Deny::Spent)
                ));
                assert!(replay_ledger == ledger_snapshot(&rig.config));
                assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
                assert_eq!(rig.count_audit("consume"), 1);
            }
            WorkerCase::MissingAttestation => {
                assert_eq!(result.unwrap_err(), "legacy_bridge_refused:release_trust");
                assert_eq!(rig.count_audit("consume"), 0);
                assert_eq!(
                    fs::read_link(rig.config.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&rig.gen_a)
                );
            }
            WorkerCase::ConflictingQualification => {
                assert_eq!(result.unwrap_err(), "legacy_bridge_refused:qualification");
                assert_eq!(rig.count_audit("consume"), 0);
                assert_eq!(
                    fs::read_link(rig.config.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&rig.gen_a)
                );
            }
            WorkerCase::ProvenNotChosen => {
                assert_eq!(
                    result.unwrap_err(),
                    "legacy_bridge_refused:not_chosen_program_restored"
                );
                assert!(restored.load(Ordering::SeqCst));
                assert_eq!(
                    fs::read_link(rig.config.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&rig.gen_a)
                );
            }
            WorkerCase::UncertainCommit => {
                let err = result.unwrap_err();
                assert!(
                    err.starts_with("legacy_bridge_refused:uncertain_commit:"),
                    "{err}"
                );
                assert!(!restored.load(Ordering::SeqCst));
            }
            WorkerCase::UnclaimedJob => {
                assert_eq!(
                    result.unwrap_err(),
                    "legacy_worker_unqualified_before_activation"
                );
                assert_eq!(rig.count_audit("consume"), 0);
                assert_eq!(
                    fs::read_link(rig.config.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&rig.gen_a)
                );
            }
        }
    }

    #[test]
    fn legacy_worker_public_entry_bridge_verified_chooses_program_only_and_rejects_replay() {
        run_joined_public(WorkerCase::VerifiedBridge);
    }

    #[test]
    fn legacy_worker_public_entry_bridge_refuses_unproven_conflicting_and_non_chosen_without_data_mutation()
     {
        for case in [
            WorkerCase::MissingAttestation,
            WorkerCase::ConflictingQualification,
            WorkerCase::ProvenNotChosen,
            WorkerCase::UncertainCommit,
            WorkerCase::UnclaimedJob,
        ] {
            run_joined_public(case);
        }
    }

    struct FakeEdgeServerState {
        records: HashMap<String, (String, u64, String, bool, u64)>,
        consume_calls: usize,
        complete_calls: usize,
        mismatch_complete_echo: bool,
    }

    fn spawn_fake_edge_cas_server(
        state: Arc<Mutex<FakeEdgeServerState>>,
        workstation_id: &'static str,
        bearer_secret: &'static str,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                let mut auth_header = String::new();
                let mut ws_header = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    } else if let Some((_, v)) = line.split_once(':') {
                        if lower.starts_with("authorization:") {
                            auth_header = v.trim().to_owned();
                        } else if lower.starts_with("x-herdr-workstation:") {
                            ws_header = v.trim().to_owned();
                        }
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    std::io::Read::read_exact(&mut reader, &mut body_buf).unwrap();
                }
                let req: Value = serde_json::from_slice(&body_buf).unwrap();
                let (status, payload) = {
                    let mut guard = state.lock().unwrap();
                    if auth_header != format!("Bearer {bearer_secret}")
                        || ws_header != workstation_id
                    {
                        (401, json!({"ok": false, "code": "link_auth_failed"}))
                    } else if !request_line.starts_with("POST /devices/upgrade-bridge/consume ") {
                        (404, json!({"ok": false, "code": "not_found"}))
                    } else {
                        let attempt_id = req["attempt_id"].as_str().unwrap().to_owned();
                        let instance = req["instance"].as_str().unwrap().to_owned();
                        let epoch = req["epoch"].as_u64().unwrap();
                        let pair_digest = req["pair_digest"].as_str().unwrap().to_owned();
                        let phase = req["phase"].as_str().unwrap_or("consume");
                        if phase == "consume" {
                            guard.consume_calls += 1;
                            if let Some(existing) = guard.records.get(&instance).cloned() {
                                if epoch > existing.1 {
                                    let serial = existing.4 + 1;
                                    guard.records.insert(
                                        instance.clone(),
                                        (
                                            attempt_id.clone(),
                                            epoch,
                                            pair_digest.clone(),
                                            false,
                                            serial,
                                        ),
                                    );
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "outcome": "granted",
                                            "idempotent_replay": false,
                                            "serial": serial,
                                            "attempt_id": attempt_id,
                                            "instance": instance,
                                            "epoch": epoch,
                                            "pair_digest": pair_digest,
                                        }),
                                    )
                                } else if epoch < existing.1 {
                                    (
                                        409,
                                        json!({
                                            "ok": false,
                                            "outcome": "stale",
                                            "code": "upgrade_bridge_stale",
                                            "current_epoch": existing.1,
                                            "instance": instance,
                                        }),
                                    )
                                } else if !existing.3
                                    && existing.0 == attempt_id
                                    && existing.2 == pair_digest
                                {
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "outcome": "granted",
                                            "idempotent_replay": true,
                                            "serial": existing.4,
                                            "attempt_id": attempt_id,
                                            "instance": instance,
                                            "epoch": epoch,
                                            "pair_digest": pair_digest,
                                        }),
                                    )
                                } else {
                                    (
                                        409,
                                        json!({
                                            "ok": false,
                                            "outcome": "spent",
                                            "code": "upgrade_bridge_spent",
                                            "serial": existing.4,
                                            "attempt_id": existing.0,
                                            "instance": instance,
                                            "epoch": existing.1,
                                        }),
                                    )
                                }
                            } else {
                                guard.records.insert(
                                    instance.clone(),
                                    (attempt_id.clone(), epoch, pair_digest.clone(), false, 1),
                                );
                                (
                                    200,
                                    json!({
                                        "ok": true,
                                        "outcome": "granted",
                                        "idempotent_replay": false,
                                        "serial": 1,
                                        "attempt_id": attempt_id,
                                        "instance": instance,
                                        "epoch": epoch,
                                        "pair_digest": pair_digest,
                                    }),
                                )
                            }
                        } else {
                            guard.complete_calls += 1;
                            let existing = guard.records.get(&instance).cloned().unwrap();
                            guard.records.insert(
                                instance.clone(),
                                (existing.0, existing.1, existing.2, true, existing.4),
                            );
                            // Echo the attempt identity, or a mismatched one to exercise the
                            // client-side identity validation of the completion phase.
                            let echoed_attempt = if guard.mismatch_complete_echo {
                                "upd-mismatched-echo".to_owned()
                            } else {
                                attempt_id.clone()
                            };
                            (
                                200,
                                json!({
                                    "ok": true,
                                    "outcome": "spent",
                                    "idempotent_replay": false,
                                    "serial": existing.4,
                                    "attempt_id": echoed_attempt,
                                    "instance": instance,
                                    "epoch": epoch,
                                    "pair_digest": pair_digest,
                                }),
                            )
                        }
                    }
                };
                let body = serde_json::to_vec(&payload).unwrap();
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{addr}")
    }

    struct EdgeProofSource {
        job_id: String,
        instance: String,
        gen_a: String,
        gen_b: String,
        config: PathBuf,
        source_manifest: Vec<u8>,
        target_manifest: Vec<u8>,
        qualification: Vec<u8>,
        cas_client: EdgeCasClient,
        crash_before_choose: AtomicBool,
    }

    impl EdgeProofSource {
        fn new(rig: &JoinedRig, cas_client: EdgeCasClient, crash_before_choose: bool) -> Self {
            let s = test_manifest("1.4.1", STOCK_COMMIT, SOURCE_BYTES);
            let mut t = test_manifest("1.5.0", &"b".repeat(40), TARGET_BYTES);
            let q = json!({
                "profile": "stock-1.4.1-split-v1",
                "platform": PLATFORM,
                "source_sha256": sha256_bytes(SOURCE_BYTES),
                "target_sha256": sha256_bytes(TARGET_BYTES),
                "state_schema": crate::state_store::SCHEMA_VERSION,
                "control_hash": crate::contract::identity().unwrap().hash,
                "data": "bidirectional-same-store-no-rewind",
                "auth": "existing-broker-identity-no-prompt",
                "layout": "split-candidate-no-host-migration",
                "link": "preserve-existing-owner-and-credentials"
            });
            let q_bytes = serde_json::to_vec(&q).unwrap();
            t["legacy_compatible_pairs"] = json!([{
                "platform": PLATFORM,
                "source_commit": STOCK_COMMIT,
                "source_sha256": sha256_bytes(SOURCE_BYTES),
                "target_sha256": sha256_bytes(TARGET_BYTES),
                "qualification_sha256": sha256_bytes(&q_bytes)
            }]);
            Self {
                job_id: rig.job_id.clone(),
                instance: "joined-test".to_owned(),
                gen_a: rig.gen_a.clone(),
                gen_b: rig.gen_b.clone(),
                config: rig.config.clone(),
                source_manifest: serde_json::to_vec(&s).unwrap(),
                target_manifest: serde_json::to_vec(&t).unwrap(),
                qualification: q_bytes,
                cas_client,
                crash_before_choose: AtomicBool::new(crash_before_choose),
            }
        }
    }

    struct EdgeTx<'a> {
        client: &'a EdgeCasClient,
        req: EdgeCasRequest,
        runtime_dir: PathBuf,
        target_target: PathBuf,
        crash_before_choose: bool,
    }

    impl<'a> LayoutTransaction for EdgeTx<'a> {
        fn choose(&self) -> Result<Choice, String> {
            if self.crash_before_choose {
                return Err("simulated_crash_between_consume_and_choose".to_owned());
            }
            let next = self.runtime_dir.join(".next-edge-cas");
            let _ = fs::remove_file(&next);
            symlink(&self.target_target, &next).map_err(|e| e.to_string())?;
            fs::rename(&next, self.runtime_dir.join("current")).map_err(|e| e.to_string())?;
            Ok(Choice::DurablePendingOwner)
        }
        fn complete(&self) -> Result<(), String> {
            self.client.complete(&self.req)
        }
        fn restore_program_selection(&self) -> Result<(), String> {
            Ok(())
        }
    }

    impl ProofSource for EdgeProofSource {
        fn claimed_job(&self) -> &str {
            &self.job_id
        }
        fn verify(
            &self,
            paths: &crate::paths::RuntimePaths,
            job: &crate::updater_store::UpdateJobRecord,
        ) -> Result<VerifiedProofSummary, Refusal> {
            let cfg_file = File::open(&paths.config_dir).map_err(|_| Refusal::LocalIdentity)?;
            let store_file = File::open(paths.config_dir.join("state.db"))
                .map_err(|_| Refusal::LocalIdentity)?;
            let installed_path = paths
                .config_dir
                .join("runtime/generations")
                .join(&self.gen_a)
                .join("herdr-mcp");
            let installed_file = File::open(&installed_path).map_err(|_| Refusal::LocalIdentity)?;
            let staged_file = File::open(&job.binary_path).map_err(|_| Refusal::LocalIdentity)?;
            let live = LiveAttempt::for_test(
                job.job_id.clone(),
                self.instance.clone(),
                paths.config_dir.clone(),
                &cfg_file,
                &store_file,
                802,
                sha256_bytes(SOURCE_BYTES),
                File::open(&installed_path).map_err(|_| Refusal::LocalIdentity)?,
                923,
                sha256_bytes(TARGET_BYTES),
                File::open(&job.binary_path).map_err(|_| Refusal::LocalIdentity)?,
                crate::service_manager::ServiceLayout::SplitCandidateV1,
                self.gen_a.clone(),
                12,
            )?;
            let active = ActiveAttempt::for_test(job.job_id.clone(), &cfg_file, 12)?;
            let disk = OnDisk {
                instance: &self.instance,
                config_path: &paths.config_dir,
                config: &cfg_file,
                business_store: &store_file,
                installed: &installed_file,
                staged: &staged_file,
                layout: crate::service_manager::ServiceLayout::SplitCandidateV1,
                generation: &self.gen_a,
            };
            let verified = verify_after_sigstore_for_test(
                &self.source_manifest,
                &self.target_manifest,
                &self.qualification,
                Some(&live),
                Some(&active),
                &disk,
                job,
            )?;
            Ok(verified.summary())
        }
        fn consume<'a>(
            &'a self,
            proof: &VerifiedProofSummary,
        ) -> Result<Box<dyn LayoutTransaction + 'a>, String> {
            let req = EdgeCasRequest {
                attempt_id: proof.job_id().to_owned(),
                instance: self.instance.clone(),
                epoch: proof.epoch(),
                pair_digest: proof.qualifier_sha256().to_owned(),
            };
            legacy_worker::evaluate_edge_cas_consume(&self.cas_client, &req)?;
            Ok(Box::new(EdgeTx {
                client: &self.cas_client,
                req,
                runtime_dir: self.config.join("runtime"),
                target_target: PathBuf::from("generations").join(&self.gen_b),
                crash_before_choose: self.crash_before_choose.load(Ordering::SeqCst),
            }))
        }
    }

    #[test]
    fn legacy_worker_loopback_edge_cas_succeeds_parses_output_and_refuses_replay_as_spent() {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let source = Rc::new(EdgeProofSource::new(&rig, client, false));
        let before_ledger = ledger_snapshot(&rig.config);
        let before_update = snapshot_dir_tree(&rig.config.join("update"));

        let (result, stdout) = capture_stdout(|| {
            legacy_worker::with_lab(source.clone(), || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(result.unwrap(), ExitCode::from(75));
        let parsed = parse_bridge_json(&stdout);
        assert_eq!(parsed["job"], rig.job_id);
        assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
        assert_eq!(parsed["business_admitted"], false);
        assert_eq!(parsed["edge_cas_completion"], "confirmed");
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert!(before_ledger == ledger_snapshot(&rig.config));
        assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.consume_calls, 1);
            assert_eq!(guard.complete_calls, 1);
        }

        // Restore current symlink back to source generation to prove Edge CAS itself rejects replay.
        let restore_tmp = rig.config.join("runtime/.restore-a");
        symlink(Path::new("generations").join(&rig.gen_a), &restore_tmp).unwrap();
        fs::rename(&restore_tmp, rig.config.join("runtime/current")).unwrap();
        let replay = legacy_worker::with_lab(source, || {
            crate::run_public_argv(
                ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                |_| Ok(()),
            )
        });
        assert_eq!(replay.unwrap_err(), "legacy_bridge_refused:consume:spent");
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_a)
        );
        assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
    }

    #[test]
    fn legacy_worker_edge_cas_crash_between_consume_and_choose_reenters_idempotently() {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let source = Rc::new(EdgeProofSource::new(&rig, client, true));
        let before_update = snapshot_dir_tree(&rig.config.join("update"));
        let before_ledger = ledger_snapshot(&rig.config);

        // Attempt 1: consumes on Edge, crashes before choose() flips runtime/current.
        let crashed = legacy_worker::with_lab(source.clone(), || {
            crate::run_public_argv(
                ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                |_| Ok(()),
            )
        });
        assert_eq!(
            crashed.unwrap_err(),
            "legacy_bridge_refused:uncertain_commit:simulated_crash_between_consume_and_choose"
        );
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_a)
        );
        assert_eq!(state.lock().unwrap().complete_calls, 0);

        // Attempt 2: re-enters with same job/epoch/pair; Edge grants idempotently (same serial=1),
        // choose() switches current to target, and Edge transitions to completed.
        source.crash_before_choose.store(false, Ordering::SeqCst);
        let (reentry, stdout) = capture_stdout(|| {
            legacy_worker::with_lab(source.clone(), || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(reentry.unwrap(), ExitCode::from(75));
        let parsed = parse_bridge_json(&stdout);
        assert_eq!(parsed["job"], rig.job_id);
        assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
        assert_eq!(parsed["business_admitted"], false);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert!(before_ledger == ledger_snapshot(&rig.config));
        assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.consume_calls, 2);
            assert_eq!(guard.complete_calls, 1);
            let rec = guard.records.get("joined-test").unwrap();
            assert!(rec.3);
            assert_eq!(rec.4, 1);
        }

        // Attempt 3: even if symlink is reverted, replay after completion gets spent.
        let restore_tmp = rig.config.join("runtime/.restore-a2");
        symlink(Path::new("generations").join(&rig.gen_a), &restore_tmp).unwrap();
        fs::rename(&restore_tmp, rig.config.join("runtime/current")).unwrap();
        let replay = legacy_worker::with_lab(source, || {
            crate::run_public_argv(
                ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                |_| Ok(()),
            )
        });
        assert_eq!(replay.unwrap_err(), "legacy_bridge_refused:consume:spent");
    }

    #[test]
    fn legacy_worker_complete_echo_mismatch_reports_unconfirmed_grant_closure() {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: true,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let source = Rc::new(EdgeProofSource::new(&rig, client, false));
        let before_update = snapshot_dir_tree(&rig.config.join("update"));

        let (result, stdout) = capture_stdout(|| {
            legacy_worker::with_lab(source, || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(result.unwrap(), ExitCode::from(75));
        let parsed = parse_bridge_json(&stdout);
        assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
        assert_eq!(parsed["business_admitted"], false);
        assert_eq!(parsed["edge_cas_completion"], "unconfirmed");
        // Program selection stays durable even though grant closure was never confirmed.
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
        assert_eq!(state.lock().unwrap().complete_calls, 1);
    }

    fn setup_probeable_candidate(rig: &JoinedRig, extra_script: &str) -> (String, String) {
        let c = crate::contract::identity().unwrap();
        let schema = crate::state_store::SCHEMA_VERSION;
        let payload = format!(
            "#!/bin/sh\n[ \"$1\" = version ] || exit 41\n{extra_script}printf '%s\\n' 'herdr-mcp 1.5.0' 'contract epoch {} / {} tools' 'contract hash {}' 'state schema {schema}'\n",
            c.epoch, c.tool_count, c.hash
        );
        let digest = sha256_bytes(payload.as_bytes());
        let job_id = format!("upd-1000-200-{}", &digest[..8]);
        let staged_bin = rig
            .config
            .join("update/jobs")
            .join(&job_id)
            .join("herdr-mcp-candidate");
        fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
        fs::write(&staged_bin, payload.as_bytes()).unwrap();
        fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let store = UpdateStore::open(&paths).unwrap();
        store
            .update_update_job(&rig.job_id, "failed", Some("replaced by test"), None, 1001)
            .unwrap();
        store
            .create_update_job(&crate::updater_store::UpdateJobRecord {
                job_id: job_id.clone(),
                version: "1.5.0".into(),
                target: PLATFORM.into(),
                asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                sha256: digest.clone(),
                binary_path: staged_bin.to_string_lossy().into_owned(),
                state_schema_source: schema,
                state_schema_target: schema,
                state: "queued".into(),
                detail: Some("verified candidate staged".into()),
                worker_pid: None,
                created_at: 1002,
                updated_at: 1002,
            })
            .unwrap();
        (job_id, digest)
    }

    fn build_target_manifest_bytes(target_sha: &str, legacy_pairs: Option<Value>) -> Vec<u8> {
        let c = crate::contract::identity().unwrap();
        let name = format!("herdr-mcp-1.5.0-{PLATFORM}");
        let mut manifest = json!({
            "schema_version": crate::release_trust::MANIFEST_SCHEMA_VERSION,
            "product": "herdr-mcp",
            "state_schema": crate::state_store::SCHEMA_VERSION,
            "version": "1.5.0",
            "tag": "v1.5.0",
            "release_identity": {
                "tag": "v1.5.0",
                "source_commit": "b".repeat(40),
                "source_ref": "refs/tags/v1.5.0"
            },
            "repository_identity": {
                "repository": crate::release_trust::RELEASE_REPOSITORY,
                "repository_id": crate::release_trust::RELEASE_REPOSITORY_ID
            },
            "provenance": {
                "predicate_type": crate::release_trust::SLSA_PROVENANCE_V1,
                "attestation": crate::release_trust::GITHUB_ARTIFACT_ATTESTATION,
                "bundle_media_type": crate::release_trust::SIGSTORE_BUNDLE_V03,
                "workflow": crate::release_trust::RELEASE_WORKFLOW,
                "workflow_name": crate::release_trust::RELEASE_WORKFLOW_NAME,
                "issuer": crate::release_trust::RELEASE_ISSUER,
                "runner_environment": crate::release_trust::RELEASE_RUNNER_ENVIRONMENT
            },
            "contract": { "epoch": c.epoch, "hash": c.hash, "tool_count": c.tool_count },
            "assets": [{
                "name": name,
                "target": PLATFORM,
                "size": 100,
                "sha256": target_sha,
                "url": format!("https://github.com/{}/releases/download/v1.5.0/{name}", crate::release_trust::RELEASE_REPOSITORY)
            }]
        });
        if let Some(pairs) = legacy_pairs {
            manifest["legacy_compatible_pairs"] = pairs;
        }
        serde_json::to_vec(&manifest).unwrap()
    }

    #[test]
    fn legacy_worker_no_declaration_split_job_keeps_baseline_generic_install_route() {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let (job_id, target_sha) = setup_probeable_candidate(&rig, "");
        let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
        let verified = verified_target_manifest_after_sigstore_for_test(
            &manifest_bytes,
            "v1.5.0",
            &target_sha,
        )
        .unwrap();
        crate::updater::stop_before_worker_install_for_test();
        let err = legacy_worker::with_verified_target_manifest(verified, || {
            crate::run_public_argv(
                ["update", "worker", "--job", &job_id].map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert_eq!(
            err,
            "stopped before selected worker install: GenericInstall { layout: Some(SplitCandidateV1) }"
        );
    }

    #[test]
    fn legacy_worker_declared_bridge_missing_proof_refused_independently_of_layout() {
        let _guard = crate::test_env::lock();
        for remove_plist in [false, true] {
            let rig = JoinedRig::new();
            if remove_plist {
                // Non-split / missing plist layout still takes bridge refusal when manifest declares it!
                fs::remove_file(&rig.plist).unwrap();
            }
            let (job_id, target_sha) = setup_probeable_candidate(&rig, "");
            let manifest_bytes = build_target_manifest_bytes(
                &target_sha,
                Some(json!([{
                    "platform": PLATFORM,
                    "source_commit": STOCK_COMMIT,
                    "source_sha256": sha256_bytes(SOURCE_BYTES),
                    "target_sha256": target_sha,
                    "qualification_sha256": sha256_bytes(b"q")
                }])),
            );
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let before_update = snapshot_dir_tree(&rig.config.join("update"));
            let err = legacy_worker::with_verified_target_manifest(verified, || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:unknown_owner");
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
        }
    }

    #[test]
    fn legacy_worker_locked_second_check_writes_terminal_failed_state_and_enforces_lease() {
        let _guard = crate::test_env::lock();
        // Case A: Held ServiceMutationLease blocks worker before activation and records failed job state.
        {
            let rig = JoinedRig::new();
            let (job_id, target_sha) = setup_probeable_candidate(&rig, "");
            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let _held_lease =
                crate::service_manager::ServiceMutationLease::acquire(&rig.config).unwrap();
            let err = legacy_worker::with_verified_target_manifest(verified, || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err.contains("another service mutation is in progress"),
                "{err}"
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
        }

        // Case B: Installed binary swapped between pre-check and locked second check to a declared
        // bridge binary -> caught under ServiceMutationLease and persisted as failed job state.
        {
            let rig = JoinedRig::new();
            let swapped_bytes = b"swapped-declared-source-binary";
            let installed_bin = rig
                .config
                .join("runtime/generations")
                .join(&rig.gen_a)
                .join("herdr-mcp");
            let swap_script = format!(
                "printf '%s' 'swapped-declared-source-binary' > '{}'\n",
                installed_bin.display()
            );
            let (job_id, target_sha) = setup_probeable_candidate(&rig, &swap_script);
            let manifest_bytes = build_target_manifest_bytes(
                &target_sha,
                Some(json!([{
                    "platform": PLATFORM,
                    "source_commit": STOCK_COMMIT,
                    "source_sha256": sha256_bytes(swapped_bytes),
                    "target_sha256": target_sha,
                    "qualification_sha256": sha256_bytes(b"q")
                }])),
            );
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let err = legacy_worker::with_verified_target_manifest(verified, || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:declaration_changed_under_lock");
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
        }
    }
}
