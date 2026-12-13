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
        legacy_worker::{
            self, BridgeLaunchdJobState, BridgeLaunchdOps, BridgeOwnerTestHook, BridgeTxPhase,
            Choice, LayoutTransaction, ProofSource, install_bridge_launchd_test_hook,
            install_bridge_owner_test_hook, is_launchd_bootout_not_found_detail,
            is_launchd_print_not_found_detail, parse_launchd_print_job_state,
            read_existing_bridge_journal, takeover_bridge_owner_before_business,
        },
        sha256_bytes,
    };
    use crate::updater_store::UpdateStore;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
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
                        "1.5.0",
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
                    "1.5.0",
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
        let (result, stdout) = crate::updater::capture_json_output_for_test(|| {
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
        fail_complete: bool,
    }

    type OnConsumeCallback = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

    fn spawn_fake_edge_cas_server(
        state: Arc<Mutex<FakeEdgeServerState>>,
        workstation_id: &'static str,
        bearer_secret: &'static str,
    ) -> String {
        spawn_fake_edge_cas_server_with_on_consume(state, workstation_id, bearer_secret, None)
    }

    fn spawn_fake_edge_cas_server_with_on_consume(
        state: Arc<Mutex<FakeEdgeServerState>>,
        workstation_id: &'static str,
        bearer_secret: &'static str,
        on_consume: Option<OnConsumeCallback>,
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
                            if guard.fail_complete {
                                (
                                    503,
                                    json!({
                                        "ok": false,
                                        "code": "edge_unavailable_for_test",
                                    }),
                                )
                            } else {
                                let existing = guard.records.get(&instance).cloned().unwrap();
                                if epoch == existing.1
                                    && existing.0 == attempt_id
                                    && existing.2 == pair_digest
                                {
                                    let replay = existing.3;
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
                                            "idempotent_replay": replay,
                                            "serial": existing.4,
                                            "attempt_id": echoed_attempt,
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
                                            "instance": instance,
                                            "epoch": existing.1,
                                        }),
                                    )
                                }
                            }
                        }
                    }
                };
                if status == 200
                    && req["phase"].as_str().unwrap_or("consume") == "consume"
                    && let Some(hook) = &on_consume
                    && let Some(cb) = hook.lock().unwrap().as_mut()
                {
                    cb();
                }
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
        serial: u64,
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
            self.client.complete(&self.req, self.serial)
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
                "1.5.0",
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
            let (serial, _) = legacy_worker::evaluate_edge_cas_consume(&self.cas_client, &req)?;
            Ok(Box::new(EdgeTx {
                client: &self.cas_client,
                req,
                serial,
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
            fail_complete: false,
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

        let (result, stdout) = crate::updater::capture_json_output_for_test(|| {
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
            fail_complete: false,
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
        let (reentry, stdout) = crate::updater::capture_json_output_for_test(|| {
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
            fail_complete: false,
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

        let (result, stdout) = crate::updater::capture_json_output_for_test(|| {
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
        let err = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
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
    fn legacy_worker_stock_1_4_1_no_declaration_split_job_fails_closed_with_stepping_stone_next_action()
     {
        struct StopInstallGuard;
        impl Drop for StopInstallGuard {
            fn drop(&mut self) {
                let _ = crate::updater::clear_stop_before_worker_install_for_test();
            }
        }

        const STEPPING_STONE_NEXT_ACTION: &str = "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.5.2/runtime-manifest.json";
        let _guard = crate::test_env::lock();

        // Subcase A: pre-lease check blocks stock v1.4.1 SplitCandidateV1 when verified manifest omits legacy_compatible_pairs.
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
            let before_plist = fs::read(&rig.plist).unwrap();
            let before_link = fs::read_link(rig.config.join("runtime/current")).unwrap();

            crate::updater::stop_before_worker_install_for_test();
            let _stop_guard = StopInstallGuard;
            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(SOURCE_BYTES),
                || {
                    legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                },
            )
            .unwrap_err();

            assert!(
                err.contains("legacy_worker_unqualified_before_activation"),
                "expected fail-closed unqualified error, got: {err}"
            );
            assert!(
                err.contains(STEPPING_STONE_NEXT_ACTION),
                "expected stepping-stone next_action in error, got: {err}"
            );
            assert!(
                !err.contains("stopped before selected worker install"),
                "stock 1.4.1 bypassed UnqualifiedSplitLegacy into GenericInstall: {err}"
            );
            assert!(
                crate::updater::clear_stop_before_worker_install_for_test(),
                "stop hook should still be armed because GenericInstall must never be reached"
            );

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
            assert_eq!(final_job.worker_pid, Some(std::process::id()));
            let detail = final_job.detail.as_deref().unwrap_or("");
            assert!(
                detail.contains("legacy_worker_unqualified_before_activation")
                    && detail.contains(STEPPING_STONE_NEXT_ACTION),
                "unexpected job detail: {detail}"
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), before_plist);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                before_link
            );
            let status_view =
                super::super::update_status_view(Some(&final_job), "1.4.1", json!({}));
            assert_eq!(status_view["next_action"], STEPPING_STONE_NEXT_ACTION);
        }

        // Subcase B: TOCTOU swap to stock v1.4.1 under ServiceMutationLease is caught before GenericInstall.
        {
            let rig = JoinedRig::new();
            let swapped_bytes = b"swapped-stock-1.4.1-binary";
            let installed_bin = rig
                .config
                .join("runtime/generations")
                .join(&rig.gen_a)
                .join("herdr-mcp");
            let swap_script = format!(
                "printf '%s' 'swapped-stock-1.4.1-binary' > '{}'\n",
                installed_bin.display()
            );
            let (job_id, target_sha) = setup_probeable_candidate(&rig, &swap_script);
            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let before_plist = fs::read(&rig.plist).unwrap();
            let before_link = fs::read_link(rig.config.join("runtime/current")).unwrap();

            crate::updater::stop_before_worker_install_for_test();
            let _stop_guard = StopInstallGuard;
            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(swapped_bytes),
                || {
                    legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                },
            )
            .unwrap_err();

            assert!(
                err.contains("legacy_worker_unqualified_before_activation"),
                "expected fail-closed unqualified error, got: {err}"
            );
            assert!(
                err.contains(STEPPING_STONE_NEXT_ACTION),
                "expected stepping-stone next_action in error, got: {err}"
            );
            assert!(
                crate::updater::clear_stop_before_worker_install_for_test(),
                "stop hook should still be armed because GenericInstall must never be reached"
            );

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
            assert_eq!(final_job.worker_pid, Some(std::process::id()));
            let detail = final_job.detail.as_deref().unwrap_or("");
            assert!(detail.contains(STEPPING_STONE_NEXT_ACTION), "{detail}");
            assert_eq!(fs::read(&rig.plist).unwrap(), before_plist);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                before_link
            );
        }
    }

    #[test]
    fn legacy_worker_stock_1_4_1_status_surfaces_stepping_stone_over_worker_update_and_matches_v1_4_1_renderer()
     {
        // Reproduction of stock v1.4.1 (`git show v1.4.1:crates/herdr-mcp/src/updater.rs`):
        // - `public_job_view` (lines 4114-4127) exposes `detail` verbatim in `job.detail`.
        // - `UpdateProgress::job` (lines 172-173) and `watch_update_job` (lines 3426-3430,
        //   3452-3455) surface `job.detail` directly to stderr/error output.
        // - `update_status_view` (lines 2853-2860) hardcodes top-level `next_action` to
        //   `WORKER_UPDATE_NEXT_ACTION` when `worker_update_required` is true, or
        //   `"herdr-mcp update apply"` when `outcome == "failed"` — it never reads job/notice
        //   fields, so `job.detail` is the most prominent field stock v1.4.1 renders that
        //   our new worker can influence.
        fn render_stock_v1_4_1_update_status(
            job: Option<&crate::updater_store::UpdateJobRecord>,
            current_version: &str,
            worker_update_required: bool,
        ) -> (Value, Option<String>) {
            let outcome = match job.map(|j| j.state.as_str()) {
                Some("succeeded") => "succeeded",
                Some("failed") => "failed",
                Some("queued" | "installing") => "in_progress",
                Some(_) => "unknown",
                None => "none",
            };
            let next_action = if worker_update_required {
                Some("herdr-mcp worker update")
            } else {
                match outcome {
                    "failed" => Some("herdr-mcp update apply"),
                    "in_progress" => Some("herdr-mcp update status"),
                    _ => None,
                }
            };
            let public_job = job.map(|j| {
                json!({
                    "job_id": j.job_id,
                    "version": j.version,
                    "target": j.target,
                    "asset": j.asset_name,
                    "sha256": j.sha256,
                    "state": j.state,
                    "detail": j.detail,
                    "worker_pid": j.worker_pid,
                    "created_at": j.created_at,
                    "updated_at": j.updated_at,
                })
            });
            let watch_failure = job.filter(|j| j.state == "failed").map(|j| {
                format!(
                    "update job {} failed: {}",
                    j.job_id,
                    j.detail.as_deref().unwrap_or("no detail")
                )
            });
            (
                json!({
                    "ok": outcome != "failed",
                    "code": "update_status",
                    "runtime_outcome": outcome,
                    "recorded_runtime_state": job.map(|j| j.state.clone()),
                    "job": public_job,
                    "current_version": current_version,
                    "worker_update_required": worker_update_required,
                    "next_action": next_action,
                }),
                watch_failure,
            )
        }

        const STEPPING_STONE_NEXT_ACTION: &str = "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.5.2/runtime-manifest.json";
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

        let _err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
            &sha256_bytes(SOURCE_BYTES),
            || {
                legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
            },
        )
        .unwrap_err();

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let final_job = UpdateStore::read_existing_job(&paths, &job_id)
            .unwrap()
            .unwrap();
        assert_eq!(final_job.state, "failed");

        // New status renderer: stepping-stone next_action takes precedence over worker_update_required.
        let new_status = super::super::update_status_view(
            Some(&final_job),
            "1.4.1",
            json!({
                "configured": true,
                "update_required": true,
                "edge_version": "1.4.0",
                "target_version": "1.4.1",
            }),
        );
        assert_eq!(
            new_status["next_action"], STEPPING_STONE_NEXT_ACTION,
            "new update_status_view must prioritize stepping-stone over worker update: {new_status}"
        );

        // Stock v1.4.1 renderer: top-level next_action at v1.4.1:2853-2860 cannot be influenced,
        // so job.detail (v1.4.1:4121) and watch_update_job (v1.4.1:3426-3429) must prominently
        // tell the user not to re-run plain `herdr-mcp update apply` and give the stepping-stone command.
        let (v141_status, v141_watch_err) =
            render_stock_v1_4_1_update_status(Some(&final_job), "1.4.1", false);
        assert_eq!(v141_status["next_action"], "herdr-mcp update apply");
        let surfaced_detail = v141_status["job"]["detail"].as_str().unwrap_or("");
        assert!(
            surfaced_detail.contains(STEPPING_STONE_NEXT_ACTION)
                && surfaced_detail.contains("do not re-run plain `herdr-mcp update apply`"),
            "v1.4.1 job.detail must warn against plain apply and surface stepping stone: {surfaced_detail}"
        );
        let watch_err = v141_watch_err.unwrap();
        assert!(
            watch_err.contains(STEPPING_STONE_NEXT_ACTION)
                && watch_err.contains("do not re-run plain `herdr-mcp update apply`"),
            "v1.4.1 watch_update_job error must surface stepping stone: {watch_err}"
        );
    }

    #[test]
    fn legacy_worker_first_under_lock_stock_recheck_enters_fail_path_without_probing_or_generic_install()
     {
        struct StopInstallGuard;
        impl Drop for StopInstallGuard {
            fn drop(&mut self) {
                let _ = crate::updater::clear_stop_before_worker_install_for_test();
            }
        }

        const STEPPING_STONE_NEXT_ACTION: &str = "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.5.2/runtime-manifest.json";
        let _guard = crate::test_env::lock();

        // Subcase A: swap to stock happens before the first under-lock recheck and the candidate
        // probe fails. The worker must enter the fail path right away (state=failed, staging removed),
        // never leaving the job queued/claimed.
        {
            let rig = JoinedRig::new();
            let swapped_stock_bytes = b"swapped-stock-1.4.1-first-recheck-a";
            let installed_bin = rig
                .config
                .join("runtime/generations")
                .join(&rig.gen_a)
                .join("herdr-mcp");
            let c = crate::contract::identity().unwrap();
            let schema = crate::state_store::SCHEMA_VERSION;
            let failing_probe_payload = b"#!/bin/sh\nexit 42\n";
            let target_sha = sha256_bytes(failing_probe_payload);
            let job_id = format!("upd-1000-200-{}", &target_sha[..8]);
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate");
            fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
            fs::write(&staged_bin, failing_probe_payload).unwrap();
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
                    sha256: target_sha.clone(),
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
            drop(store);
            let _ = c;

            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();

            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(swapped_stock_bytes),
                || {
                    crate::updater::with_before_first_under_lock_recheck_hook_for_test(
                        move || {
                            fs::write(&installed_bin, swapped_stock_bytes).unwrap();
                        },
                        || {
                            legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                                crate::run_public_argv(
                                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                                    |_| Ok(()),
                                )
                            })
                        },
                    )
                },
            )
            .unwrap_err();

            assert!(
                err.contains("legacy_worker_unqualified_before_activation")
                    && err.contains(STEPPING_STONE_NEXT_ACTION),
                "expected unqualified stock fail-closed error, got: {err}"
            );
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                final_job.state, "failed",
                "job must not stay queued/claimed"
            );
            assert!(
                final_job
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains(STEPPING_STONE_NEXT_ACTION)),
                "unexpected detail: {:?}",
                final_job.detail
            );
            assert!(
                !staged_bin.exists(),
                "staged candidate must be cleaned up on immediate fail path"
            );
        }

        // Subcase B: swap to stock happens before the first under-lock recheck, and the probe
        // script would swap the binary back to non-stock. Because the first under-lock recheck
        // detected stock, it must immediately fail without running the probe or reaching GenericInstall.
        {
            let rig = JoinedRig::new();
            let swapped_stock_bytes = b"swapped-stock-1.4.1-first-recheck-b";
            let installed_bin = rig
                .config
                .join("runtime/generations")
                .join(&rig.gen_a)
                .join("herdr-mcp");
            let swap_back_script = format!(
                "printf '%s' '{}' > '{}'\n",
                std::str::from_utf8(SOURCE_BYTES).unwrap(),
                installed_bin.display()
            );
            let (job_id, target_sha) = setup_probeable_candidate(&rig, &swap_back_script);
            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = PathBuf::from(
                UpdateStore::read_existing_job(&paths, &job_id)
                    .unwrap()
                    .unwrap()
                    .binary_path,
            );

            crate::updater::stop_before_worker_install_for_test();
            let _stop_guard = StopInstallGuard;
            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(swapped_stock_bytes),
                || {
                    crate::updater::with_before_first_under_lock_recheck_hook_for_test(
                        move || {
                            fs::write(&installed_bin, swapped_stock_bytes).unwrap();
                        },
                        || {
                            legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                                crate::run_public_argv(
                                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                                    |_| Ok(()),
                                )
                            })
                        },
                    )
                },
            )
            .unwrap_err();

            assert!(
                err.contains("legacy_worker_unqualified_before_activation")
                    && err.contains(STEPPING_STONE_NEXT_ACTION),
                "expected fail-closed stock error, got: {err}"
            );
            assert!(
                !err.contains("stopped before selected worker install"),
                "must not reach GenericInstall after swap-back: {err}"
            );
            assert!(
                crate::updater::clear_stop_before_worker_install_for_test(),
                "stop hook must still be armed because GenericInstall was never reached"
            );
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
            assert!(!staged_bin.exists());
        }
    }

    #[test]
    fn legacy_worker_stock_1_4_1_late_parent_pid_write_retries_claim_and_fails_job() {
        const STEPPING_STONE_NEXT_ACTION: &str = "herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.5.2/runtime-manifest.json";
        let _guard = crate::test_env::lock();

        // Subcase A: v1.4.1 parent late-writes the SAME worker PID (`v1.4.1:updater.rs:1522-1523`)
        // after the worker's under-lease snapshot read. Worker must re-read, verify same job/owner,
        // retry the conditional claim, and complete the failed transition (never leaving it queued).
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
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = PathBuf::from(
                UpdateStore::read_existing_job(&paths, &job_id)
                    .unwrap()
                    .unwrap()
                    .binary_path,
            );
            let hook_paths = paths.clone();
            let hook_job_id = job_id.clone();

            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(SOURCE_BYTES),
                || {
                    crate::updater::with_before_ordinary_claim_hook_for_test(
                        move |attempt| {
                            if attempt == 0 {
                                // Simulate v1.4.1 parent's `UPDATE update_jobs SET worker_pid = ?2,
                                // updated_at = ?3 WHERE job_id = ?1` without holding the lease.
                                let conn = Connection::open(hook_paths.config_dir.join("update/state.db")).unwrap();
                                conn.execute(
                                    "UPDATE update_jobs SET worker_pid = ?2, updated_at = updated_at + 10 WHERE job_id = ?1",
                                    params![&hook_job_id, i64::from(std::process::id())],
                                )
                                .unwrap();
                            }
                        },
                        || {
                            legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                                crate::run_public_argv(
                                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                                    |_| Ok(()),
                                )
                            })
                        },
                    )
                },
            )
            .unwrap_err();

            assert!(
                err.contains("legacy_worker_unqualified_before_activation")
                    && err.contains(STEPPING_STONE_NEXT_ACTION),
                "expected fail-closed unqualified error after same-PID retry, got: {err}"
            );
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "failed");
            assert_eq!(final_job.worker_pid, Some(std::process::id()));
            assert!(
                final_job
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains(STEPPING_STONE_NEXT_ACTION)),
                "unexpected detail: {:?}",
                final_job.detail
            );
            assert!(!staged_bin.exists());
        }

        // Subcase B: a DIFFERENT worker PID owns the job -> must still abort with concurrent claim
        // conflict, leaving the job queued and the staged candidate untouched.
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
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = PathBuf::from(
                UpdateStore::read_existing_job(&paths, &job_id)
                    .unwrap()
                    .unwrap()
                    .binary_path,
            );
            let hook_paths = paths.clone();
            let hook_job_id = job_id.clone();
            let other_pid = if std::process::id() == u32::MAX {
                1
            } else {
                std::process::id() + 1
            };

            let err = super::super::legacy_pair::with_test_stock_1_4_1_sha256(
                &sha256_bytes(SOURCE_BYTES),
                || {
                    crate::updater::with_before_ordinary_claim_hook_for_test(
                        move |attempt| {
                            if attempt == 0 {
                                let conn = Connection::open(hook_paths.config_dir.join("update/state.db")).unwrap();
                                conn.execute(
                                    "UPDATE update_jobs SET worker_pid = ?2, updated_at = updated_at + 10 WHERE job_id = ?1",
                                    params![&hook_job_id, i64::from(other_pid)],
                                )
                                .unwrap();
                            }
                        },
                        || {
                            legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                                crate::run_public_argv(
                                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                                    |_| Ok(()),
                                )
                            })
                        },
                    )
                },
            )
            .unwrap_err();

            assert_eq!(err, "update job changed concurrently before worker claim");
            let final_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(final_job.state, "queued");
            assert_eq!(final_job.worker_pid, Some(other_pid));
            assert!(staged_bin.exists());
        }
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
            let err = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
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
            let err = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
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
            assert_eq!(final_job.state, "queued");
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
            let err = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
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

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    struct FakeLaunchdDiskState {
        loaded: bool,
        #[serde(default = "default_fake_launchd_running")]
        running: bool,
        pid: Option<libc::pid_t>,
        loaded_generation: Option<String>,
        next_pid: libc::pid_t,
        fail_bootout: bool,
        fail_bootstrap_generation: Option<String>,
        #[serde(default)]
        fail_bootstrap_generations: Vec<String>,
        #[serde(default)]
        bootstrapped_without_live_process_generations: Vec<String>,
        events: Vec<String>,
        #[serde(default)]
        observe_real_pid_exit: bool,
        #[serde(default)]
        kill_owner_on_bootout: bool,
        #[serde(default)]
        wait_timeout_ms: Option<u64>,
        #[serde(default)]
        booted_out_pids: Vec<u32>,
        #[serde(default)]
        kill_pids_on_bootout: Vec<libc::pid_t>,
        #[serde(default)]
        extra_bootout_observed_pids: Vec<libc::pid_t>,
        #[serde(default)]
        recovery_events: Vec<String>,
        #[serde(default)]
        active_recovery_label: Option<String>,
        #[serde(default)]
        active_recovery_plist: Option<String>,
        #[serde(default)]
        fail_cancel_recovery: bool,
        #[serde(default)]
        fail_schedule_recovery: bool,
        #[serde(default)]
        terminate_on_self_bootout: bool,
        #[serde(default)]
        fail_inspect_recovery: bool,
        #[serde(default)]
        files_remaining_at_self_cancel: Vec<String>,
        #[serde(default)]
        fail_bootout_unknown: bool,
        #[serde(default)]
        fail_bootstrap_unknown_generation: Option<String>,
        #[serde(default)]
        transient_inspect_error_generation: Option<String>,
        #[serde(default)]
        transient_inspect_errors_remaining: u64,
        #[serde(default)]
        transient_inspect_errors_any_remaining: u64,
        #[serde(default)]
        simulate_owner_liveness_unknown_generation: Option<String>,
        #[serde(default)]
        flip_live_generation: Option<String>,
        #[serde(default)]
        flip_live_after_inspects: u64,
        #[serde(default)]
        inspect_call_count: u64,
        #[serde(default)]
        fail_inspect_on_call: Option<u64>,
    }

    fn default_fake_launchd_running() -> bool {
        true
    }

    struct FileBackedFakeLaunchd {
        state_path: PathBuf,
        io_lock: Mutex<()>,
        attached_owners: Mutex<HashMap<libc::pid_t, ChildGuard>>,
    }

    impl FileBackedFakeLaunchd {
        fn new(state_path: PathBuf) -> Self {
            Self {
                state_path,
                io_lock: Mutex::new(()),
                attached_owners: Mutex::new(HashMap::new()),
            }
        }

        fn attach_owner(&self, child: ChildGuard) -> libc::pid_t {
            let pid = child.0.id() as libc::pid_t;
            self.attached_owners.lock().unwrap().insert(pid, child);
            pid
        }

        fn kill_and_reap_attached_owner(&self, pid: libc::pid_t) {
            if let Some(mut child) = self.attached_owners.lock().unwrap().remove(&pid) {
                let _ = child.0.kill();
                let _ = child.0.wait();
            } else if pid > 0 {
                // SAFETY: `pid` is a positive test child PID owned by this test run.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }

        fn read_state(&self) -> Result<FakeLaunchdDiskState, String> {
            let bytes = fs::read(&self.state_path)
                .map_err(|error| format!("cannot read fake launchd state: {error}"))?;
            serde_json::from_slice(&bytes)
                .map_err(|error| format!("cannot parse fake launchd state: {error}"))
        }

        fn write_state(&self, state: &FakeLaunchdDiskState) -> Result<(), String> {
            let tmp = self.state_path.with_extension(format!(
                "tmp-{}-{}",
                std::process::id(),
                crate::updater::now_ms_i64()
            ));
            let bytes = serde_json::to_vec_pretty(state)
                .map_err(|error| format!("cannot encode fake launchd state: {error}"))?;
            fs::write(&tmp, bytes)
                .map_err(|error| format!("cannot write fake launchd tmp state: {error}"))?;
            fs::rename(&tmp, &self.state_path)
                .map_err(|error| format!("cannot replace fake launchd state: {error}"))
        }
    }

    fn read_plist_runtime_generation(plist_path: &Path) -> Result<Option<String>, String> {
        let value = plist::Value::from_file(plist_path)
            .map_err(|error| format!("cannot parse plist {}: {error}", plist_path.display()))?;
        Ok(value
            .as_dictionary()
            .and_then(|d| d.get("EnvironmentVariables"))
            .and_then(plist::Value::as_dictionary)
            .and_then(|env| env.get("HERDR_MCP_RUNTIME_GENERATION"))
            .and_then(plist::Value::as_string)
            .map(str::to_owned))
    }

    impl BridgeLaunchdOps for FileBackedFakeLaunchd {
        fn inspect_job(&self, _label: &str) -> Result<BridgeLaunchdJobState, String> {
            let _guard = self.io_lock.lock().unwrap();
            let mut state = self.read_state()?;
            if state.fail_inspect_on_call.is_some() {
                state.inspect_call_count += 1;
                self.write_state(&state)?;
                if state.fail_inspect_on_call == Some(state.inspect_call_count) {
                    return Err("simulated inspect_job failure on targeted call".to_owned());
                }
            }
            if state.transient_inspect_errors_any_remaining > 0 {
                state.transient_inspect_errors_any_remaining -= 1;
                self.write_state(&state)?;
                return Err("simulated transient launchctl print failure".to_owned());
            }
            if state.loaded
                && state.loaded_generation == state.transient_inspect_error_generation
                && state.transient_inspect_errors_remaining > 0
            {
                state.transient_inspect_errors_remaining -= 1;
                self.write_state(&state)?;
                return Err("simulated transient launchctl print failure".to_owned());
            }
            if state.loaded
                && state.loaded_generation == state.flip_live_generation
                && state.flip_live_after_inspects > 0
            {
                state.flip_live_after_inspects -= 1;
                if state.flip_live_after_inspects == 0 {
                    let next_pid = state.next_pid;
                    state.next_pid += 1;
                    state.running = true;
                    state.pid = Some(next_pid);
                }
                self.write_state(&state)?;
            }
            Ok(BridgeLaunchdJobState {
                loaded: state.loaded,
                running: state.running,
                pid: state.pid,
                loaded_generation: state.loaded_generation,
            })
        }

        fn classify_owner_liveness(
            &self,
            state: &BridgeLaunchdJobState,
        ) -> legacy_worker::OwnerLiveness {
            if let Ok(disk) = self.read_state()
                && state.loaded
                && state.loaded_generation.is_some()
                && state.loaded_generation == disk.simulate_owner_liveness_unknown_generation
            {
                return legacy_worker::OwnerLiveness::Unknown;
            }
            if state.loaded && state.running && state.pid.is_some_and(|pid| pid > 0) {
                legacy_worker::OwnerLiveness::Live
            } else {
                legacy_worker::OwnerLiveness::NotLive
            }
        }

        fn bootout(
            &self,
            label: &str,
            on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
        ) -> Result<(), legacy_worker::LaunchdOpError> {
            let observed_for_callback = {
                let _guard = self.io_lock.lock().unwrap();
                let mut state = self
                    .read_state()
                    .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                state.events.push(format!("bootout:{label}"));
                if state.fail_bootout_unknown {
                    self.write_state(&state)
                        .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                    return Err(legacy_worker::LaunchdOpError::Unknown(format!(
                        "simulated unknown bootout timeout for {label}"
                    )));
                }
                if state.fail_bootout {
                    self.write_state(&state)
                        .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                    return Err(legacy_worker::LaunchdOpError::Failed(format!(
                        "simulated bootout failure for {label}"
                    )));
                }
                let mut observed = Vec::new();
                if let Some(pid) = state.pid {
                    observed.push(pid);
                }
                observed.extend(state.extra_bootout_observed_pids.iter().copied());
                self.write_state(&state)
                    .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                observed
            };
            for pid in observed_for_callback {
                on_observed_pid(pid).map_err(legacy_worker::LaunchdOpError::Unknown)?;
            }

            let _guard = self.io_lock.lock().unwrap();
            let mut state = self
                .read_state()
                .map_err(legacy_worker::LaunchdOpError::Unknown)?;
            for &extra_pid in &state.kill_pids_on_bootout {
                self.kill_and_reap_attached_owner(extra_pid);
            }
            if let Some(pid) = state.pid {
                if let Ok(pid_u32) = u32::try_from(pid)
                    && !state.booted_out_pids.contains(&pid_u32)
                {
                    state.booted_out_pids.push(pid_u32);
                }
                if state.observe_real_pid_exit && state.kill_owner_on_bootout {
                    self.kill_and_reap_attached_owner(pid);
                }
            }
            for &extra_pid in &state.extra_bootout_observed_pids {
                if let Ok(pid_u32) = u32::try_from(extra_pid)
                    && !state.booted_out_pids.contains(&pid_u32)
                {
                    state.booted_out_pids.push(pid_u32);
                }
            }
            state.loaded = false;
            state.running = false;
            state.pid = None;
            state.loaded_generation = None;
            self.write_state(&state)
                .map_err(legacy_worker::LaunchdOpError::Unknown)
        }

        fn wait_owner_exited(
            &self,
            pid: u32,
            start_sec: Option<u64>,
            start_usec: Option<u64>,
        ) -> Result<(), String> {
            let (observe_real, wait_timeout_ms) = {
                let _guard = self.io_lock.lock().unwrap();
                let state = self.read_state()?;
                (state.observe_real_pid_exit, state.wait_timeout_ms)
            };
            if observe_real {
                let pid_i32 = libc::pid_t::try_from(pid)
                    .map_err(|_| format!("invalid source owner pid {pid}"))?;
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(wait_timeout_ms.unwrap_or(5_000));
                loop {
                    match crate::platform_observe_macos::observe_pid(pid_i32) {
                        Err(crate::platform_observe_macos::ObserveError::ProcessGone) => break,
                        Ok(obs)
                            if start_sec.is_some_and(|s| obs.lifetime.started.seconds != s)
                                || start_usec.is_some_and(|u| obs.lifetime.started.micros != u) =>
                        {
                            break;
                        }
                        Ok(_) | Err(_) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        Ok(_) => {
                            let _guard = self.io_lock.lock().unwrap();
                            let mut state = self.read_state()?;
                            state.events.push(format!("wait_owner_exited_failed:{pid}"));
                            self.write_state(&state)?;
                            return Err(format!(
                                "previous managed owner pid {pid} still alive after bootout"
                            ));
                        }
                        Err(error) => {
                            let _guard = self.io_lock.lock().unwrap();
                            let mut state = self.read_state()?;
                            state.events.push(format!("wait_owner_exited_failed:{pid}"));
                            self.write_state(&state)?;
                            return Err(format!(
                                "cannot confirm previous managed owner pid {pid} exited: {error}"
                            ));
                        }
                    }
                }
            }
            let _guard = self.io_lock.lock().unwrap();
            let mut state = self.read_state()?;
            state.events.push(format!("wait_owner_exited:{pid}"));
            self.write_state(&state)
        }

        fn bootstrap(
            &self,
            plist: &Path,
            label: &str,
        ) -> Result<(), legacy_worker::LaunchdOpError> {
            let _guard = self.io_lock.lock().unwrap();
            let mut state = self
                .read_state()
                .map_err(legacy_worker::LaunchdOpError::Unknown)?;
            let plist_gen = read_plist_runtime_generation(plist)
                .map_err(legacy_worker::LaunchdOpError::Failed)?;
            state.events.push(format!(
                "bootstrap:{label}:{}",
                plist_gen.as_deref().unwrap_or("missing")
            ));
            if state.observe_real_pid_exit {
                for &old_pid in &state.booted_out_pids {
                    let obs = crate::platform_observe_macos::observe_pid(old_pid as libc::pid_t);
                    assert!(
                        matches!(
                            obs,
                            Err(crate::platform_observe_macos::ObserveError::ProcessGone)
                        ),
                        "old owner {old_pid} must be ProcessGone before bootstrap, got {obs:?}"
                    );
                }
            }
            if state.fail_bootstrap_unknown_generation.is_some()
                && state.fail_bootstrap_unknown_generation.as_deref() == plist_gen.as_deref()
            {
                self.write_state(&state)
                    .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                return Err(legacy_worker::LaunchdOpError::Unknown(format!(
                    "simulated bootstrap timeout for {label} ({})",
                    plist_gen.as_deref().unwrap_or("missing")
                )));
            }
            let fail_requested = (state.fail_bootstrap_generation.as_deref()
                == plist_gen.as_deref()
                && state.fail_bootstrap_generation.is_some())
                || state
                    .fail_bootstrap_generations
                    .iter()
                    .any(|gen_id| Some(gen_id.as_str()) == plist_gen.as_deref());
            if fail_requested {
                self.write_state(&state)
                    .map_err(legacy_worker::LaunchdOpError::Unknown)?;
                return Err(legacy_worker::LaunchdOpError::Failed(format!(
                    "simulated bootstrap failure for {label} ({})",
                    plist_gen.as_deref().unwrap_or("missing")
                )));
            }
            let without_live_process = state
                .bootstrapped_without_live_process_generations
                .iter()
                .any(|gen_id| Some(gen_id.as_str()) == plist_gen.as_deref());
            if without_live_process {
                state.loaded = true;
                state.running = false;
                state.pid = None;
                state.loaded_generation = plist_gen;
                return self
                    .write_state(&state)
                    .map_err(legacy_worker::LaunchdOpError::Unknown);
            }
            let next_pid = state.next_pid;
            state.next_pid += 1;
            state.loaded = true;
            state.running = true;
            state.pid = Some(next_pid);
            state.loaded_generation = plist_gen;
            self.write_state(&state)
                .map_err(legacy_worker::LaunchdOpError::Unknown)
        }

        fn schedule_recovery_worker(&self, label: &str, plist_path: &Path) -> Result<(), String> {
            let _guard = self.io_lock.lock().unwrap();
            let mut state = self.read_state()?;
            state
                .recovery_events
                .push(format!("schedule:{label}:{}", plist_path.display()));
            if state.fail_schedule_recovery {
                self.write_state(&state)?;
                return Err(format!("simulated schedule recovery failure for {label}"));
            }
            if state.terminate_on_self_bootout
                && state.active_recovery_label.as_deref() == Some(label)
                && legacy_worker::is_current_recovery_self_label(label)
            {
                state
                    .recovery_events
                    .push(format!("self_bootout_terminated:schedule:{label}"));
                state.active_recovery_label = None;
                state.active_recovery_plist = None;
                self.write_state(&state)?;
                return Err(format!(
                    "simulated process termination from booting out own recovery label {label}"
                ));
            }
            state.active_recovery_label = Some(label.to_owned());
            state.active_recovery_plist = Some(plist_path.to_string_lossy().into_owned());
            self.write_state(&state)
        }

        fn is_recovery_worker_loaded(&self, label: &str) -> Result<bool, String> {
            let _guard = self.io_lock.lock().unwrap();
            let state = self.read_state()?;
            if state.fail_inspect_recovery {
                return Err(format!("simulated recovery inspect failure for {label}"));
            }
            Ok(state.active_recovery_label.as_deref() == Some(label))
        }

        fn cancel_recovery_worker(&self, label: &str) -> Result<(), String> {
            let _guard = self.io_lock.lock().unwrap();
            let mut state = self.read_state()?;
            state.recovery_events.push(format!("cancel:{label}"));
            if state.fail_cancel_recovery {
                self.write_state(&state)?;
                return Err(format!("simulated cancel failure for {label}"));
            }
            if state.terminate_on_self_bootout
                && state.active_recovery_label.as_deref() == Some(label)
                && legacy_worker::is_current_recovery_self_label(label)
            {
                let mut remaining = Vec::new();
                if let Some(job_id) =
                    label.strip_prefix("dev.herdr-mcp.update-worker.bridge-recovery.")
                {
                    let tx_dir = state
                        .active_recovery_plist
                        .as_deref()
                        .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
                        .or_else(|| {
                            self.state_path
                                .parent()
                                .map(|root| root.join("config/update/bridge-tx"))
                        });
                    if let Some(tx_dir) = tx_dir {
                        for name in [
                            format!("handoff-recovery-{job_id}.plist"),
                            format!("handoff-recovery-{job_id}.json"),
                            format!("handoff-recovery-{job_id}.out.log"),
                            format!("handoff-recovery-{job_id}.err.log"),
                        ] {
                            if tx_dir.join(&name).exists() {
                                remaining.push(name);
                            }
                        }
                    }
                }
                state.files_remaining_at_self_cancel = remaining;
                state
                    .recovery_events
                    .push(format!("self_bootout_terminated:cancel:{label}"));
            }
            if state.active_recovery_label.as_deref() == Some(label) {
                state.active_recovery_label = None;
                state.active_recovery_plist = None;
            }
            self.write_state(&state)
        }
    }

    struct ProductionBridgeRig {
        root: PathBuf,
        config: PathBuf,
        plist: PathBuf,
        plist_bytes: Vec<u8>,
        target_version: String,
        gen_a: String,
        gen_b: String,
        source_bytes: Vec<u8>,
        target_bytes: Vec<u8>,
        job_id: String,
        job_created_at: i64,
        helper_marker: PathBuf,
        broker_files: Vec<(PathBuf, Vec<u8>)>,
        link_files: Vec<(PathBuf, Vec<u8>)>,
        fake_launchd: Arc<FileBackedFakeLaunchd>,
        owner_child: ChildGuard,
        writer: crate::state_store::StateStore,
        _launchd_guard: legacy_worker::BridgeLaunchdTestHookGuard,
        _env: EnvGuard,
    }

    impl Drop for ProductionBridgeRig {
        fn drop(&mut self) {
            crate::state_store::unbind_bridge_business_store_for_test(&self.config);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn test_source_sleep_bytes() -> &'static Vec<u8> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        static BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        BYTES.get_or_init(|| {
            let dir = std::env::temp_dir()
                .canonicalize()
                .expect("canonical temp dir")
                .join(format!("h3-sleep-fixture-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create sleep fixture dir");
            let _dir_guard = TempDirGuard(dir.clone());
            let src_path = dir.join("sleep_fixture.c");
            let bin_path = dir.join("sleep_fixture");
            fs::write(
                &src_path,
                concat!(
                    "#include <stdlib.h>\n",
                    "#include <unistd.h>\n",
                    "int main(int argc, char **argv) {\n",
                    "    unsigned secs = argc > 1 ? (unsigned)atoi(argv[1]) : 60;\n",
                    "    sleep(secs ? secs : 60);\n",
                    "    return 0;\n",
                    "}\n",
                ),
            )
            .expect("write sleep fixture source");
            let cc_result = Command::new("/usr/bin/cc")
                .args(["-O2", "-o"])
                .arg(&bin_path)
                .arg(&src_path)
                .output();
            match cc_result {
                Ok(output) if output.status.success() => {
                    let bytes = fs::read(&bin_path).expect("read compiled sleep fixture");
                    assert!(
                        !bytes.is_empty(),
                        "compiled sleep fixture must not be empty"
                    );
                    bytes
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    panic!(
                        "failed to compile native sleep fixture ({}): {}",
                        output.status,
                        stderr.trim()
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    fs::read("/bin/sleep").expect("read /bin/sleep fallback")
                }
                Err(err) => {
                    panic!("failed to invoke /usr/bin/cc for sleep fixture: {err}");
                }
            }
        })
    }

    impl ProductionBridgeRig {
        fn new() -> Self {
            Self::new_for_version("1.5.0")
        }

        fn new_for_version(target_version: &str) -> Self {
            let payload = format!("#!/bin/sh\necho 'herdr-mcp {target_version}'\nexit 0\n");
            Self::new_with_target_bytes(target_version, payload.into_bytes())
        }

        fn new_probeable() -> Self {
            let c = crate::contract::identity().unwrap();
            let schema = crate::state_store::SCHEMA_VERSION;
            let payload = format!(
                "#!/bin/sh\n[ \"$1\" = version ] || exit 41\nprintf '%s\\n' 'herdr-mcp 1.5.0' 'contract epoch {} / {} tools' 'contract hash {}' 'state schema {schema}'\n",
                c.epoch, c.tool_count, c.hash
            );
            Self::new_with_target_bytes("1.5.0", payload.into_bytes())
        }

        fn new_with_target_bytes(target_version: &str, target_bytes: Vec<u8>) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "h3-prod-bridge-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let home = root.join("home");
            let config = root.join("config");
            let launch_agents = home.join("Library/LaunchAgents");
            fs::create_dir_all(&launch_agents).unwrap();
            fs::create_dir_all(&config).unwrap();

            // Real Mach-O executable copy so `platform_observe_macos::observe_pid`
            // verifies a genuine live process + text vnode from the OS.
            let source_bytes = test_source_sleep_bytes().clone();
            let source_sha = sha256_bytes(&source_bytes);
            let target_sha = sha256_bytes(&target_bytes);
            let gen_a = format!("rust-{}", &source_sha[..16]);
            let gen_b = format!("rust-{}", &target_sha[..16]);

            let gen_a_bin = config
                .join("runtime/generations")
                .join(&gen_a)
                .join("herdr-mcp");
            fs::create_dir_all(gen_a_bin.parent().unwrap()).unwrap();
            fs::write(&gen_a_bin, &source_bytes).unwrap();
            fs::set_permissions(&gen_a_bin, fs::Permissions::from_mode(0o700)).unwrap();
            symlink(
                Path::new("generations").join(&gen_a),
                config.join("runtime/current"),
            )
            .unwrap();

            // Spawn the real source binary copy as the simulated running split owner.
            let owner_child = ChildGuard(
                Command::new(&gen_a_bin)
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );

            // Authentic markerless v1.4.1 SplitCandidateV1 LaunchAgent plist on the default slot.
            let label = crate::instance::DEFAULT_SERVICE_LABEL;
            let plist = launch_agents.join(format!("{label}.plist"));
            let current_bin = config.join("runtime/current/herdr-mcp");
            let plist_xml = format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                    "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                    "<plist version=\"1.0\"><dict>\n",
                    "<key>Label</key><string>{}</string>\n",
                    "<key>ProgramArguments</key><array><string>{}</string><string>candidate</string><string>--port</string><string>8772</string></array>\n",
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

            // Broker & Link sidecars that MUST remain 100% untouched by the bridge.
            let broker_bin = crate::tcc_broker::broker_path(&config);
            let broker_auth = config.join("tcc-runtime-auth.json");
            let link_plist = launch_agents.join("dev.herdr-mcp.link-prod.plist");
            let link_ctl = config.join("runtime-control-prod.json");
            let link_status = config.join("runtime-status-prod.json");
            let broker_files = vec![
                (broker_bin, b"broker-binary-untouched".to_vec()),
                (broker_auth, b"{\"broker\":\"untouched\"}".to_vec()),
            ];
            let link_files = vec![
                (link_plist, b"<plist>link-untouched</plist>".to_vec()),
                (link_ctl, b"{\"generation\":\"prod\"}".to_vec()),
                (link_status, b"{\"ok\":true}".to_vec()),
            ];
            for (path, bytes) in broker_files.iter().chain(link_files.iter()) {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, bytes).unwrap();
            }

            // Config + non-allowlisted credential helper fixture (with launch marker).
            let config_json = json!({
                "edge": {
                    "link_upstream_origin": "https://edge.example.invalid",
                    "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
                }
            });
            fs::write(
                config.join("config.json"),
                serde_json::to_vec(&config_json).unwrap(),
            )
            .unwrap();
            let helper_marker = root.join("helper-launched");
            let helper_path = crate::macos_credential_helper::helper_path(&config);
            let helper_script = format!(
                "#!/bin/sh\ntouch '{}'\nprintf '{{\"ok\":true,\"secret\":\"should_not_run\"}}'\n",
                helper_marker.display()
            );
            fs::write(&helper_path, helper_script.as_bytes()).unwrap();
            fs::set_permissions(&helper_path, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(
                crate::macos_credential_helper::metadata_path(&config),
                format!(
                    "{{\"schema_version\":1,\"compat_revision\":{}}}",
                    crate::macos_credential_helper::COMPAT_REVISION
                ),
            )
            .unwrap();

            // Independent real SQLite/WAL business DB writer open across the worker run.
            let writer = crate::state_store::StateStore::open_in_dir(&config, "state").unwrap();
            writer
                .record_service_event("joined_bridge_ack", "pre-worker", None, 100, Some("v141"))
                .unwrap();

            let job_created_at = 1_700_000_000_i64;
            let job_id = format!("upd-1000-100-{}", &target_sha[..8]);
            let staged_bin = config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate");
            fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
            fs::write(&staged_bin, &target_bytes).unwrap();
            fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o700)).unwrap();

            let launchd_state_path = root.join("fake-launchd-state.json");
            let initial_launchd_state = FakeLaunchdDiskState {
                loaded: true,
                running: true,
                pid: Some(owner_child.0.id() as libc::pid_t),
                loaded_generation: Some(gen_a.clone()),
                next_pid: 90_001,
                fail_bootout: false,
                fail_bootstrap_generation: None,
                fail_bootstrap_generations: Vec::new(),
                bootstrapped_without_live_process_generations: Vec::new(),
                events: Vec::new(),
                observe_real_pid_exit: false,
                kill_owner_on_bootout: false,
                wait_timeout_ms: None,
                booted_out_pids: Vec::new(),
                kill_pids_on_bootout: Vec::new(),
                extra_bootout_observed_pids: Vec::new(),
                recovery_events: Vec::new(),
                active_recovery_label: None,
                active_recovery_plist: None,
                fail_cancel_recovery: false,
                fail_schedule_recovery: false,
                terminate_on_self_bootout: false,
                fail_inspect_recovery: false,
                files_remaining_at_self_cancel: Vec::new(),
                fail_bootout_unknown: false,
                fail_bootstrap_unknown_generation: None,
                transient_inspect_error_generation: None,
                transient_inspect_errors_remaining: 0,
                transient_inspect_errors_any_remaining: 0,
                simulate_owner_liveness_unknown_generation: None,
                flip_live_generation: None,
                flip_live_after_inspects: 0,
                inspect_call_count: 0,
                fail_inspect_on_call: None,
            };
            fs::write(
                &launchd_state_path,
                serde_json::to_vec_pretty(&initial_launchd_state).unwrap(),
            )
            .unwrap();
            let fake_launchd = Arc::new(FileBackedFakeLaunchd::new(launchd_state_path.clone()));
            let launchd_guard = install_bridge_launchd_test_hook(
                &config,
                Arc::clone(&fake_launchd) as Arc<dyn BridgeLaunchdOps>,
            );

            let env_guard = EnvGuard::set(&[
                ("HOME", home.as_os_str()),
                ("HERDR_MCP_CONFIG_DIR", config.as_os_str()),
                ("HERDR_MCP_INSTANCE", std::ffi::OsStr::new("")),
                ("HERDR_MCP_STATE_DIR", config.as_os_str()),
                ("HERDR_MCP_DEV_STATE_DIR", root.join("dev").as_os_str()),
                ("HERDR_SOCKET_PATH", root.join("herdr.sock").as_os_str()),
                (
                    "HERDR_TEST_BRIDGE_LAUNCHD_STATE",
                    launchd_state_path.as_os_str(),
                ),
            ]);
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            assert!(paths.instance.is_default());
            let schema = crate::state_store::SCHEMA_VERSION;
            UpdateStore::open(&paths)
                .unwrap()
                .create_update_job(&crate::updater_store::UpdateJobRecord {
                    job_id: job_id.clone(),
                    version: target_version.into(),
                    target: PLATFORM.into(),
                    asset_name: format!("herdr-mcp-{target_version}-{PLATFORM}"),
                    sha256: target_sha,
                    binary_path: staged_bin.to_string_lossy().into_owned(),
                    state_schema_source: schema,
                    state_schema_target: schema,
                    state: "queued".into(),
                    detail: Some("verified candidate staged".into()),
                    worker_pid: None,
                    created_at: job_created_at,
                    updated_at: job_created_at,
                })
                .unwrap();

            Self {
                root,
                config,
                plist,
                plist_bytes,
                target_version: target_version.to_owned(),
                gen_a,
                gen_b,
                source_bytes,
                target_bytes,
                job_id,
                job_created_at,
                helper_marker,
                broker_files,
                link_files,
                fake_launchd,
                owner_child,
                writer,
                _launchd_guard: launchd_guard,
                _env: env_guard,
            }
        }

        fn build_release_material(
            &self,
            override_layout: Option<&str>,
        ) -> (
            crate::updater::legacy_pair::VerifiedTargetManifest,
            legacy_worker::TestReleaseMaterial,
        ) {
            build_test_release_material_for_version(
                &self.target_version,
                &self.source_bytes,
                &self.target_bytes,
                override_layout,
            )
        }

        fn assert_untouched_sidecars(&self) {
            for (path, expected) in self.broker_files.iter().chain(self.link_files.iter()) {
                assert_eq!(
                    fs::read(path).unwrap(),
                    *expected,
                    "sidecar {} was unexpectedly modified",
                    path.display()
                );
            }
        }
    }

    fn build_test_release_material_for_version(
        target_version: &str,
        source_bytes: &[u8],
        target_bytes: &[u8],
        override_layout: Option<&str>,
    ) -> (
        crate::updater::legacy_pair::VerifiedTargetManifest,
        legacy_worker::TestReleaseMaterial,
    ) {
        let source_sha = sha256_bytes(source_bytes);
        let target_sha = sha256_bytes(target_bytes);
        let s = test_manifest("1.4.1", STOCK_COMMIT, source_bytes);
        let mut t = test_manifest(target_version, &"b".repeat(40), target_bytes);
        let q = json!({
            "profile": "stock-1.4.1-split-v1",
            "platform": PLATFORM,
            "source_sha256": source_sha,
            "target_sha256": target_sha,
            "state_schema": crate::state_store::SCHEMA_VERSION,
            "control_hash": crate::contract::identity().unwrap().hash,
            "data": "bidirectional-same-store-no-rewind",
            "auth": "existing-broker-identity-no-prompt",
            "layout": override_layout.unwrap_or("split-candidate-no-host-migration"),
            "link": "preserve-existing-owner-and-credentials"
        });
        let q_bytes = serde_json::to_vec(&q).unwrap();
        t["legacy_compatible_pairs"] = json!([{
            "platform": PLATFORM,
            "source_commit": STOCK_COMMIT,
            "source_sha256": source_sha,
            "target_sha256": target_sha,
            "qualification_asset": crate::updater::legacy_pair::qualification_asset_name(target_version, PLATFORM),
            "qualification_sha256": sha256_bytes(&q_bytes)
        }]);
        let t_bytes = serde_json::to_vec(&t).unwrap();
        let expected_tag = format!("v{target_version}");
        let verified =
            verified_target_manifest_after_sigstore_for_test(&t_bytes, &expected_tag, &target_sha)
                .unwrap();
        let material = legacy_worker::TestReleaseMaterial {
            source_manifest_bytes: serde_json::to_vec(&s).unwrap(),
            source_manifest_attestation: Vec::new(),
            source_binary_attestation: Vec::new(),
            target_manifest_bytes: t_bytes,
            target_manifest_attestation: Vec::new(),
            target_binary_attestation: Vec::new(),
            qualification_bytes: q_bytes,
            skip_sigstore: true,
        };
        (verified, material)
    }

    const BRIDGE_CRASH_HELPER: &str =
        "updater::legacy_consume_tests::joined::legacy_worker_production_bridge_crash_child";
    const UPDATE_STATUS_STDOUT_MARKER: &str = "__HERDR_UPDATE_STATUS_STDOUT_BEGIN__";

    fn wait_child_with_output(
        child: &mut Child,
        timeout: std::time::Duration,
        label: &str,
    ) -> (std::process::ExitStatus, String, String) {
        let mut child_stdout = child.stdout.take().unwrap();
        let mut child_stderr = child.stderr.take().unwrap();
        let stdout_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            child_stdout.read_to_string(&mut buf).unwrap();
            buf
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            child_stderr.read_to_string(&mut buf).unwrap();
            buf
        });
        let deadline = std::time::Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                panic!("timed out waiting for {label}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let stdout = stdout_reader.join().unwrap();
        let stderr = stderr_reader.join().unwrap();
        (status, stdout, stderr)
    }

    #[test]
    #[ignore = "isolated production bridge crash child spawned with real Child handle"]
    fn legacy_worker_production_bridge_crash_child() {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).unwrap();
        let mut lines = input.lines();
        let config = PathBuf::from(lines.next().unwrap());
        let job_id = lines.next().unwrap().to_owned();
        let owner_pid: libc::pid_t = lines.next().unwrap().parse().unwrap();
        let cas_origin = lines.next().unwrap().to_owned();
        let crash_mode = lines.next().unwrap();
        let trace_path = lines
            .next()
            .filter(|line| !line.is_empty())
            .map(PathBuf::from);

        let _launchd_guard = std::env::var_os("HERDR_TEST_BRIDGE_LAUNCHD_STATE").map(|path| {
            install_bridge_launchd_test_hook(
                &config,
                Arc::new(FileBackedFakeLaunchd::new(PathBuf::from(path))),
            )
        });

        let target_version = std::env::var("HERDR_TEST_BRIDGE_TARGET_VERSION")
            .unwrap_or_else(|_| "1.5.0".to_owned());
        if crash_mode == "run_public_worker" {
            let run = || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            };
            let res = if target_version == "compiled" {
                run()
            } else {
                legacy_worker::with_bridge_target_version(&target_version, run)
            };
            match res {
                Ok(code) => std::process::exit(if code == ExitCode::from(75) { 75 } else { 0 }),
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "{error}");
                    std::process::exit(1);
                }
            }
        }

        if crash_mode == "run_update_status" {
            let _ = std::io::stdout().flush();
            println!("{UPDATE_STATUS_STDOUT_MARKER}");
            let _ = std::io::stdout().flush();
            match crate::run_public_argv(["update", "status"].map(str::to_owned), |_| Ok(())) {
                Ok(code) => {
                    let _ = std::io::stdout().flush();
                    let _ = std::io::stderr().flush();
                    std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 1 });
                }
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "{error}");
                    let _ = std::io::stderr().flush();
                    std::process::exit(1);
                }
            }
        }

        let source_bytes = fs::read(config.join("runtime/current/herdr-mcp")).unwrap();
        let target_bytes = fs::read(
            config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate"),
        )
        .unwrap();
        let (verified, material) = build_test_release_material_for_version(
            &target_version,
            &source_bytes,
            &target_bytes,
            None,
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&cas_origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let crash_point = match crash_mode {
            "exit_after_claim" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterClaimBeforeClaimedJournal)
            }
            "after_journal_before_choose" => {
                Some(legacy_worker::BridgeCrashPoint::AfterJournalBeforeChoose)
            }
            "exit_after_recovery_scheduled_before_choose" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterRecoveryScheduledBeforeChoose)
            }
            "exit_after_current_before_sync" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterCurrentRenameBeforeDirSync)
            }
            "exit_after_current" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterCurrentBeforePlist)
            }
            "exit_after_plist_before_sync" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterPlistRenameBeforeDirSync)
            }
            "exit_after_chosen_before_edge_complete" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterChosenBeforeEdgeComplete)
            }
            "exit_after_chosen_confirmed" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterChosenConfirmedBeforeRowReconcile)
            }
            "exit_after_row_reconcile" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterRowReconcileBeforeHandoff)
            }
            "exit_after_bootout" => {
                Some(legacy_worker::BridgeCrashPoint::ExitAfterBootoutBeforeBootstrap)
            }
            "run_to_completion" => None,
            other => panic!("unknown bridge crash mode: {other}"),
        };
        let step_trace = Arc::new(Mutex::new(Vec::new()));
        let result = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version,
                target_manifest: verified,
                owner_pid: Some(owner_pid),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point,
                step_trace: Arc::clone(&step_trace),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        );
        if crash_mode == "run_to_completion" {
            let code = result.unwrap();
            assert_eq!(code, ExitCode::from(75));
            if let Some(path) = trace_path {
                let entries = step_trace.lock().unwrap().clone();
                fs::write(path, serde_json::to_vec(&entries).unwrap()).unwrap();
            }
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::process::exit(75);
        }
        if crash_mode == "after_journal_before_choose" {
            let err = result.unwrap_err();
            assert_eq!(
                err,
                "legacy_bridge_refused:uncertain_commit:simulated_crash_before_choose"
            );
            std::process::exit(74);
        }
        let _ = result;
        panic!("bridge crash child returned instead of exiting at fault point");
    }

    fn spawn_and_wait_bridge_crash_child(
        rig: &ProductionBridgeRig,
        owner_pid: libc::pid_t,
        cas_origin: &str,
        crash_mode: &str,
    ) -> (u32, std::process::ExitStatus) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                BRIDGE_CRASH_HELPER,
                "--test-threads=1",
            ])
            .env("HERDR_TEST_BRIDGE_TARGET_VERSION", &rig.target_version)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        {
            let mut stdin = child.stdin.take().unwrap();
            write!(
                stdin,
                "{}\n{}\n{}\n{}\n{}\n",
                rig.config.display(),
                rig.job_id,
                owner_pid,
                cas_origin,
                crash_mode
            )
            .unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return (child_pid, status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for bridge crash child {child_pid} ({crash_mode})");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn spawn_and_wait_bridge_child_with_output(
        rig: &ProductionBridgeRig,
        owner_pid: libc::pid_t,
        cas_origin: &str,
        crash_mode: &str,
        trace_path: Option<&Path>,
    ) -> (u32, std::process::ExitStatus, String, String) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                BRIDGE_CRASH_HELPER,
                "--nocapture",
                "--test-threads=1",
            ])
            .env("HERDR_TEST_BRIDGE_TARGET_VERSION", &rig.target_version)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        {
            let mut stdin = child.stdin.take().unwrap();
            write!(
                stdin,
                "{}\n{}\n{}\n{}\n{}\n",
                rig.config.display(),
                rig.job_id,
                owner_pid,
                cas_origin,
                crash_mode
            )
            .unwrap();
            if let Some(path) = trace_path {
                writeln!(stdin, "{}", path.display()).unwrap();
            }
        }
        let (status, stdout, stderr) = wait_child_with_output(
            &mut child,
            std::time::Duration::from_secs(15),
            &format!("bridge child {child_pid} ({crash_mode})"),
        );
        (child_pid, status, stdout, stderr)
    }

    fn spawn_and_wait_update_status_json() -> Value {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                BRIDGE_CRASH_HELPER,
                "--nocapture",
                "--test-threads=1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        {
            let mut stdin = child.stdin.take().unwrap();
            write!(stdin, "-\n-\n0\n-\nrun_update_status\n").unwrap();
        }
        let (status, stdout, stderr) = wait_child_with_output(
            &mut child,
            std::time::Duration::from_secs(15),
            &format!("update status child {child_pid}"),
        );
        assert!(
            status.success(),
            "update status child exited with {status:?}, stdout={stdout:?}, stderr={stderr:?}"
        );
        assert!(
            stderr.is_empty(),
            "unexpected stderr from update status child: {stderr:?}"
        );
        let (_, body) = stdout
            .split_once(&format!("{UPDATE_STATUS_STDOUT_MARKER}\n"))
            .unwrap_or_else(|| panic!("missing update status marker in child stdout: {stdout:?}"));
        serde_json::from_str(body).unwrap_or_else(|err| {
            panic!("failed to parse update status child stdout {body:?}: {err}")
        })
    }

    fn spawn_and_wait_public_worker_for_job(
        paths: &crate::paths::RuntimePaths,
        job_id: &str,
        register_pid: bool,
    ) -> (u32, std::process::ExitStatus, String, String) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                BRIDGE_CRASH_HELPER,
                "--nocapture",
                "--test-threads=1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        if register_pid {
            let store = UpdateStore::open(paths).unwrap();
            let now = store.update_job(job_id).unwrap().unwrap().updated_at + 1;
            store.set_update_worker_pid(job_id, child_pid, now).unwrap();
        }
        {
            let mut stdin = child.stdin.take().unwrap();
            write!(
                stdin,
                "{}\n{}\n0\n-\nrun_public_worker\n",
                paths.config_dir.display(),
                job_id,
            )
            .unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let mut stdout = String::new();
                let mut stderr = String::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut stdout)
                    .unwrap();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                return (child_pid, status, stdout, stderr);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for public worker child {child_pid} ({job_id})");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn legacy_worker_production_bridge_e2e_order_refusals_and_exit_75() {
        // Test-only providers used ONLY where a real OS/CI fact cannot be produced in cargo test:
        // 1. `owner_pid`: supplied instead of `/bin/launchctl print` because CI cannot register a LaunchAgent;
        //    `platform_observe_macos::observe_pid` itself runs FOR REAL on a live child copy of `/bin/sleep`.
        // 2. `worker_vnode_from_staged`: replaces `observe_self().text_vnode` with the staged file's vnode
        //    because in-process `cargo test` runs the test harness binary instead of exec'ing the staged candidate.
        // 3. `release_material` (`skip_sigstore = true`): CI cannot forge Sigstore signatures for synthetic manifests.
        // 4. `cas_client_override`: used ONLY on the Edge refusal & success subcases because CI lacks shipped release
        //    helper binaries in `SHIPPED_HELPER_SHA256` and a real login Keychain; the credential-refusal subcase
        //    runs REAL `EdgeCasClient::from_paths` -> `credential_store::load_installed_in_config_dir`.
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        let before_update = snapshot_dir_tree(&rig.config.join("update"));
        let before_ledger = ledger_snapshot(&rig.config);

        // Refusal 1: Local read-only observation failure (missing running owner) -> zero side effects.
        {
            let (verified, material) = rig.build_release_material(None);
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: None,
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: None,
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:unknown_owner");
            assert_eq!(*trace.lock().unwrap(), vec!["local_observe"]);
            assert!(!rig.helper_marker.exists());
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
        }

        // Refusal 2: Dual-release qualification failure -> zero credential read, zero Edge, zero store write.
        {
            let (verified, material) = rig.build_release_material(Some("wrong-layout"));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: None,
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:qualification");
            assert_eq!(
                *trace.lock().unwrap(),
                vec!["local_observe", "dual_qualify"]
            );
            assert!(!rig.helper_marker.exists());
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Refusal 3: Credential read Unavailable via REAL `EdgeCasClient::from_paths` ->
        // non-allowlisted helper is refused without spawning (launch marker stays absent).
        {
            let (verified, material) = rig.build_release_material(None);
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: None,
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err,
                "legacy_bridge_refused:credential_unavailable:mismatched"
            );
            assert_eq!(
                *trace.lock().unwrap(),
                vec!["local_observe", "dual_qualify", "credential_read"]
            );
            assert!(
                !rig.helper_marker.exists(),
                "non-allowlisted helper must never be launched"
            );
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Refusal 4: Edge CAS stale refusal -> zero store write, zero journal, zero program change.
        {
            {
                let mut guard = state.lock().unwrap();
                guard.records.insert(
                    "default".to_owned(),
                    (
                        "upd-newer-attempt".to_owned(),
                        (rig.job_created_at + 100) as u64,
                        "c".repeat(64),
                        false,
                        1,
                    ),
                );
            }
            let (verified, material) = rig.build_release_material(None);
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:consume:stale");
            assert_eq!(
                *trace.lock().unwrap(),
                vec![
                    "local_observe",
                    "dual_qualify",
                    "credential_read",
                    "edge_consume"
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Reset Edge state and run the full production success path in a child process
        // so leak assertions inspect the worker's complete real stdout/stderr from start to exit.
        {
            let mut guard = state.lock().unwrap();
            guard.records.clear();
            guard.consume_calls = 0;
            guard.complete_calls = 0;
        }
        let trace_path = rig.root.join("bridge-step-trace.json");
        let (worker_pid, status, stdout, stderr) = spawn_and_wait_bridge_child_with_output(
            &rig,
            owner_pid,
            &origin,
            "run_to_completion",
            Some(&trace_path),
        );
        assert_eq!(
            status.code(),
            Some(75),
            "unexpected bridge worker exit status: {status:?}, stdout={stdout:?}, stderr={stderr:?}"
        );
        let parsed = parse_bridge_json(&stdout);
        assert_eq!(parsed["job"], rig.job_id);
        assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
        assert_eq!(parsed["business_admitted"], false);
        assert_eq!(parsed["edge_cas_completion"], "confirmed");
        assert!(!stdout.contains("sec_edge_test_credential"));
        assert!(!stderr.contains("sec_edge_test_credential"));

        let trace: Vec<String> = serde_json::from_slice(&fs::read(&trace_path).unwrap()).unwrap();
        assert_eq!(
            trace,
            vec![
                "local_observe",
                "dual_qualify",
                "credential_read",
                "edge_consume",
                "lease_recheck",
                "journal_claiming",
                "claim_job",
                "journal_persist",
                "choose_program",
                "edge_complete",
                "launchd_handoff",
            ]
        );
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.consume_calls, 1);
            assert_eq!(guard.complete_calls, 1);
        }

        // Target generation installed immutably, `runtime/current` & split plist updated,
        // while `ProgramArguments` and `HERDR_MCP_TCC_BROKER` are preserved.
        let gen_b_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.gen_b)
            .join("herdr-mcp");
        assert_eq!(fs::read(&gen_b_bin).unwrap(), rig.target_bytes);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        let updated_plist = fs::read_to_string(&rig.plist).unwrap();
        assert!(updated_plist.contains(&rig.gen_b));
        assert!(updated_plist.contains("HERDR_MCP_TCC_BROKER"));
        assert!(updated_plist.contains("<string>candidate</string>"));

        // Local program-transaction journal persisted without secrets; `update_jobs` claimed.
        let journal_raw =
            fs::read_to_string(rig.config.join("update/bridge-tx/active.json")).unwrap();
        assert!(!journal_raw.contains("sec_edge_test_credential"));
        let journal: Value = serde_json::from_str(&journal_raw).unwrap();
        assert_eq!(journal["phase"], "chosen");
        assert_eq!(journal["business_admitted"], false);
        assert_eq!(journal["epoch"], rig.job_created_at);
        assert_eq!(journal["edge_serial"], 1);
        assert_eq!(
            fs::read(
                rig.config
                    .join("update/bridge-tx")
                    .join(format!("source-plist-{}.bak", rig.job_id))
            )
            .unwrap(),
            rig.plist_bytes
        );

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let claimed = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.state, "program_chosen_pending_new_owner");
        assert_eq!(claimed.worker_pid, Some(worker_pid));
        assert!(
            claimed
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("legacy_bridge_chosen:")),
            "expected bridge chosen marker in detail, got {:?}",
            claimed.detail
        );

        // Business DB, broker, and Link files untouched; independent WAL writer continues ACKing.
        assert!(ledger_snapshot(&rig.config) == before_ledger);
        rig.assert_untouched_sidecars();
        rig.writer
            .record_service_event("joined_bridge_ack", "post-choice", None, 200, Some("v141"))
            .unwrap();
        assert_eq!(ack_count(&rig.config, "pre-worker"), 1);
        assert_eq!(ack_count(&rig.config, "post-choice"), 1);
    }

    #[test]
    fn legacy_worker_production_bridge_crash_after_consume_before_choice_reenters() {
        let _guard = crate::test_env::lock();

        // Subcase A: Crash right after Edge `consume` succeeds and BEFORE `claim` / `choose`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let before_update = snapshot_dir_tree(&rig.config.join("update"));
            let before_ledger = ledger_snapshot(&rig.config);

            // Attempt 1: Edge consume succeeds (`consume_calls == 1`), crashes before lease/claim/choose.
            let (verified_1, material_1) = rig.build_release_material(None);
            let trace_1 = Arc::new(Mutex::new(Vec::new()));
            let err_1 = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified_1,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material_1),
                    cas_client_override: Some(cas_client.clone()),
                    crash_point: Some(legacy_worker::BridgeCrashPoint::AfterConsumeBeforeLease),
                    step_trace: Arc::clone(&trace_1),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err_1,
                "legacy_bridge_refused:uncertain_commit:simulated_crash_after_consume_before_claim"
            );
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);

            // Attempt 2: Re-enter same job; Edge replays `Granted` idempotently (serial=1),
            // worker completes claim, journal, program choice, and Edge complete -> exit 75.
            let (verified_2, material_2) = rig.build_release_material(None);
            let trace_2 = Arc::new(Mutex::new(Vec::new()));
            let (res_2, stdout_2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified_2,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material_2),
                        cas_client_override: Some(cas_client.clone()),
                        crash_point: None,
                        step_trace: Arc::clone(&trace_2),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_2.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_2);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["business_admitted"], false);
            assert_eq!(parsed["edge_cas_completion"], "confirmed");
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            {
                let guard = state.lock().unwrap();
                assert_eq!(guard.consume_calls, 2);
                assert_eq!(guard.complete_calls, 1);
            }
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            rig.assert_untouched_sidecars();

            // Attempt 3: Real post-choice replay (NO manual restore of current or plist) with a
            // manifest that would otherwise classify as `NotDeclared`: journal-first routing runs
            // BEFORE classification, refuses `program_already_chosen`, never calls Edge, and never
            // falls through to `GenericInstall`.
            let not_declared_manifest = verified_target_manifest_after_sigstore_for_test(
                &serde_json::to_vec(&test_manifest("1.5.0", &"b".repeat(40), &rig.target_bytes))
                    .unwrap(),
                "v1.5.0",
                &sha256_bytes(&rig.target_bytes),
            )
            .unwrap();
            let err_3 = legacy_worker::with_verified_target_manifest(
                not_declared_manifest,
                "1.5.0",
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err_3,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            {
                let guard = state.lock().unwrap();
                assert_eq!(guard.consume_calls, 2);
                assert_eq!(guard.complete_calls, 1);
            }
        }

        // Subcase B (Fix 3): Real child process crashes (exit 76) AFTER conditional DB claim and
        // BEFORE `Claimed` journal is written -> `Claiming` journal + real dead child PID allow a
        // new worker PID to prove `ProcessGone`, continue without overwriting `worker_pid`, and finish.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();

            let (child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_claim");
            assert_eq!(status.code(), Some(76));
            assert_ne!(child_pid, std::process::id());

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let db_after_crash = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_after_crash.state, "queued");
            assert_eq!(db_after_crash.worker_pid, Some(child_pid));

            let journal_path = rig.config.join("update/bridge-tx/active.json");
            let journal_after_crash: Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(journal_after_crash["phase"], "claiming");
            assert_eq!(journal_after_crash["claimed_worker_pid"], child_pid);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);

            // New PID re-enters via public worker entry -> proves `child_pid` ProcessGone,
            // skips DB re-claim, finishes choice + Edge complete -> exit 75.
            let (verified_2, material_2) = rig.build_release_material(None);
            let trace_2 = Arc::new(Mutex::new(Vec::new()));
            let (res_2, stdout_2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified_2,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material_2),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::clone(&trace_2),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_2.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_2);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["business_admitted"], false);
            assert_eq!(parsed["edge_cas_completion"], "confirmed");
            assert!(
                !trace_2.lock().unwrap().contains(&"claim_job"),
                "reentry after DB claim must not overwrite worker_pid or re-claim"
            );
            let db_after_resume = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_after_resume.worker_pid, Some(child_pid));
            let journal_after_resume: Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(journal_after_resume["phase"], "chosen");
            assert_eq!(journal_after_resume["claimed_worker_pid"], child_pid);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }

        // Subcase C (Fix 2): Real child process crashes (exit 77) AFTER `runtime/current` switched
        // to `gen_b` and BEFORE split plist is updated -> real post-choice-started disk state
        // without manually restoring anything:
        // 1) Journal-first re-entry finishes switching plist -> `gen_b` + Edge complete -> exit 75.
        // 2) Subsequent re-entry on real post-choice state (`current=gen_b`, `plist=gen_b`, `chosen`)
        //    never reclassifies and never enters `GenericInstall`, refusing `program_already_chosen`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();

            let (child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_current");
            assert_eq!(status.code(), Some(77));
            assert_ne!(child_pid, std::process::id());

            // Verify real split post-choice-started state: `current` already `gen_b`, `plist` still `gen_a`.
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            let journal_path = rig.config.join("update/bridge-tx/active.json");
            let journal_mid: Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(journal_mid["phase"], "claimed");
            assert_eq!(journal_mid["claimed_worker_pid"], child_pid);

            // Re-enter directly on the real post-choice-started state WITHOUT restoring anything.
            let (verified_2, material_2) = rig.build_release_material(None);
            let trace_2 = Arc::new(Mutex::new(Vec::new()));
            let (res_2, stdout_2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified_2,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material_2),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::clone(&trace_2),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_2.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_2);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["business_admitted"], false);
            assert_eq!(parsed["edge_cas_completion"], "confirmed");
            assert!(trace_2.lock().unwrap().contains(&"journal_reentry"));
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            // Second re-entry on real finished post-choice state (without any restore or override
            // manifest that matches `gen_b`) refuses `program_already_chosen`, never `GenericInstall`.
            let not_declared_manifest = verified_target_manifest_after_sigstore_for_test(
                &serde_json::to_vec(&test_manifest("1.5.0", &"b".repeat(40), &rig.target_bytes))
                    .unwrap(),
                "v1.5.0",
                &sha256_bytes(&rig.target_bytes),
            )
            .unwrap();
            let err_3 = legacy_worker::with_verified_target_manifest(
                not_declared_manifest,
                "1.5.0",
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err_3,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }
    }

    #[test]
    fn legacy_worker_production_bridge_stock_pid_rebind_and_plist_mismatch_guards() {
        let _guard = crate::test_env::lock();

        // Fix 1: Existing `worker_pid` without a journal:
        // - Another PID refuses BEFORE dual_qualify / credential_read / Edge consume.
        // - Self PID (stock v1.4.1 post-spawn writeback) proceeds and exits 75.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let other_pid = owner_pid as u32;
            assert_ne!(other_pid, std::process::id());
            UpdateStore::open(&paths)
                .unwrap()
                .set_update_worker_pid(&rig.job_id, other_pid, rig.job_created_at + 1)
                .unwrap();

            let (verified_1, material_1) = rig.build_release_material(None);
            let trace_1 = Arc::new(Mutex::new(Vec::new()));
            let err_1 = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified_1,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material_1),
                    cas_client_override: Some(cas_client.clone()),
                    crash_point: None,
                    step_trace: Arc::clone(&trace_1),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err_1, "legacy_bridge_refused:attempt");
            assert_eq!(*trace_1.lock().unwrap(), vec!["local_observe"]);
            assert_eq!(state.lock().unwrap().consume_calls, 0);

            // Now set `worker_pid = self_pid` (simulating stock v1.4.1 spawn writeback).
            UpdateStore::open(&paths)
                .unwrap()
                .set_update_worker_pid(&rig.job_id, std::process::id(), rig.job_created_at + 2)
                .unwrap();
            let (verified_2, material_2) = rig.build_release_material(None);
            let (res_2, stdout_2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified_2,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material_2),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_2.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_2);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
        }

        // Fix 5: Under ServiceMutationLease, re-resolved launchd label -> PID differs from
        // observed owner PID -> refuses `unknown_owner` before `journal_claiming` / `claim_job`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let other_owner = ChildGuard(
                Command::new("/bin/sleep")
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let other_owner_pid = other_owner.0.id() as libc::pid_t;
            assert_ne!(other_owner_pid, owner_pid);

            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: Some(Some(other_owner_pid)),
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:unknown_owner");
            let trace_vec = trace.lock().unwrap().clone();
            assert!(trace_vec.contains(&"lease_recheck"));
            assert!(!trace_vec.contains(&"journal_claiming"));
            assert!(!trace_vec.contains(&"claim_job"));
            assert!(!rig.config.join("update/bridge-tx/active.json").exists());
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
        }

        // Fix 6: Split plist digest mismatch right before replacement stops with uncertain state
        // preserved (`runtime/current` remains `gen_b`, no automatic rollback, tampered plist preserved).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: Some(legacy_worker::BridgeCrashPoint::TamperPlistBeforeReplace),
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err,
                "legacy_bridge_refused:uncertain_commit:split plist digest does not match journal expected source"
            );
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), b"tampered-unexpected-plist");
            let journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal["phase"], "claimed");
            assert_eq!(state.lock().unwrap().complete_calls, 0);
        }
    }

    fn spawn_bridge_child_with_optional_stock_pid_and_lock(
        rig: &ProductionBridgeRig,
        paths: &crate::paths::RuntimePaths,
        owner_pid: libc::pid_t,
        cas_origin: &str,
        crash_mode: &str,
        prefill_stock_pid: bool,
        hold_exclusive_lock: bool,
    ) -> (u32, std::process::ExitStatus) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                BRIDGE_CRASH_HELPER,
                "--test-threads=1",
            ])
            .env("HERDR_TEST_BRIDGE_TARGET_VERSION", &rig.target_version)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        if prefill_stock_pid {
            UpdateStore::open(paths)
                .unwrap()
                .set_update_worker_pid(&rig.job_id, child_pid, rig.job_created_at)
                .unwrap();
        }
        let _lock = if hold_exclusive_lock {
            Some(crate::updater_store::maintenance_lock(paths, true).unwrap())
        } else {
            None
        };
        {
            let mut stdin = child.stdin.take().unwrap();
            write!(
                stdin,
                "{}\n{}\n{}\n{}\n{}\n",
                rig.config.display(),
                rig.job_id,
                owner_pid,
                cas_origin,
                crash_mode
            )
            .unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return (child_pid, status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for bridge child {child_pid} ({crash_mode})");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn legacy_worker_production_bridge_claiming_reentry_must_prove_committed_db_claim() {
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let paths = crate::paths::RuntimePaths::discover().unwrap();

        // 1. Stock pre-fills child1_pid, maintenance.lock is held exclusively -> child1 writes
        //    `phase = "claiming"`, fails DB claim, and never switches `current` or `plist`.
        let (child1_pid, status1) = spawn_bridge_child_with_optional_stock_pid_and_lock(
            &rig,
            &paths,
            owner_pid,
            &origin,
            "exit_after_current",
            true,
            true,
        );
        assert!(!status1.success());
        let journal_path = rig.config.join("update/bridge-tx/active.json");
        let journal1: Value = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal1["phase"], "claiming");
        assert_eq!(journal1["claimed_worker_pid"], child1_pid);
        assert_eq!(journal1["initial_worker_pid"], child1_pid);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_a)
        );
        assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
        assert_eq!(state.lock().unwrap().complete_calls, 0);

        // 2. Re-run with a new PID (child2) while maintenance.lock is STILL held -> must NOT
        //    skip the DB claim or choose the program.
        let (child2_pid, status2) = spawn_bridge_child_with_optional_stock_pid_and_lock(
            &rig,
            &paths,
            owner_pid,
            &origin,
            "exit_after_current",
            false,
            true,
        );
        assert!(!status2.success());
        assert_ne!(child2_pid, child1_pid);
        let journal2: Value = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal2["phase"], "claiming");
        assert_eq!(journal2["claimed_worker_pid"], child2_pid);
        assert_eq!(journal2["initial_worker_pid"], child1_pid);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_a)
        );
        assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
        assert_eq!(state.lock().unwrap().complete_calls, 0);
        let db_unclaimed = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(db_unclaimed.worker_pid, Some(child1_pid));
        assert_eq!(
            db_unclaimed.detail.as_deref(),
            Some("verified candidate staged")
        );

        // 3. Once maintenance.lock is released, re-entering with a new PID proves child1/child2
        //    ProcessGone, performs its OWN conditional DB claim, and completes program choice.
        let (verified, material) = rig.build_release_material(None);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (res, stdout) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        });
        assert_eq!(res.unwrap(), ExitCode::from(75));
        let parsed = parse_bridge_json(&stdout);
        assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
        assert!(trace.lock().unwrap().contains(&"claim_job"));
        let db_claimed = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(db_claimed.state, "program_chosen_pending_new_owner");
        assert_eq!(db_claimed.worker_pid, Some(std::process::id()));
        assert!(
            db_claimed
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("legacy_bridge_chosen:")),
            "expected bridge chosen marker, got {:?}",
            db_claimed.detail
        );
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
        let journal3: Value = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal3["phase"], "chosen");
        assert_eq!(state.lock().unwrap().complete_calls, 1);
        rig.assert_untouched_sidecars();
    }

    #[test]
    fn legacy_worker_concurrent_generic_install_after_no_journal_hands_off_without_side_effects() {
        let _guard = crate::test_env::lock();

        // Subcase A: Worker B sees "no journal" before Worker A commits `Chosen`, then Worker B
        // classifies `NotDeclared` -> `GenericInstall`. Under lease, B hands off cleanly with zero
        // DB writes (`worker_pid`/`installing`/`failed`) and zero staged cleanup.
        {
            let rig = ProductionBridgeRig::new_probeable();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&rig.job_id)
                .join("herdr-mcp-candidate");

            let child_a_pid_slot = Arc::new(Mutex::new(None));
            let db_after_a_slot = Arc::new(Mutex::new(None));
            let hook_config = rig.config.clone();
            let hook_job_id = rig.job_id.clone();
            let hook_origin = origin.clone();
            let hook_child_pid = Arc::clone(&child_a_pid_slot);
            let hook_db_after_a = Arc::clone(&db_after_a_slot);
            let hook_paths = paths.clone();

            let (verified_b, material_b) = rig.build_release_material(None);
            let err_b = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified_b,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material_b),
                    cas_client_override: None,
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: Some(Arc::new(move || {
                        let mut child = Command::new(std::env::current_exe().unwrap())
                            .args([
                                "--exact",
                                "--ignored",
                                BRIDGE_CRASH_HELPER,
                                "--test-threads=1",
                            ])
                            .stdin(Stdio::piped())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                            .unwrap();
                        let pid = child.id();
                        {
                            let mut stdin = child.stdin.take().unwrap();
                            write!(
                                stdin,
                                "{}\n{}\n{}\n{}\nrun_to_completion\n",
                                hook_config.display(),
                                hook_job_id,
                                owner_pid,
                                hook_origin
                            )
                            .unwrap();
                        }
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(15);
                        let status = loop {
                            if let Some(status) = child.try_wait().unwrap() {
                                break status;
                            }
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                panic!("timed out waiting for concurrent child A");
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        };
                        assert_eq!(status.code(), Some(75));
                        *hook_child_pid.lock().unwrap() = Some(pid);
                        *hook_db_after_a.lock().unwrap() =
                            UpdateStore::read_existing_job(&hook_paths, &hook_job_id).unwrap();
                    })),
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(
                err_b,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            let child_a_pid = child_a_pid_slot.lock().unwrap().unwrap();
            let db_after_a = db_after_a_slot.lock().unwrap().clone().unwrap();
            let db_after_b = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_after_b.state, "program_chosen_pending_new_owner");
            assert_eq!(db_after_b.worker_pid, Some(child_a_pid));
            assert!(
                db_after_b
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with("legacy_bridge_chosen:"))
            );
            assert_eq!(db_after_b, db_after_a);
            assert_eq!(fs::read(&staged_bin).unwrap(), rig.target_bytes);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }

        // Subcase B: Worker B sees "no journal" before Worker A crashes mid-choice (`current = gen_b`,
        // `plist = gen_a`, `phase = claimed`), then B classifies `NotDeclared` -> `GenericInstall`,
        // hands off under lease without mutating DB/staging, and finishes the bridge -> exit 75.
        {
            let rig = ProductionBridgeRig::new_probeable();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&rig.job_id)
                .join("herdr-mcp-candidate");

            let child_a_pid_slot = Arc::new(Mutex::new(None));
            let hook_config = rig.config.clone();
            let hook_job_id = rig.job_id.clone();
            let hook_origin = origin.clone();
            let hook_child_pid = Arc::clone(&child_a_pid_slot);

            let (verified_b, material_b) = rig.build_release_material(None);
            let (res_b, stdout_b) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified_b,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material_b),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: Some(Arc::new(move || {
                            let mut child = Command::new(std::env::current_exe().unwrap())
                                .args([
                                    "--exact",
                                    "--ignored",
                                    BRIDGE_CRASH_HELPER,
                                    "--test-threads=1",
                                ])
                                .stdin(Stdio::piped())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn()
                                .unwrap();
                            let pid = child.id();
                            {
                                let mut stdin = child.stdin.take().unwrap();
                                write!(
                                    stdin,
                                    "{}\n{}\n{}\n{}\nexit_after_current\n",
                                    hook_config.display(),
                                    hook_job_id,
                                    owner_pid,
                                    hook_origin
                                )
                                .unwrap();
                            }
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(15);
                            let status = loop {
                                if let Some(status) = child.try_wait().unwrap() {
                                    break status;
                                }
                                if std::time::Instant::now() >= deadline {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    panic!("timed out waiting for concurrent crashing child A");
                                }
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            };
                            assert_eq!(status.code(), Some(77));
                            *hook_child_pid.lock().unwrap() = Some(pid);
                        })),
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_b.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_b);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            let child_a_pid = child_a_pid_slot.lock().unwrap().unwrap();
            let db_after_b = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_after_b.state, "program_chosen_pending_new_owner");
            assert_eq!(db_after_b.worker_pid, Some(child_a_pid));
            assert!(
                db_after_b
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with("legacy_bridge_chosen:"))
            );
            assert_eq!(fs::read(&staged_bin).unwrap(), rig.target_bytes);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }
    }

    #[test]
    fn legacy_worker_production_bridge_continuation_syncs_already_applied_targets() {
        let _guard = crate::test_env::lock();

        // Subcase A: Child crashes right after `runtime/current` rename and BEFORE `sync_dir(runtime)`.
        // Re-entry sees `current` already at `gen_b`, still syncs `runtime/` and finishes plist + `Chosen`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();

            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_current_before_sync",
            );
            assert_eq!(status.code(), Some(78));
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert_eq!(state.lock().unwrap().complete_calls, 0);

            let syncs = Arc::new(Mutex::new(Vec::new()));
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: Some(Arc::clone(&syncs)),
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            assert_eq!(
                *syncs.lock().unwrap(),
                vec![
                    ("sync_runtime_dir", rig.config.join("runtime")),
                    ("sync_plist_dir", rig.plist.parent().unwrap().to_path_buf()),
                ]
            );
            let journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal["phase"], "chosen");
            assert_eq!(state.lock().unwrap().complete_calls, 1);
        }

        // Subcase B: Child crashes right after split plist rename and BEFORE `sync_dir(LaunchAgents)`.
        // Re-entry sees both `current` and `plist` already at `gen_b`, still syncs `runtime/`,
        // `plist` file, and `LaunchAgents/` parent dir before writing `Chosen` and calling `complete`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();

            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_plist_before_sync",
            );
            assert_eq!(status.code(), Some(79));
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            let journal_mid: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal_mid["phase"], "claimed");
            assert_eq!(state.lock().unwrap().complete_calls, 0);

            let syncs = Arc::new(Mutex::new(Vec::new()));
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: Some(Arc::clone(&syncs)),
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            assert_eq!(
                *syncs.lock().unwrap(),
                vec![
                    ("sync_runtime_dir", rig.config.join("runtime")),
                    ("sync_plist_file", rig.plist.clone()),
                    ("sync_plist_dir", rig.plist.parent().unwrap().to_path_buf()),
                ]
            );
            let journal_end: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal_end["phase"], "chosen");
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }
    }

    const ORDINARY_WORKER_HELPER: &str =
        "updater::legacy_consume_tests::joined::legacy_worker_ordinary_child_helper";

    #[test]
    #[ignore = "isolated ordinary worker child for two-worker lease contention test"]
    fn legacy_worker_ordinary_child_helper() {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).unwrap();
        let mut lines = input.lines();
        let job_id = lines.next().unwrap().to_owned();
        let target_sha = lines.next().unwrap().to_owned();
        let err_path = std::env::var_os("HERDR_TEST_W2_ERR").map(PathBuf::from);
        let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
        let verified = verified_target_manifest_after_sigstore_for_test(
            &manifest_bytes,
            "v1.5.0",
            &target_sha,
        )
        .unwrap();
        let res = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
            crate::run_public_argv(
                ["update", "worker", "--job", &job_id].map(str::to_owned),
                |_| Ok(()),
            )
        });
        match res {
            Ok(_) => std::process::exit(0),
            Err(err) => {
                if let Some(path) = err_path {
                    let _ = fs::write(path, err.as_bytes());
                }
                std::process::exit(22);
            }
        }
    }

    #[test]
    fn legacy_worker_lease_failure_must_not_clobber_concurrent_bridge_claim() {
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new_probeable();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let staged_bin = rig
            .config
            .join("update/jobs")
            .join(&rig.job_id)
            .join("herdr-mcp-candidate");
        let target_sha = sha256_bytes(&rig.target_bytes);
        let manifest_not_declared = build_target_manifest_bytes(&target_sha, None);
        let verified_not_declared = verified_target_manifest_after_sigstore_for_test(
            &manifest_not_declared,
            "v1.5.0",
            &target_sha,
        )
        .unwrap();

        let (child_a_pid, status) =
            spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
        assert_eq!(status.code(), Some(75));

        let _held = crate::service_manager::ServiceMutationLease::acquire(&rig.config).unwrap();
        let err_b =
            legacy_worker::with_verified_target_manifest(verified_not_declared, "1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
        assert_eq!(
            err_b,
            "legacy_bridge_refused:uncertain_commit:program_already_chosen"
        );
        let db_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(db_after.state, "program_chosen_pending_new_owner");
        assert_eq!(db_after.worker_pid, Some(child_a_pid));
        assert!(
            db_after
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("legacy_bridge_chosen:")),
            "expected bridge chosen marker preserved, got {:?}",
            db_after.detail
        );
        assert_eq!(fs::read(&staged_bin).unwrap(), rig.target_bytes);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
        rig.assert_untouched_sidecars();
    }

    #[test]
    fn legacy_worker_lease_failure_must_not_clobber_concurrent_ordinary_worker() {
        let _guard = crate::test_env::lock();

        // Subcase A: Worker 1 holds ServiceMutationLease while probing candidate; Worker 2
        // runs in a separate OS process during the probe, fails ServiceMutationLease, and
        // must NOT delete Worker 1's staging or mark the job failed.
        {
            let rig = JoinedRig::new();
            let marker = rig.root.join("worker2-ran");
            let current_exe = std::env::current_exe().unwrap();
            let probe_script = format!(
                concat!(
                    "printf '%s\\n%s\\n' \"$HERDR_TEST_JOB_ID\" \"$HERDR_TEST_TARGET_SHA\" | ",
                    "'{}' --exact --ignored {} --test-threads=1 >/dev/null 2>&1\n",
                    "rc=$?\n",
                    "printf '%s' \"$rc\" > '{}'\n"
                ),
                current_exe.display(),
                ORDINARY_WORKER_HELPER,
                marker.display(),
            );
            let (job_id, target_sha) = setup_probeable_candidate(&rig, &probe_script);
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate");
            let w2_err_path = rig.root.join("worker2-err.txt");
            let _probe_env = EnvGuard::set(&[
                ("HERDR_TEST_JOB_ID", std::ffi::OsStr::new(&job_id)),
                ("HERDR_TEST_TARGET_SHA", std::ffi::OsStr::new(&target_sha)),
                ("HERDR_TEST_W2_ERR", w2_err_path.as_os_str()),
            ]);
            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            crate::updater::stop_before_worker_install_for_test();
            let err1 = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(fs::read_to_string(&marker).unwrap(), "22");
            let w2_err = fs::read_to_string(&w2_err_path).unwrap();
            assert!(
                w2_err.contains("another service mutation is in progress"),
                "worker 2 should fail due to lease contention, got: {w2_err}"
            );
            assert_eq!(
                err1,
                "stopped before selected worker install: GenericInstall { layout: Some(SplitCandidateV1) }",
                "worker 1 must not be broken by worker 2"
            );
            assert!(
                staged_bin.is_file(),
                "worker 2 must not delete worker 1's staged candidate"
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let db_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_job.state, "queued");
            assert_eq!(db_job.worker_pid, Some(std::process::id()));
        }

        // Subcase B: Worker 2 fails to acquire ServiceMutationLease -> must NEVER write the
        // job row at all (even when worker_pid is still None or claimed by another worker) and
        // must never delete staging.
        {
            let rig = JoinedRig::new();
            let (job_id, target_sha) = setup_probeable_candidate(&rig, "");
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&job_id)
                .join("herdr-mcp-candidate");
            let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
            let verified = verified_target_manifest_after_sigstore_for_test(
                &manifest_bytes,
                "v1.5.0",
                &target_sha,
            )
            .unwrap();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let before_row = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            let _held = crate::service_manager::ServiceMutationLease::acquire(&rig.config).unwrap();
            let err2 = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err2.contains("another service mutation is in progress"),
                "{err2}"
            );
            assert!(
                staged_bin.is_file(),
                "lease-less worker must never delete staging"
            );
            let db_job = UpdateStore::read_existing_job(&paths, &job_id)
                .unwrap()
                .unwrap();
            assert_eq!(db_job, before_row);
        }
    }

    #[test]
    fn legacy_worker_recover_or_reject_active_update_is_bridge_aware() {
        let _guard = crate::test_env::lock();

        // Subcase A: Bridge crashed mid-choice (`phase = claimed`, `current = gen_b`,
        // `plist = gen_a`). `recover_or_reject_active_update` must NOT mark it failed or
        // clean staging; instead it hands off to bridge continuation -> exit 75.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_current");
            assert_eq!(status.code(), Some(77));

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&rig.job_id)
                .join("herdr-mcp-candidate");
            let (verified, material) = rig.build_release_material(None);
            let mut store = UpdateStore::open(&paths).unwrap();
            let recovery = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || crate::updater::recover_or_reject_active_update(&mut store, &paths),
            )
            .unwrap();
            assert_eq!(
                recovery,
                crate::updater::ActiveUpdateRecovery::BridgeHandled(ExitCode::from(75))
            );
            let job_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job_after.state, "program_chosen_pending_new_owner");
            assert_eq!(job_after.worker_pid, Some(child_pid));
            assert!(staged_bin.is_file());
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }

        // Subcase B: Bridge already reached `Chosen` (exit 75), or active DB row has bridge claim
        // marker without journal. `recover_or_reject_active_update` must refuse without failing
        // the row or deleting staging.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
            assert_eq!(status.code(), Some(75));

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&rig.job_id)
                .join("herdr-mcp-candidate");
            let mut store = UpdateStore::open(&paths).unwrap();
            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert_eq!(
                err,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            let job_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job_after.state, "program_chosen_pending_new_owner");
            assert_eq!(job_after.worker_pid, Some(child_pid));
            assert!(staged_bin.is_file());

            // Also when journal file is removed and active row retains the bridge claim marker:
            // still refuse, never fail/clean.
            fs::remove_file(rig.config.join("update/bridge-tx/active.json")).unwrap();
            store
                .update_update_job(
                    &rig.job_id,
                    "queued",
                    Some(&format!(
                        "{}epoch=1:serial=1:pair={}",
                        crate::updater_store::BRIDGE_CLAIM_DETAIL_PREFIX,
                        "a".repeat(64)
                    )),
                    Some(child_pid),
                    job_after.updated_at + 1,
                )
                .unwrap();
            let err_marker = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert_eq!(err_marker, "legacy_bridge_refused:conflicting_journal");
            let job_after_marker = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job_after_marker.state, "queued");
            assert!(staged_bin.is_file());
        }
    }

    fn simulate_stock_v141_recovery(
        paths: &crate::paths::RuntimePaths,
        job_id: &str,
        new_job_id: &str,
        target_bytes: &[u8],
        set_j2_pid: bool,
    ) {
        let store = UpdateStore::open(paths).unwrap();
        let prev = store.update_job(job_id).unwrap().unwrap();
        store
            .update_update_job(
                &prev.job_id,
                "failed",
                Some("previous update worker is no longer running"),
                None,
                prev.updated_at + 1,
            )
            .unwrap();
        let _ = fs::remove_dir_all(paths.config_dir.join("update/jobs").join(&prev.job_id));
        let new_staged = paths
            .config_dir
            .join("update/jobs")
            .join(new_job_id)
            .join("herdr-mcp-candidate");
        fs::create_dir_all(new_staged.parent().unwrap()).unwrap();
        fs::write(&new_staged, target_bytes).unwrap();
        fs::set_permissions(&new_staged, fs::Permissions::from_mode(0o700)).unwrap();
        store
            .create_update_job(&crate::updater_store::UpdateJobRecord {
                job_id: new_job_id.to_owned(),
                version: "1.5.0".to_owned(),
                target: PLATFORM.to_owned(),
                asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                sha256: sha256_bytes(target_bytes),
                binary_path: new_staged.to_string_lossy().into_owned(),
                state_schema_source: crate::state_store::SCHEMA_VERSION,
                state_schema_target: crate::state_store::SCHEMA_VERSION,
                state: "queued".to_owned(),
                detail: Some("verified candidate staged".to_owned()),
                worker_pid: set_j2_pid.then_some(std::process::id()),
                created_at: prev.created_at + 1,
                updated_at: prev.created_at + 1,
            })
            .unwrap();
    }

    #[test]
    fn legacy_worker_bridge_is_robust_to_stock_v141_active_update_overwrite() {
        let _guard = crate::test_env::lock();

        let read_update_status_json = spawn_and_wait_update_status_json;

        // Subcase 1c-i: Pre-switch `Claiming` (`exit_after_claim`, exit 76). Stock v1.4.1 overwrites
        // J1 to `failed`, deletes J1 staging, and queues J2. Invoking the real J2 worker must
        // durably archive J1's journal, run J2 as a fresh bridge attempt with J2's own epoch,
        // commit program choice (serial=2), terminalize J1/J2, and `update status` must NOT report
        // `in_progress`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_, status) = spawn_bridge_child_with_optional_stock_pid_and_lock(
                &rig,
                &paths,
                owner_pid,
                &origin,
                "exit_after_claim",
                false,
                false,
            );
            assert_eq!(status.code(), Some(76));

            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);

            let (verified, material) = rig.build_release_material(None);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            let parsed_j2 = parse_bridge_json(&stdout_j2);
            assert_eq!(parsed_j2["job"], j2_id);
            assert_eq!(parsed_j2["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed_j2["edge_cas_completion"], "confirmed");

            let retired_entries: Vec<_> = fs::read_dir(rig.config.join("update/bridge-tx/retired"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(retired_entries.len(), 1);
            let retired_journal: Value =
                serde_json::from_slice(&fs::read(retired_entries[0].join("active.json")).unwrap())
                    .unwrap();
            assert_eq!(retired_journal["job_id"], rig.job_id);
            assert_eq!(retired_journal["phase"], "claiming");

            let active_journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(active_journal["job_id"], j2_id);
            assert_eq!(active_journal["phase"], "chosen");
            assert_eq!(active_journal["edge_complete_confirmed"], true);
            assert_eq!(active_journal["edge_serial"], 2);
            assert_eq!(state.lock().unwrap().consume_calls, 2);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let j1_row = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            let j2_row = UpdateStore::read_existing_job(&paths, &j2_id)
                .unwrap()
                .unwrap();
            assert_eq!(j1_row.state, "failed");
            assert!(j1_row.detail.as_deref().unwrap_or("").contains(&j2_id));
            assert_eq!(j2_row.state, "program_chosen_pending_new_owner");

            let status_view = read_update_status_json();
            assert_eq!(
                status_view["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );
            assert_eq!(status_view["job"]["job_id"], j2_id);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            rig.assert_untouched_sidecars();
        }

        // Subcase 1c-ii: Pre-switch `Claimed` (`after_journal_before_choose`, dead claimer).
        // `current` and `plist` still point to source `gen_a`. J2 retires J1's journal and runs
        // a fresh attempt with J2's epoch (serial=2).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "after_journal_before_choose",
            );
            assert_eq!(status.code(), Some(74));

            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, false);

            let (verified, material) = rig.build_release_material(None);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            assert_eq!(parse_bridge_json(&stdout_j2)["job"], j2_id);
            let active_journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(active_journal["job_id"], j2_id);
            assert_eq!(active_journal["phase"], "chosen");
            assert_eq!(active_journal["edge_serial"], 2);
            assert_eq!(
                read_update_status_json()["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );
        }

        // Subcase 1a: Mid-choice (`Claimed` AFTER `current` switched to `gen_b`, BEFORE `plist`/`Chosen`).
        // Stock v1.4.1 overwrites J1 to `failed`, deletes J1 staging, and queues J2. Driving the
        // real J2 worker must finish J1's choice with J1's grant tuple (serial=1, NEVER a second
        // choice), mark J2 `superseded`, delete J2 staging, and `update status` must report
        // `superseded` (not `in_progress`).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_current");
            assert_eq!(status.code(), Some(77));

            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);
            let j2_staged = rig
                .config
                .join("update/jobs")
                .join(&j2_id)
                .join("herdr-mcp-candidate");

            let (verified, material) = rig.build_release_material(None);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_j2);
            assert_eq!(parsed["job"], rig.job_id);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["edge_cas_completion"], "confirmed");

            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            let journal_end: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal_end["job_id"], rig.job_id);
            assert_eq!(journal_end["phase"], "chosen");
            assert_eq!(journal_end["edge_serial"], 1);
            assert_eq!(journal_end["edge_complete_confirmed"], true);
            assert_eq!(state.lock().unwrap().consume_calls, 2);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let j1_row = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            let j2_row = UpdateStore::read_existing_job(&paths, &j2_id)
                .unwrap()
                .unwrap();
            assert_eq!(j1_row.state, "program_chosen_pending_new_owner");
            assert_eq!(j2_row.state, "superseded");
            assert!(j2_row.detail.as_deref().unwrap_or("").contains(&rig.job_id));
            assert!(!j2_staged.exists());

            let status_view = read_update_status_json();
            assert_eq!(status_view["runtime_outcome"], "superseded");
            assert_eq!(status_view["job"]["job_id"], j2_id);
            rig.assert_untouched_sidecars();
        }

        // Subcase 1b-i: Post-choice (`Chosen` with confirmed complete). Stock v1.4.1 overwrites J1
        // to `failed`, deletes J1 staging, and queues J2. J2 converges without touching current/plist
        // and without calling Edge again, putting J2 into `superseded` and J1 into
        // `program_chosen_pending_new_owner`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
            assert_eq!(status.code(), Some(75));

            let j2_id = format!("{}-retry", rig.job_id);

            let err_j1 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err_j1,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );

            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);

            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &j2_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            let parsed_j2 = parse_bridge_json(&stdout_j2);
            assert_eq!(parsed_j2["job"], rig.job_id);
            assert_eq!(parsed_j2["edge_cas_completion"], "confirmed");
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let mut store = UpdateStore::open(&paths).unwrap();
            let err_rec = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert_eq!(
                err_rec,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            drop(store);

            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "program_chosen_pending_new_owner"
            );
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "superseded"
            );
            assert_eq!(read_update_status_json()["runtime_outcome"], "superseded");
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
        }

        // Subcase 1b-ii: Post-choice (`Chosen` with UNCONFIRMED complete) — retry `complete`
        // idempotently with J1's serial on both direct J1 re-entry and J2 convergence.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: true,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
            assert_eq!(status.code(), Some(75));
            let journal_unconfirmed: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal_unconfirmed["phase"], "chosen");
            assert_eq!(journal_unconfirmed["edge_complete_confirmed"], false);

            // Part A: Direct J1 Chosen re-entry retries complete idempotently with J1's serial.
            state.lock().unwrap().fail_complete = false;
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res_retry, stdout_retry) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified.clone(),
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material.clone()),
                        cas_client_override: Some(cas_client.clone()),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_retry.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_retry)["edge_cas_completion"],
                "confirmed"
            );
            assert_eq!(state.lock().unwrap().complete_calls, 2);

            // Second direct J1 re-entry now refuses `program_already_chosen` with zero extra calls.
            let err_after = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err_after,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            assert_eq!(state.lock().unwrap().complete_calls, 2);

            // Part B: J2 convergence when J1 Chosen still had edge_complete_confirmed=false.
            let mut reset_journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            reset_journal["edge_complete_confirmed"] = json!(false);
            fs::write(
                rig.config.join("update/bridge-tx/active.json"),
                serde_json::to_vec_pretty(&reset_journal).unwrap(),
            )
            .unwrap();
            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_j2)["edge_cas_completion"],
                "confirmed"
            );
            assert_eq!(state.lock().unwrap().complete_calls, 3);
            let final_journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(final_journal["edge_complete_confirmed"], true);
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "superseded"
            );
            assert_eq!(read_update_status_json()["runtime_outcome"], "superseded");
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
        }
    }

    #[test]
    fn legacy_worker_hard_timeout_covers_pre_install_probe() {
        let _guard = crate::test_env::lock();
        let rig = JoinedRig::new();
        let probe_entered = rig.root.join("probe-entered");
        let probe_release = rig.root.join("probe-release");
        let probe_script = format!(
            concat!(
                ": > '{}'\n",
                "i=0\n",
                "while [ ! -f '{}' ] && [ \"$i\" -lt 100 ]; do\n",
                "  sleep 0.05\n",
                "  i=$((i + 1))\n",
                "done\n"
            ),
            probe_entered.display(),
            probe_release.display(),
        );
        let (job_id, target_sha) = setup_probeable_candidate(&rig, &probe_script);
        let staged_bin = rig
            .config
            .join("update/jobs")
            .join(&job_id)
            .join("herdr-mcp-candidate");
        let manifest_bytes = build_target_manifest_bytes(&target_sha, None);
        let verified = verified_target_manifest_after_sigstore_for_test(
            &manifest_bytes,
            "v1.5.0",
            &target_sha,
        )
        .unwrap();

        let start_ms = 1_760_000_000_000i64;
        let clock = Arc::new(crate::updater::tests::VirtualWorkerTimeoutSignal::new(
            start_ms,
        ));
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        crate::updater::set_worker_timeout_override_for_test(
            crate::updater::WORKER_HARD_TIMEOUT,
            clock.clone(),
            move |code| {
                let _ = exit_tx.send(code);
            },
        );

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let watcher_clock = Arc::clone(&clock);
        let watcher_entered = probe_entered.clone();
        let watcher_release = probe_release.clone();
        let watcher_paths = paths.clone();
        let watcher_job_id = job_id.clone();
        let watcher_staged = staged_bin.clone();
        let watcher = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !watcher_entered.is_file() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for candidate probe to start"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            watcher_clock.wait_until_armed();
            watcher_clock.advance(crate::updater::WORKER_HARD_TIMEOUT);
            let exit_code = exit_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("WorkerHardTimeoutGuard must fire during candidate probe");
            assert_eq!(exit_code, crate::updater::WORKER_HARD_TIMEOUT_EXIT_CODE);
            let row = UpdateStore::read_existing_job(&watcher_paths, &watcher_job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, "failed");
            assert!(
                row.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("update_worker_timeout"))
            );
            assert!(
                !watcher_staged.exists(),
                "owned pre-install probe timeout must clean confined staging"
            );
            fs::write(&watcher_release, b"go").unwrap();
        });

        crate::updater::stop_before_worker_install_for_test();
        let res = legacy_worker::with_verified_target_manifest(verified, "1.5.0", || {
            crate::run_public_argv(
                ["update", "worker", "--job", &job_id].map(str::to_owned),
                |_| Ok(()),
            )
        });
        crate::updater::clear_worker_timeout_override_for_test();
        watcher.join().unwrap();
        assert!(
            res.unwrap_err().contains("is failed, expected queued"),
            "worker must observe its own timeout failure after probe finishes"
        );

        // Also verify deterministically that the hard timeout guard is already armed BEFORE
        // classification/manifest/network/lease work (using `after_no_journal_hook`).
        {
            let rig = ProductionBridgeRig::new();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let staged_bin = rig
                .config
                .join("update/jobs")
                .join(&rig.job_id)
                .join("herdr-mcp-candidate");
            let (verified, material) = rig.build_release_material(None);
            let clock2 = Arc::new(crate::updater::tests::VirtualWorkerTimeoutSignal::new(
                start_ms,
            ));
            let clock2_hook = Arc::clone(&clock2);
            let (exit_tx2, exit_rx2) = std::sync::mpsc::channel();
            let exit_rx2 = Mutex::new(exit_rx2);
            crate::updater::set_worker_timeout_override_for_test(
                crate::updater::WORKER_HARD_TIMEOUT,
                clock2,
                move |code| {
                    let _ = exit_tx2.send(code);
                },
            );
            let res2 = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: None,
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: None,
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: Some(Arc::new(move || {
                        clock2_hook.wait_until_armed();
                        clock2_hook.advance(crate::updater::WORKER_HARD_TIMEOUT);
                        let code = exit_rx2
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(2))
                            .expect("WorkerHardTimeoutGuard must already be armed before classification/manifest");
                        assert_eq!(code, crate::updater::WORKER_HARD_TIMEOUT_EXIT_CODE);
                    })),
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            );
            crate::updater::clear_worker_timeout_override_for_test();
            assert_eq!(res2.unwrap_err(), "legacy_bridge_refused:unknown_owner");
            let row2 = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row2.state, "queued");
            assert!(staged_bin.is_file());
        }
    }

    #[test]
    fn legacy_worker_chosen_confirmed_reconciles_job_row_on_reentry_and_surfaces_write_errors() {
        let _guard = crate::test_env::lock();

        let read_update_status_json = spawn_and_wait_update_status_json;

        // 1. Crash between persisting Chosen(edge_complete_confirmed=true) and reconciling the
        // job row -> direct same-job re-entry reconciles the row under lease without a second
        // program choice or Edge call, then subsequent re-entry refuses `program_already_chosen`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));
            let journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal["phase"], "chosen");
            assert_eq!(journal["edge_complete_confirmed"], true);
            let row_before = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_before.state, "queued");
            assert_eq!(row_before.worker_pid, Some(child_pid));

            let current_before = fs::symlink_metadata(rig.config.join("runtime/current")).unwrap();
            let plist_before = fs::metadata(&rig.plist).unwrap();

            let (res_reentry, stdout_reentry) =
                crate::updater::capture_json_output_for_test(|| {
                    legacy_worker::with_bridge_target_version("1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                });
            assert_eq!(res_reentry.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout_reentry);
            assert_eq!(parsed["job"], rig.job_id);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["edge_cas_completion"], "confirmed");
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let row_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_after.state, "program_chosen_pending_new_owner");
            assert_eq!(row_after.worker_pid, Some(child_pid));
            assert!(
                row_after
                    .detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("edge_complete=confirmed")
            );
            let status_view = read_update_status_json();
            assert_eq!(
                status_view["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );

            let current_after = fs::symlink_metadata(rig.config.join("runtime/current")).unwrap();
            let plist_after = fs::metadata(&rig.plist).unwrap();
            assert_eq!(
                std::os::unix::fs::MetadataExt::ino(&current_after),
                std::os::unix::fs::MetadataExt::ino(&current_before)
            );
            assert_eq!(
                std::os::unix::fs::MetadataExt::ino(&plist_after),
                std::os::unix::fs::MetadataExt::ino(&plist_before)
            );

            let err_second = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err_second,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
        }

        // 2. Same crash state between Chosen+confirmed and row reconcile recovered via 1.5
        // `recover_or_reject_active_update`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "queued"
            );

            let mut store = UpdateStore::open(&paths).unwrap();
            let (recovery, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::updater::recover_or_reject_active_update(&mut store, &paths)
                })
            });
            assert_eq!(
                recovery.unwrap(),
                crate::updater::ActiveUpdateRecovery::BridgeHandled(ExitCode::from(75))
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "program_chosen_pending_new_owner"
            );
            assert_eq!(
                read_update_status_json()["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );
            let err_after = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert_eq!(
                err_after,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
        }

        // 3. Injected final UPDATE failure (single-J1 `rowgap`): error is surfaced, not swallowed,
        // and clean rerun reconciles to terminal without re-calling Edge.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let db_conn =
                rusqlite::Connection::open(paths.config_dir.join("update/state.db")).unwrap();
            db_conn
                .execute_batch(
                    "CREATE TRIGGER fail_terminal BEFORE UPDATE OF state ON update_jobs
                     WHEN NEW.state='program_chosen_pending_new_owner'
                     BEGIN SELECT RAISE(ABORT,'fixture write failed'); END;",
                )
                .unwrap();

            let (verified, material) = rig.build_release_material(None);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.contains("fixture write failed"),
                "unexpected err: {err}"
            );
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "installing"
            );
            let journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal["edge_complete_confirmed"], true);

            db_conn
                .execute_batch("DROP TRIGGER fail_terminal;")
                .unwrap();
            drop(db_conn);

            let (res_rerun, stdout_rerun) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
            });
            assert_eq!(res_rerun.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_rerun)["edge_cas_completion"],
                "confirmed"
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            assert_eq!(
                read_update_status_json()["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );
        }

        // 4. Post-1c J2 final UPDATE failure (`j2rowgap`) + converge (`converge_j2_onto_chosen_j1`)
        // write error propagation and clean rerun recovery.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_claim");
            assert_eq!(status.code(), Some(76));

            let j2_id = format!("{}-retry", rig.job_id);
            {
                let store = UpdateStore::open(&paths).unwrap();
                let prev = store.update_job(&rig.job_id).unwrap().unwrap();
                store
                    .update_update_job(
                        &prev.job_id,
                        "failed",
                        Some("previous update worker is no longer running"),
                        None,
                        prev.updated_at + 1,
                    )
                    .unwrap();
                let _ = fs::remove_dir_all(paths.config_dir.join("update/jobs").join(&prev.job_id));
                let new_staged = paths
                    .config_dir
                    .join("update/jobs")
                    .join(&j2_id)
                    .join("herdr-mcp-candidate");
                fs::create_dir_all(new_staged.parent().unwrap()).unwrap();
                fs::write(&new_staged, &rig.target_bytes).unwrap();
                fs::set_permissions(&new_staged, fs::Permissions::from_mode(0o700)).unwrap();
                store
                    .create_update_job(&crate::updater_store::UpdateJobRecord {
                        job_id: j2_id.clone(),
                        version: "1.5.0".to_owned(),
                        target: PLATFORM.to_owned(),
                        asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                        sha256: sha256_bytes(&rig.target_bytes),
                        binary_path: new_staged.to_string_lossy().into_owned(),
                        state_schema_source: crate::state_store::SCHEMA_VERSION,
                        state_schema_target: crate::state_store::SCHEMA_VERSION,
                        state: "queued".to_owned(),
                        detail: Some("verified candidate staged".to_owned()),
                        worker_pid: None,
                        created_at: prev.created_at + 1,
                        updated_at: prev.created_at + 1,
                    })
                    .unwrap();
            }

            let db_conn =
                rusqlite::Connection::open(paths.config_dir.join("update/state.db")).unwrap();
            db_conn
                .execute_batch(
                    "CREATE TRIGGER halt_terminal BEFORE UPDATE OF state ON update_jobs
                     WHEN NEW.state='program_chosen_pending_new_owner'
                     BEGIN SELECT RAISE(ABORT,'terminal checkpoint'); END;",
                )
                .unwrap();

            let (verified, material) = rig.build_release_material(None);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let err_j2 = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &j2_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err_j2.contains("terminal checkpoint"),
                "unexpected err: {err_j2}"
            );
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "installing"
            );

            db_conn
                .execute_batch("DROP TRIGGER halt_terminal;")
                .unwrap();
            drop(db_conn);

            let (res_j2_clean, stdout_j2_clean) =
                crate::updater::capture_json_output_for_test(|| {
                    legacy_worker::with_bridge_target_version("1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                });
            assert_eq!(res_j2_clean.unwrap(), ExitCode::from(75));
            assert_eq!(parse_bridge_json(&stdout_j2_clean)["job"], j2_id);
            assert_eq!(state.lock().unwrap().consume_calls, 2);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "program_chosen_pending_new_owner"
            );
            assert_eq!(
                read_update_status_json()["runtime_outcome"],
                "program_chosen_pending_new_owner"
            );
        }

        // 5. J2 converge onto an existing Chosen+confirmed J1 when J1 row reconcile fails via
        // trigger: error is surfaced and J2 is NOT superseded yet; after dropping trigger, clean
        // rerun reconciles J1 and supersedes J2 with zero extra Edge calls.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));

            let j2_id = format!("{}-retry", rig.job_id);
            {
                let store = UpdateStore::open(&paths).unwrap();
                let prev = store.update_job(&rig.job_id).unwrap().unwrap();
                store
                    .update_update_job(
                        &prev.job_id,
                        "failed",
                        Some("previous update worker is no longer running"),
                        None,
                        prev.updated_at + 1,
                    )
                    .unwrap();
                let _ = fs::remove_dir_all(paths.config_dir.join("update/jobs").join(&prev.job_id));
                let new_staged = paths
                    .config_dir
                    .join("update/jobs")
                    .join(&j2_id)
                    .join("herdr-mcp-candidate");
                fs::create_dir_all(new_staged.parent().unwrap()).unwrap();
                fs::write(&new_staged, &rig.target_bytes).unwrap();
                fs::set_permissions(&new_staged, fs::Permissions::from_mode(0o700)).unwrap();
                store
                    .create_update_job(&crate::updater_store::UpdateJobRecord {
                        job_id: j2_id.clone(),
                        version: "1.5.0".to_owned(),
                        target: PLATFORM.to_owned(),
                        asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                        sha256: sha256_bytes(&rig.target_bytes),
                        binary_path: new_staged.to_string_lossy().into_owned(),
                        state_schema_source: crate::state_store::SCHEMA_VERSION,
                        state_schema_target: crate::state_store::SCHEMA_VERSION,
                        state: "queued".to_owned(),
                        detail: Some("verified candidate staged".to_owned()),
                        worker_pid: None,
                        created_at: prev.created_at + 1,
                        updated_at: prev.created_at + 1,
                    })
                    .unwrap();
            }

            let db_conn =
                rusqlite::Connection::open(paths.config_dir.join("update/state.db")).unwrap();
            db_conn
                .execute_batch(
                    "CREATE TRIGGER halt_j1_reconcile BEFORE UPDATE OF state ON update_jobs
                     WHEN NEW.state='program_chosen_pending_new_owner'
                     BEGIN SELECT RAISE(ABORT,'j1 reconcile failed'); END;",
                )
                .unwrap();

            let err_converge = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &j2_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_converge.contains("j1 reconcile failed"),
                "unexpected err: {err_converge}"
            );
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "queued"
            );

            db_conn
                .execute_batch("DROP TRIGGER halt_j1_reconcile;")
                .unwrap();
            drop(db_conn);

            let (res_converge, stdout_converge) =
                crate::updater::capture_json_output_for_test(|| {
                    legacy_worker::with_bridge_target_version("1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                });
            assert_eq!(res_converge.unwrap(), ExitCode::from(75));
            assert_eq!(parse_bridge_json(&stdout_converge)["job"], rig.job_id);
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "program_chosen_pending_new_owner"
            );
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &j2_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "superseded"
            );
            assert_eq!(read_update_status_json()["runtime_outcome"], "superseded");
        }

        // 6. `convergegap` and `supersedegap` with a real registered dead PID on J2 and a NEW
        // process retrying: both J1 and J2 end terminal with J2's original registered PID intact.
        for target_state in ["program_chosen_pending_new_owner", "superseded"] {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (j1_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));

            let j2_id = format!("{}-retry", rig.job_id);
            {
                let store = UpdateStore::open(&paths).unwrap();
                let prev = store.update_job(&rig.job_id).unwrap().unwrap();
                store
                    .update_update_job(
                        &prev.job_id,
                        "failed",
                        Some("previous update worker is no longer running"),
                        None,
                        prev.updated_at + 1,
                    )
                    .unwrap();
                let _ = fs::remove_dir_all(paths.config_dir.join("update/jobs").join(&prev.job_id));
                let new_staged = paths
                    .config_dir
                    .join("update/jobs")
                    .join(&j2_id)
                    .join("herdr-mcp-candidate");
                fs::create_dir_all(new_staged.parent().unwrap()).unwrap();
                fs::write(&new_staged, &rig.target_bytes).unwrap();
                fs::set_permissions(&new_staged, fs::Permissions::from_mode(0o700)).unwrap();
                store
                    .create_update_job(&crate::updater_store::UpdateJobRecord {
                        job_id: j2_id.clone(),
                        version: "1.5.0".to_owned(),
                        target: PLATFORM.to_owned(),
                        asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                        sha256: sha256_bytes(&rig.target_bytes),
                        binary_path: new_staged.to_string_lossy().into_owned(),
                        state_schema_source: crate::state_store::SCHEMA_VERSION,
                        state_schema_target: crate::state_store::SCHEMA_VERSION,
                        state: "queued".to_owned(),
                        detail: Some("verified candidate staged".to_owned()),
                        worker_pid: None,
                        created_at: prev.created_at + 1,
                        updated_at: prev.created_at + 1,
                    })
                    .unwrap();
            }

            let db_conn =
                rusqlite::Connection::open(paths.config_dir.join("update/state.db")).unwrap();
            db_conn
                .execute_batch(&format!(
                    "CREATE TRIGGER halt_gap BEFORE UPDATE OF state ON update_jobs
                     WHEN NEW.state='{target_state}'
                     BEGIN SELECT RAISE(ABORT,'gap checkpoint'); END;"
                ))
                .unwrap();

            let (child1_pid, status1, _out1, err1) =
                spawn_and_wait_public_worker_for_job(&paths, &j2_id, true);
            assert_eq!(status1.code(), Some(1), "stderr={err1}");
            assert!(err1.contains("gap checkpoint"), "unexpected stderr: {err1}");
            let j2_after_fail = UpdateStore::read_existing_job(&paths, &j2_id)
                .unwrap()
                .unwrap();
            assert_eq!(j2_after_fail.state, "queued");
            assert_eq!(j2_after_fail.worker_pid, Some(child1_pid));

            db_conn.execute_batch("DROP TRIGGER halt_gap;").unwrap();
            drop(db_conn);

            let (child2_pid, status2, out2, err2) =
                spawn_and_wait_public_worker_for_job(&paths, &j2_id, false);
            assert_ne!(child2_pid, child1_pid);
            assert_eq!(status2.code(), Some(75), "stderr={err2}");
            let parsed = parse_bridge_json(&out2);
            assert_eq!(parsed["job"], rig.job_id);
            assert_eq!(parsed["edge_cas_completion"], "confirmed");

            let j1_final = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            let j2_final = UpdateStore::read_existing_job(&paths, &j2_id)
                .unwrap()
                .unwrap();
            assert_eq!(j1_final.state, "program_chosen_pending_new_owner");
            assert_eq!(j1_final.worker_pid, Some(j1_pid));
            assert_eq!(j2_final.state, "superseded");
            assert_eq!(j2_final.worker_pid, Some(child1_pid));
            assert!(!paths.config_dir.join("update/jobs").join(&j2_id).exists());
            assert_eq!(read_update_status_json()["runtime_outcome"], "superseded");
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
        }

        // 7. Key failure path: J2 convergence refuses when queued J2 is owned by a LIVE foreign PID.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_j1_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));

            let mut live_foreign = Command::new("/bin/sleep").arg("30").spawn().unwrap();
            let live_pid = live_foreign.id();
            let j2_id = format!("{}-live", rig.job_id);
            {
                let store = UpdateStore::open(&paths).unwrap();
                let prev = store.update_job(&rig.job_id).unwrap().unwrap();
                store
                    .update_update_job(
                        &prev.job_id,
                        "failed",
                        Some("previous update worker is no longer running"),
                        None,
                        prev.updated_at + 1,
                    )
                    .unwrap();
                let new_staged = paths
                    .config_dir
                    .join("update/jobs")
                    .join(&j2_id)
                    .join("herdr-mcp-candidate");
                fs::create_dir_all(new_staged.parent().unwrap()).unwrap();
                fs::write(&new_staged, &rig.target_bytes).unwrap();
                fs::set_permissions(&new_staged, fs::Permissions::from_mode(0o700)).unwrap();
                store
                    .create_update_job(&crate::updater_store::UpdateJobRecord {
                        job_id: j2_id.clone(),
                        version: "1.5.0".to_owned(),
                        target: PLATFORM.to_owned(),
                        asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                        sha256: sha256_bytes(&rig.target_bytes),
                        binary_path: new_staged.to_string_lossy().into_owned(),
                        state_schema_source: crate::state_store::SCHEMA_VERSION,
                        state_schema_target: crate::state_store::SCHEMA_VERSION,
                        state: "queued".to_owned(),
                        detail: Some("verified candidate staged".to_owned()),
                        worker_pid: Some(live_pid),
                        created_at: prev.created_at + 1,
                        updated_at: prev.created_at + 1,
                    })
                    .unwrap();
            }

            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &j2_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            let _ = live_foreign.kill();
            let _ = live_foreign.wait();
            assert_eq!(err, "legacy_bridge_refused:previous_executor_alive");
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "failed"
            );
            let j2_row = UpdateStore::read_existing_job(&paths, &j2_id)
                .unwrap()
                .unwrap();
            assert_eq!(j2_row.state, "queued");
            assert_eq!(j2_row.worker_pid, Some(live_pid));
        }

        // 8. Stock "failed" overwrite rejection for `nullpid`, `wrongpid`, and `wrongdetail`.
        for case in ["nullpid", "wrongpid", "wrongdetail"] {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_j1_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_confirmed",
            );
            assert_eq!(status.code(), Some(80));

            let db_conn =
                rusqlite::Connection::open(paths.config_dir.join("update/state.db")).unwrap();
            let detail = if case == "wrongdetail" {
                "previous update worker is no longer running."
            } else {
                "previous update worker is no longer running"
            };
            let pid_sql: Option<i64> = match case {
                "nullpid" => None,
                "wrongpid" => Some(i64::from(owner_pid)),
                _ => Some(i64::from(_j1_pid)),
            };
            db_conn
                .execute(
                    "UPDATE update_jobs SET state='failed', detail=?1, worker_pid=?2 WHERE job_id=?3",
                    rusqlite::params![detail, pid_sql, &rig.job_id],
                )
                .unwrap();
            drop(db_conn);

            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err, "legacy_bridge_refused:conflicting_journal",
                "case={case}"
            );
            let row = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, "failed", "case={case}");
            if case == "nullpid" {
                assert_eq!(row.worker_pid, None);
            }
        }
    }

    #[test]
    fn legacy_worker_convergence_refuses_unrelated_same_version_different_digest_job() {
        let _guard = crate::test_env::lock();

        // Part 1: Valid Chosen J1 journal + unrelated ordinary queued jobs (same 1.5.0 version).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_j1_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
            assert_eq!(status.code(), Some(75));

            let journal_path = rig.config.join("update/bridge-tx/active.json");
            let journal_before = fs::read(&journal_path).unwrap();
            let journal_json: Value = serde_json::from_slice(&journal_before).unwrap();
            assert_eq!(journal_json["phase"], "chosen");
            assert_eq!(journal_json["edge_complete_confirmed"], true);
            let current_before = fs::read_link(rig.config.join("runtime/current")).unwrap();
            let plist_before = fs::read(&rig.plist).unwrap();
            let target_sha = sha256_bytes(&rig.target_bytes);
            let expected_asset = format!("herdr-mcp-1.5.0-{PLATFORM}");
            let store = UpdateStore::open(&paths).unwrap();
            let j1_before = store.update_job(&rig.job_id).unwrap().unwrap();
            assert_eq!(j1_before.state, "program_chosen_pending_new_owner");

            let alt_bytes = b"ordinary-unrelated-candidate-binary-v1.5.0";
            let alt_sha = sha256_bytes(alt_bytes);
            assert_ne!(alt_sha, target_sha);

            let cases = [
                (
                    "different_digest",
                    alt_sha.clone(),
                    expected_asset.clone(),
                    alt_bytes.as_slice(),
                ),
                (
                    "mismatched_staged_bytes",
                    target_sha.clone(),
                    expected_asset.clone(),
                    alt_bytes.as_slice(),
                ),
                (
                    "different_asset_name",
                    target_sha.clone(),
                    format!("herdr-mcp-1.5.0-alt-{PLATFORM}"),
                    rig.target_bytes.as_slice(),
                ),
            ];
            for (idx, (label, row_sha, row_asset, staged_bytes)) in cases.into_iter().enumerate() {
                let ord_id = format!("upd-17000001{idx:02}-101-{}", &row_sha[..8]);
                let ord_staged = paths
                    .config_dir
                    .join("update/jobs")
                    .join(&ord_id)
                    .join("herdr-mcp-candidate");
                fs::create_dir_all(ord_staged.parent().unwrap()).unwrap();
                fs::write(&ord_staged, staged_bytes).unwrap();
                fs::set_permissions(&ord_staged, fs::Permissions::from_mode(0o700)).unwrap();
                store
                    .create_update_job(&crate::updater_store::UpdateJobRecord {
                        job_id: ord_id.clone(),
                        version: "1.5.0".to_owned(),
                        target: PLATFORM.to_owned(),
                        asset_name: row_asset.clone(),
                        sha256: row_sha.clone(),
                        binary_path: ord_staged.to_string_lossy().into_owned(),
                        state_schema_source: crate::state_store::SCHEMA_VERSION,
                        state_schema_target: crate::state_store::SCHEMA_VERSION,
                        state: "queued".to_owned(),
                        detail: Some("verified candidate staged".to_owned()),
                        worker_pid: None,
                        created_at: j1_before.created_at + 10 + idx as i64,
                        updated_at: j1_before.created_at + 10 + idx as i64,
                    })
                    .unwrap();

                let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &ord_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
                .unwrap_err();
                assert_eq!(err, "legacy_bridge_refused:conflicting_journal", "{label}");

                let mut rec_store = UpdateStore::open(&paths).unwrap();
                let rec_err = legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::updater::recover_or_reject_active_update(&mut rec_store, &paths)
                })
                .unwrap_err();
                assert_eq!(
                    rec_err, "legacy_bridge_refused:conflicting_journal",
                    "{label}"
                );
                drop(rec_store);

                let ord_row = store.update_job(&ord_id).unwrap().unwrap();
                assert_eq!(ord_row.state, "queued", "{label}");
                assert_eq!(ord_row.worker_pid, None, "{label}");
                assert_eq!(ord_row.sha256, row_sha, "{label}");
                assert_eq!(ord_row.asset_name, row_asset, "{label}");
                assert!(ord_staged.is_file(), "{label}");
                assert_eq!(fs::read(&ord_staged).unwrap(), staged_bytes, "{label}");

                // Clean up this case's queued row before creating the next independent queued row.
                store
                    .update_update_job(
                        &ord_id,
                        "cancelled",
                        Some("test cleanup"),
                        None,
                        ord_row.updated_at + 1,
                    )
                    .unwrap();
            }

            assert_eq!(store.update_job(&rig.job_id).unwrap().unwrap(), j1_before);
            assert_eq!(fs::read(&journal_path).unwrap(), journal_before);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                current_before
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), plist_before);
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
        }

        // Part 2: Claimed-after-switch J1 journal + unrelated ordinary queued job (same 1.5.0 version).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (_j1_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_current");
            assert_eq!(status.code(), Some(77));

            let journal_path = rig.config.join("update/bridge-tx/active.json");
            let journal_before = fs::read(&journal_path).unwrap();
            let journal_json: Value = serde_json::from_slice(&journal_before).unwrap();
            assert_eq!(journal_json["phase"], "claimed");
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);

            let alt_bytes = b"ordinary-unrelated-candidate-binary-after-switch";
            let alt_sha = sha256_bytes(alt_bytes);
            let ord_id = format!("upd-1700000200-101-{}", &alt_sha[..8]);
            let ord_staged = paths
                .config_dir
                .join("update/jobs")
                .join(&ord_id)
                .join("herdr-mcp-candidate");
            fs::create_dir_all(ord_staged.parent().unwrap()).unwrap();
            fs::write(&ord_staged, alt_bytes).unwrap();
            fs::set_permissions(&ord_staged, fs::Permissions::from_mode(0o700)).unwrap();

            let mut store = UpdateStore::open(&paths).unwrap();
            let j1_initial = store.update_job(&rig.job_id).unwrap().unwrap();
            store
                .update_update_job(
                    &j1_initial.job_id,
                    "failed",
                    Some("previous update worker is no longer running"),
                    None,
                    j1_initial.updated_at + 1,
                )
                .unwrap();
            let j1_before = store.update_job(&rig.job_id).unwrap().unwrap();
            store
                .create_update_job(&crate::updater_store::UpdateJobRecord {
                    job_id: ord_id.clone(),
                    version: "1.5.0".to_owned(),
                    target: PLATFORM.to_owned(),
                    asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                    sha256: alt_sha.clone(),
                    binary_path: ord_staged.to_string_lossy().into_owned(),
                    state_schema_source: crate::state_store::SCHEMA_VERSION,
                    state_schema_target: crate::state_store::SCHEMA_VERSION,
                    state: "queued".to_owned(),
                    detail: Some("verified candidate staged".to_owned()),
                    worker_pid: None,
                    created_at: j1_before.created_at + 10,
                    updated_at: j1_before.created_at + 10,
                })
                .unwrap();

            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &ord_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:conflicting_journal");

            let rec_err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert_eq!(rec_err, "legacy_bridge_refused:conflicting_journal");

            let ord_row = store.update_job(&ord_id).unwrap().unwrap();
            assert_eq!(ord_row.state, "queued");
            assert_eq!(ord_row.worker_pid, None);
            assert!(ord_staged.is_file());
            assert_eq!(fs::read(&ord_staged).unwrap(), alt_bytes);
            assert_eq!(store.update_job(&rig.job_id).unwrap().unwrap(), j1_before);
            assert_eq!(fs::read(&journal_path).unwrap(), journal_before);
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);
        }
    }

    fn write_app_tx_fixture(
        tx_dir: &Path,
        tx_id: &str,
        state: &str,
        cutover_committed: bool,
        rename_stage: &str,
        write_pointer: bool,
        pointer_cutover_committed: bool,
    ) {
        fs::create_dir_all(tx_dir).unwrap();
        let journal_file = format!("{tx_id}.json");
        let journal = json!({
            "schema_version": 1,
            "transaction_id": tx_id,
            "kind": "update",
            "state": state,
            "cutover_committed": cutover_committed,
            "from_layout": "single_host_app_v1",
            "to_layout": "single_host_app_v1",
            "app_bundle": {
                "app_path": "/tmp/Herdr MCP.app",
                "new_bundle_sha256": "a".repeat(64),
                "new_generation_id": "rust-aaaaaaaaaaaaaaaa",
                "signing_certificate_fingerprint": "b".repeat(64),
                "signing_designated_requirement": "identifier \"dev.herdr.mcp\"",
                "rename_stage": rename_stage,
            },
            "created_at_ms": 1_700_000_000_000_u64,
            "updated_at_ms": 1_700_000_001_000_u64,
        });
        fs::write(
            tx_dir.join(&journal_file),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
        if write_pointer {
            let pointer = json!({
                "schema_version": 1,
                "transaction_id": tx_id,
                "journal_file": journal_file,
                "cutover_committed": pointer_cutover_committed,
            });
            fs::write(
                tx_dir.join("active.json"),
                serde_json::to_vec_pretty(&pointer).unwrap(),
            )
            .unwrap();
        }
    }

    #[test]
    fn legacy_worker_refuses_real_app_tx_before_consume_and_under_lease() {
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let on_consume: OnConsumeCallback = Arc::new(Mutex::new(None));
        let origin = spawn_fake_edge_cas_server_with_on_consume(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
            Some(Arc::clone(&on_consume)),
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        let real_tx_dir = rig.config.join("runtime/app-transactions");
        let before_update = snapshot_dir_tree(&rig.config.join("update"));
        let before_ledger = ledger_snapshot(&rig.config);

        let run_bridge = |trace: Arc<Mutex<Vec<&'static str>>>| {
            let (verified, material) = rig.build_release_material(None);
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client.clone()),
                    crash_point: None,
                    step_trace: trace,
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        };

        // Subcase A: pointered in_progress app-tx under config/runtime/app-transactions refuses before consume.
        {
            write_app_tx_fixture(
                &real_tx_dir,
                "aptx-1700000000-0001",
                "in_progress",
                false,
                "bootstrapped",
                true,
                false,
            );
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(*trace.lock().unwrap(), vec!["local_observe"]);
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert!(!rig.helper_marker.exists());
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            rig.assert_untouched_sidecars();
        }

        // Subcase B: pointer-less unfinished in_progress journal under config/runtime/app-transactions refuses before consume.
        {
            fs::remove_dir_all(&real_tx_dir).unwrap();
            write_app_tx_fixture(
                &real_tx_dir,
                "aptx-1700000000-0002",
                "in_progress",
                false,
                "bootstrapped",
                false,
                false,
            );
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(*trace.lock().unwrap(), vec!["local_observe"]);
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Subcase C: released-lease recovery_failed journal + pointer under config/runtime/app-transactions refuses before consume.
        {
            fs::remove_dir_all(&real_tx_dir).unwrap();
            write_app_tx_fixture(
                &real_tx_dir,
                "aptx-1700000000-0003",
                "recovery_failed",
                false,
                "bootstrapped",
                true,
                false,
            );
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(*trace.lock().unwrap(), vec!["local_observe"]);
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Subcase D: released-lease recovery_failed injected during edge_consume -> passes preflight and
        // ServiceMutationLease::acquire's precheck_orphan_before_lease, must refuse under the lease.
        {
            fs::remove_dir_all(&real_tx_dir).unwrap();
            {
                let mut guard = state.lock().unwrap();
                guard.records.clear();
                guard.consume_calls = 0;
                guard.complete_calls = 0;
            }
            let tx_dir_hook = real_tx_dir.clone();
            *on_consume.lock().unwrap() = Some(Box::new(move || {
                write_app_tx_fixture(
                    &tx_dir_hook,
                    "aptx-1700000000-0004",
                    "recovery_failed",
                    false,
                    "bootstrapped",
                    true,
                    false,
                );
            }));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            *on_consume.lock().unwrap() = None;
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(
                *trace.lock().unwrap(),
                vec![
                    "local_observe",
                    "dual_qualify",
                    "credential_read",
                    "edge_consume",
                    "lease_recheck",
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            rig.assert_untouched_sidecars();
        }

        // Subcase E: real pointered in_progress with cutover_committed=true (pointer_cutover_committed=false)
        // injected during edge_consume -> passes precheck_orphan_before_lease, must refuse under the lease.
        {
            fs::remove_dir_all(&real_tx_dir).unwrap();
            {
                let mut guard = state.lock().unwrap();
                guard.records.clear();
                guard.consume_calls = 0;
                guard.complete_calls = 0;
            }
            let tx_dir_hook = real_tx_dir.clone();
            *on_consume.lock().unwrap() = Some(Box::new(move || {
                write_app_tx_fixture(
                    &tx_dir_hook,
                    "aptx-1700000000-0005",
                    "in_progress",
                    true,
                    "committed",
                    true,
                    false,
                );
            }));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            *on_consume.lock().unwrap() = None;
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(
                *trace.lock().unwrap(),
                vec![
                    "local_observe",
                    "dual_qualify",
                    "credential_read",
                    "edge_consume",
                    "lease_recheck",
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            rig.assert_untouched_sidecars();
        }

        // Subcase F: corrupt active.json under config/runtime/app-transactions refuses before consume.
        {
            fs::remove_dir_all(&real_tx_dir).unwrap();
            fs::create_dir_all(&real_tx_dir).unwrap();
            fs::write(real_tx_dir.join("active.json"), b"{corrupt").unwrap();
            {
                let mut guard = state.lock().unwrap();
                guard.records.clear();
                guard.consume_calls = 0;
                guard.complete_calls = 0;
            }
            let trace = Arc::new(Mutex::new(Vec::new()));
            let err = run_bridge(Arc::clone(&trace)).unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:conflicting_transaction");
            assert_eq!(*trace.lock().unwrap(), vec!["local_observe"]);
            assert_eq!(state.lock().unwrap().consume_calls, 0);
            assert_eq!(snapshot_dir_tree(&rig.config.join("update")), before_update);
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }
    }

    #[test]
    fn legacy_worker_ignores_stray_pointer_in_legacy_app_transactions_dir() {
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        // Stray pointer + journal in the OLD wrong directory config/app-transactions;
        // real config/runtime/app-transactions does not exist.
        write_app_tx_fixture(
            &rig.config.join("app-transactions"),
            "aptx-1700000000-9999",
            "in_progress",
            false,
            "bootstrapped",
            true,
            false,
        );
        assert!(!rig.config.join("runtime/app-transactions").exists());

        let (verified, material) = rig.build_release_material(None);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let exit = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version: rig.target_version.clone(),
                target_manifest: verified,
                owner_pid: Some(owner_pid),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point: None,
                step_trace: Arc::clone(&trace),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        )
        .unwrap();
        assert_eq!(exit, ExitCode::from(75));
        assert_eq!(state.lock().unwrap().consume_calls, 1);
        assert_eq!(state.lock().unwrap().complete_calls, 1);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        rig.assert_untouched_sidecars();
    }

    #[test]
    fn legacy_worker_production_bridge_accepts_1_5_1_and_refuses_non_1_5_or_mismatch() {
        let _guard = crate::test_env::lock();

        // 1. Valid 1.5.1 and 1.6.0 manifests + qualification + job are bridged end-to-end (exit 75).
        for bridge_ver in ["1.5.1", "1.6.0"] {
            let rig = ProductionBridgeRig::new_for_version(bridge_ver);
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res, stdout) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: bridge_ver.to_owned(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            let parsed = parse_bridge_json(&stdout);
            assert_eq!(parsed["job"], rig.job_id);
            assert_eq!(parsed["state"], "program_chosen_pending_new_owner");
            assert_eq!(parsed["edge_cas_completion"], "confirmed");

            let journal: Value = serde_json::from_slice(
                &fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(journal["target_version"], bridge_ver);
            assert_eq!(
                journal["target_asset_name"],
                format!("herdr-mcp-{bridge_ver}-{PLATFORM}")
            );
            assert_eq!(journal["phase"], "chosen");
            let row = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, "program_chosen_pending_new_owner");
            assert_eq!(row.version, bridge_ver);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            rig.assert_untouched_sidecars();
        }

        // 2. Compiled non-bridge (1.4.1), 1.7.0, and mismatched job-vs-manifest versions all refuse.
        for (case, job_ver, manifest_ver, binary_ver) in [
            (
                "compiled_1_4_1_binary",
                "1.4.1",
                "1.4.1",
                crate::updater::legacy_pair::compiled_bridge_target_version(),
            ),
            ("non_bridge_1_7_0", "1.7.0", "1.7.0", "1.7.0"),
            ("job_manifest_mismatch", "1.5.0", "1.5.1", "1.5.1"),
            ("manifest_binary_mismatch", "1.5.1", "1.5.1", "1.5.0"),
        ] {
            let rig = ProductionBridgeRig::new_for_version(job_ver);
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let before_update = snapshot_dir_tree(&rig.config.join("update"));
            let (verified, material) = build_test_release_material_for_version(
                manifest_ver,
                &rig.source_bytes,
                &rig.target_bytes,
                None,
            );
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: binary_ver.to_owned(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err, "legacy_bridge_refused:attempt", "case={case}");
            assert_eq!(state.lock().unwrap().consume_calls, 0, "case={case}");
            assert_eq!(
                snapshot_dir_tree(&rig.config.join("update")),
                before_update,
                "case={case}"
            );
        }
    }

    #[test]
    fn legacy_worker_missing_journal_target_version_only_converges_with_1_5_0() {
        let _guard = crate::test_env::lock();

        let rig = ProductionBridgeRig::new_for_version("1.5.0");
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let (_j1_pid, status) =
            spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "run_to_completion");
        assert_eq!(status.code(), Some(75));

        // Strip `target_version` from active.json to simulate a historical pre-field 1.5.0 journal.
        let journal_path = rig.config.join("update/bridge-tx/active.json");
        let mut journal: legacy_worker::BridgeProgramTxJournal =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        journal.target_version = None;
        legacy_worker::write_bridge_journal(&journal_path, &journal).unwrap();

        let j2_151_id = format!("{}-retry-151", rig.job_id);
        let j2_151_staged = paths
            .config_dir
            .join("update/jobs")
            .join(&j2_151_id)
            .join("herdr-mcp-candidate");
        fs::create_dir_all(j2_151_staged.parent().unwrap()).unwrap();
        fs::write(&j2_151_staged, &rig.target_bytes).unwrap();
        fs::set_permissions(&j2_151_staged, fs::Permissions::from_mode(0o700)).unwrap();
        {
            let store = UpdateStore::open(&paths).unwrap();
            let prev = store.update_job(&rig.job_id).unwrap().unwrap();
            store
                .update_update_job(
                    &prev.job_id,
                    "failed",
                    Some("previous update worker is no longer running"),
                    None,
                    prev.updated_at + 1,
                )
                .unwrap();
            let _ = fs::remove_dir_all(paths.config_dir.join("update/jobs").join(&prev.job_id));
            store
                .create_update_job(&crate::updater_store::UpdateJobRecord {
                    job_id: j2_151_id.clone(),
                    version: "1.5.1".to_owned(),
                    target: PLATFORM.to_owned(),
                    asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                    sha256: sha256_bytes(&rig.target_bytes),
                    binary_path: j2_151_staged.to_string_lossy().into_owned(),
                    state_schema_source: crate::state_store::SCHEMA_VERSION,
                    state_schema_target: crate::state_store::SCHEMA_VERSION,
                    state: "queued".to_owned(),
                    detail: Some("verified candidate staged".to_owned()),
                    worker_pid: None,
                    created_at: prev.created_at + 1,
                    updated_at: prev.created_at + 1,
                })
                .unwrap();
        }

        // A 1.5.1 binary cannot adopt a missing-target_version journal, even with a 1.5.1 job.
        let err_151 = legacy_worker::with_bridge_target_version("1.5.1", || {
            crate::run_public_argv(
                ["update", "worker", "--job", &j2_151_id].map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert_eq!(err_151, "legacy_bridge_refused:conflicting_journal");

        // A 1.5.0 binary refuses a 1.5.1 job against the missing-target_version journal.
        let err_150_mismatch = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(
                ["update", "worker", "--job", &j2_151_id].map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert_eq!(
            err_150_mismatch,
            "legacy_bridge_refused:conflicting_journal"
        );

        // Retarget J2 to 1.5.0 and verify only 1.5.0 converges (not 1.5.1).
        let j2_150_id = format!("{}-retry-150", rig.job_id);
        let j2_150_staged = paths
            .config_dir
            .join("update/jobs")
            .join(&j2_150_id)
            .join("herdr-mcp-candidate");
        fs::create_dir_all(j2_150_staged.parent().unwrap()).unwrap();
        fs::write(&j2_150_staged, &rig.target_bytes).unwrap();
        fs::set_permissions(&j2_150_staged, fs::Permissions::from_mode(0o700)).unwrap();
        {
            let store = UpdateStore::open(&paths).unwrap();
            let j1_now = store.update_job(&rig.job_id).unwrap().unwrap();
            let j2_151_now = store.update_job(&j2_151_id).unwrap().unwrap();
            store
                .update_update_job(
                    &j2_151_id,
                    "cancelled",
                    Some("test cleanup"),
                    None,
                    j2_151_now.updated_at + 1,
                )
                .unwrap();
            store
                .create_update_job(&crate::updater_store::UpdateJobRecord {
                    job_id: j2_150_id.clone(),
                    version: "1.5.0".to_owned(),
                    target: PLATFORM.to_owned(),
                    asset_name: format!("herdr-mcp-1.5.0-{PLATFORM}"),
                    sha256: sha256_bytes(&rig.target_bytes),
                    binary_path: j2_150_staged.to_string_lossy().into_owned(),
                    state_schema_source: crate::state_store::SCHEMA_VERSION,
                    state_schema_target: crate::state_store::SCHEMA_VERSION,
                    state: "queued".to_owned(),
                    detail: Some("verified candidate staged".to_owned()),
                    worker_pid: None,
                    created_at: j1_now.created_at + 2,
                    updated_at: j1_now.created_at + 2,
                })
                .unwrap();
        }

        let err_151_on_150_job = legacy_worker::with_bridge_target_version("1.5.1", || {
            crate::run_public_argv(
                ["update", "worker", "--job", &j2_150_id].map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert_eq!(
            err_151_on_150_job,
            "legacy_bridge_refused:conflicting_journal"
        );

        let (res_150, stdout_150) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &j2_150_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(res_150.unwrap(), ExitCode::from(75));
        assert_eq!(parse_bridge_json(&stdout_150)["job"], rig.job_id);
        assert_eq!(
            UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap()
                .state,
            "program_chosen_pending_new_owner"
        );
        assert_eq!(
            UpdateStore::read_existing_job(&paths, &j2_150_id)
                .unwrap()
                .unwrap()
                .state,
            "superseded"
        );
    }

    #[test]
    fn legacy_worker_parse_launchd_print_job_state_and_not_found_detection() {
        let running = "\
gui/501/dev.herdr-mcp.server = {
\tactive count = 1
\tstate = running
\tpid = 4242
\tenvironment = {
\t\tHERDR_MCP_CONFIG_DIR => /Users/alice/.config/herdr-mcp
\t\tHERDR_MCP_RUNTIME_GENERATION => rust-0123456789abcdef
\t}
}";
        let parsed = parse_launchd_print_job_state(running);
        assert!(parsed.loaded);
        assert!(parsed.running);
        assert_eq!(parsed.pid, Some(4242));
        assert_eq!(
            parsed.loaded_generation.as_deref(),
            Some("rust-0123456789abcdef")
        );

        let waiting = "state = waiting\nenvironment = {\n\tHERDR_MCP_RUNTIME_GENERATION => rust-fedcba9876543210\n}";
        let parsed_waiting = parse_launchd_print_job_state(waiting);
        assert!(parsed_waiting.loaded);
        assert!(!parsed_waiting.running);
        assert_eq!(parsed_waiting.pid, None);
        assert_eq!(
            parsed_waiting.loaded_generation.as_deref(),
            Some("rust-fedcba9876543210")
        );

        let label = crate::instance::DEFAULT_SERVICE_LABEL;
        assert!(is_launchd_print_not_found_detail(
            "Could not find service \"dev.herdr-mcp.server\" in domain for user gui: 501",
            label,
            501
        ));
        assert!(is_launchd_print_not_found_detail(
            "Could not find service \"dev.herdr-mcp.server\" in domain for uid: 501",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "Could not find service \"dev.herdr-mcp.other\" in domain for user gui: 501",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "Could not find service \"dev.herdr-mcp.server\" in domain for user gui: 502",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "Could not find domain for user gui: 501",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "service not found",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "No such process",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail(
            "Operation not permitted",
            label,
            501
        ));
        assert!(!is_launchd_print_not_found_detail("timed out", label, 501));

        assert!(is_launchd_bootout_not_found_detail(
            "Boot-out failed: 3: No such process",
            label,
            501
        ));
        assert!(is_launchd_bootout_not_found_detail(
            "Could not find service \"dev.herdr-mcp.server\" in domain for user gui: 501",
            label,
            501
        ));
        assert!(!is_launchd_bootout_not_found_detail(
            "Boot-out failed: 1: Operation not permitted",
            label,
            501
        ));
        assert!(!is_launchd_bootout_not_found_detail(
            "generic not found error",
            label,
            501
        ));
    }

    #[test]
    fn legacy_worker_launchd_handoff_stops_old_owner_and_admits_new_owner_after_durable_choice() {
        let _guard = crate::test_env::lock();
        let rig = ProductionBridgeRig::new();
        let gen_a_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.gen_a)
            .join("herdr-mcp");
        let old_child = ChildGuard(
            Command::new(&gen_a_bin)
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let old_pid = old_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
        let owner_launchd_pid = Arc::new(Mutex::new(Some(old_pid)));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        struct RealProcessFakeLaunchd {
            config_dir: PathBuf,
            gen_a: String,
            gen_b: String,
            old_owner: Mutex<Option<ChildGuard>>,
            loaded: Mutex<bool>,
            pid: Arc<Mutex<Option<libc::pid_t>>>,
            loaded_generation: Mutex<Option<String>>,
            events: Arc<Mutex<Vec<String>>>,
        }

        impl BridgeLaunchdOps for RealProcessFakeLaunchd {
            fn inspect_job(&self, label: &str) -> Result<BridgeLaunchdJobState, String> {
                assert_eq!(label, crate::instance::DEFAULT_SERVICE_LABEL);
                let loaded = *self.loaded.lock().unwrap();
                let pid = *self.pid.lock().unwrap();
                Ok(BridgeLaunchdJobState {
                    loaded,
                    running: loaded && pid.is_some(),
                    pid,
                    loaded_generation: self.loaded_generation.lock().unwrap().clone(),
                })
            }

            fn bootout(
                &self,
                label: &str,
                on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                assert_eq!(label, crate::instance::DEFAULT_SERVICE_LABEL);
                // Handoff must hold `ServiceMutationLease` (suppressing health-watchdog)
                // and must only stop the old owner AFTER durable `Chosen` + `current`/plist switch.
                let lease_err =
                    crate::service_manager::ServiceMutationLease::acquire(&self.config_dir)
                        .err()
                        .expect("ServiceMutationLease must be held during bootout");
                assert!(
                    lease_err.contains("another service mutation is in progress"),
                    "unexpected lease error: {lease_err}"
                );
                let journal = read_existing_bridge_journal(&self.config_dir)
                    .unwrap()
                    .expect("journal must exist before bootout");
                assert_eq!(journal.phase, BridgeTxPhase::Chosen);
                assert!(journal.edge_complete_confirmed);
                assert!(!journal.business_admitted);
                assert_eq!(
                    fs::read_link(self.config_dir.join("runtime/current")).unwrap(),
                    Path::new("generations").join(&self.gen_b)
                );

                let current_pid = *self.pid.lock().unwrap();
                if let Some(pid) = current_pid {
                    on_observed_pid(pid).map_err(legacy_worker::LaunchdOpError::Unknown)?;
                }
                self.events.lock().unwrap().push(format!("bootout:{label}"));
                if let Some(mut child) = self.old_owner.lock().unwrap().take() {
                    let _ = child.0.kill();
                    let _ = child.0.wait();
                }
                *self.loaded.lock().unwrap() = false;
                *self.pid.lock().unwrap() = None;
                *self.loaded_generation.lock().unwrap() = None;
                Ok(())
            }

            fn wait_owner_exited(
                &self,
                pid: u32,
                _start_sec: Option<u64>,
                _start_usec: Option<u64>,
            ) -> Result<(), String> {
                // Verify real OS process exit via `platform_observe_macos::observe_pid`.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    match crate::platform_observe_macos::observe_pid(pid as libc::pid_t) {
                        Err(crate::platform_observe_macos::ObserveError::ProcessGone) => {
                            self.events
                                .lock()
                                .unwrap()
                                .push(format!("wait_owner_exited:{pid}"));
                            return Ok(());
                        }
                        _ if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        other => {
                            return Err(format!("old owner {pid} did not exit: {other:?}"));
                        }
                    }
                }
            }

            fn bootstrap(
                &self,
                plist: &Path,
                label: &str,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                assert_eq!(label, crate::instance::DEFAULT_SERVICE_LABEL);
                let lease_err =
                    crate::service_manager::ServiceMutationLease::acquire(&self.config_dir)
                        .err()
                        .expect("ServiceMutationLease must be held during bootstrap");
                assert!(lease_err.contains("another service mutation is in progress"));
                let plist_gen = read_plist_runtime_generation(plist)
                    .map_err(legacy_worker::LaunchdOpError::Failed)?;
                assert_eq!(plist_gen.as_deref(), Some(self.gen_b.as_str()));
                assert_ne!(plist_gen.as_deref(), Some(self.gen_a.as_str()));
                self.events.lock().unwrap().push(format!(
                    "bootstrap:{label}:{}",
                    plist_gen.as_deref().unwrap_or("missing")
                ));
                *self.loaded.lock().unwrap() = true;
                *self.pid.lock().unwrap() = Some(std::process::id() as libc::pid_t);
                *self.loaded_generation.lock().unwrap() = plist_gen;
                Ok(())
            }
        }

        let fake_launchd = Arc::new(RealProcessFakeLaunchd {
            config_dir: rig.config.clone(),
            gen_a: rig.gen_a.clone(),
            gen_b: rig.gen_b.clone(),
            old_owner: Mutex::new(Some(old_child)),
            loaded: Mutex::new(true),
            pid: Arc::clone(&owner_launchd_pid),
            loaded_generation: Mutex::new(Some(rig.gen_a.clone())),
            events: Arc::clone(&events),
        });

        let (verified, material) = rig.build_release_material(None);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (result, stdout) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(old_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::clone(&trace),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: Some(Arc::clone(&fake_launchd) as Arc<dyn BridgeLaunchdOps>),
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        });
        assert_eq!(result.unwrap(), ExitCode::from(75));
        assert_eq!(
            parse_bridge_json(&stdout)["state"],
            "program_chosen_pending_new_owner"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                format!("wait_owner_exited:{old_pid}"),
                format!(
                    "bootstrap:{}:{}",
                    crate::instance::DEFAULT_SERVICE_LABEL,
                    rig.gen_b
                ),
            ]
        );
        assert_eq!(
            trace.lock().unwrap().last().copied(),
            Some("launchd_handoff")
        );

        // Lease must be released before exit 75 so the new owner can acquire it immediately.
        drop(
            crate::service_manager::ServiceMutationLease::acquire(&rig.config)
                .expect("ServiceMutationLease must be released after handoff"),
        );

        // Sidecars (Link, broker) untouched; no extra LaunchAgents touched.
        rig.assert_untouched_sidecars();
        assert!(
            !rig.config
                .parent()
                .unwrap()
                .join("home/Library/LaunchAgents/dev.herdr-mcp.herdr-supervisor.plist")
                .exists()
        );

        // Now simulate the newly bootstrapped 1.5 owner starting up and admitting business.
        let owner_steps = Arc::new(Mutex::new(Vec::new()));
        let owner_hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some(rig.target_version.clone()),
            launchd_pid: Arc::clone(&owner_launchd_pid),
            match_self_vnode_to_target: true,
            cas_client_override: None,
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: true,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::clone(&owner_steps),
            finalization_done_tx: Mutex::new(None),
        });
        let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
            .expect("new owner takeover must succeed after handoff")
            .expect("active bridge journal must admit takeover");

        let confirmed_journal = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert_eq!(confirmed_journal.phase, BridgeTxPhase::OwnerConfirmed);
        assert!(confirmed_journal.business_admitted);
        assert_eq!(
            confirmed_journal.confirmed_owner_pid,
            Some(std::process::id())
        );

        // Open the same business store after OwnerConfirmed and verify ACKs survive.
        let new_owner_store =
            crate::state_store::StateStore::open_in_dir(&rig.config, "state").unwrap();
        new_owner_store
            .record_service_event(
                "joined_bridge_ack",
                "post-takeover",
                None,
                300,
                Some("v150"),
            )
            .unwrap();
        let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
        assert_eq!(store_meta_before.dev(), store_meta_after.dev());
        assert_eq!(store_meta_before.ino(), store_meta_after.ino());
        assert_eq!(ack_count(&rig.config, "pre-worker"), 1);
        assert_eq!(ack_count(&rig.config, "post-takeover"), 1);
        let _ = takeover;
    }

    #[test]
    fn legacy_worker_launchd_handoff_failure_restores_program_only_without_touching_business_store()
    {
        let _guard = crate::test_env::lock();

        // Subcase A: `bootout` fails -> program config restored (`current` + plist -> source),
        // no `bootstrap` called, `state.db` and sidecars 100% untouched.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let before_ledger = ledger_snapshot(&rig.config);
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();

            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootout = true;
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected error: {err}"
            );

            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert!(!rig.config.join("update/bridge-tx/active.json").exists());
            let retired_entries: Vec<_> = fs::read_dir(rig.config.join("update/bridge-tx/retired"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                retired_entries
                    .iter()
                    .any(|name| name.contains("handoff-restored")),
                "expected handoff-restored archive, got {retired_entries:?}"
            );

            let disk_state = rig.fake_launchd.read_state().unwrap();
            assert!(disk_state.loaded);
            assert_eq!(
                disk_state.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert_eq!(
                disk_state.events,
                vec![format!(
                    "bootout:{}",
                    crate::instance::DEFAULT_SERVICE_LABEL
                )]
            );

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let job = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job.state, "failed");
            assert!(
                job.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("program config restored")),
                "unexpected job detail: {:?}",
                job.detail
            );

            // Business store & sidecars untouched; independent writer continues ACKing.
            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            rig.assert_untouched_sidecars();
            rig.writer
                .record_service_event(
                    "joined_bridge_ack",
                    "post-bootout-fail",
                    None,
                    200,
                    Some("v141"),
                )
                .unwrap();
            assert_eq!(ack_count(&rig.config, "pre-worker"), 1);
            assert_eq!(ack_count(&rig.config, "post-bootout-fail"), 1);
        }

        // Subcase B: `bootout` succeeds and target `bootstrap` fails -> program config restored
        // to `gen_a` AND source plist re-bootstrapped so source owner resumes; `state.db` untouched.
        // Uses real child process observation to prove old owner actually exited before re-bootstrap.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let before_ledger = ledger_snapshot(&rig.config);
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();

            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected error: {err}"
            );

            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert!(!rig.config.join("update/bridge-tx/active.json").exists());

            let disk_state = rig.fake_launchd.read_state().unwrap();
            assert!(disk_state.loaded);
            assert_eq!(
                disk_state.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert_eq!(
                disk_state.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_b
                    ),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_a
                    ),
                ]
            );

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let job = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job.state, "failed");
            assert!(
                job.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("source_reloaded=true")),
                "unexpected job detail: {:?}",
                job.detail
            );

            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            rig.assert_untouched_sidecars();
            rig.writer
                .record_service_event(
                    "joined_bridge_ack",
                    "post-bootstrap-fail",
                    None,
                    200,
                    Some("v141"),
                )
                .unwrap();
            assert_eq!(ack_count(&rig.config, "pre-worker"), 1);
            assert_eq!(ack_count(&rig.config, "post-bootstrap-fail"), 1);
        }
    }

    #[test]
    fn legacy_worker_launchd_handoff_crash_windows_converge_without_double_admission() {
        let _guard = crate::test_env::lock();

        // Subcase A (W3): Crash after `reconcile_chosen_job_row`, before `launchd_handoff`.
        // Direct re-entry performs the pending `bootout` + `bootstrap` without a second
        // Edge consume/choice, exits 75, and subsequent re-entry refuses `program_already_chosen`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_row_reconcile",
            );
            assert_eq!(status.code(), Some(82));
            let disk_before = rig.fake_launchd.read_state().unwrap();
            assert!(disk_before.loaded);
            assert_eq!(
                disk_before.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(disk_before.events.is_empty());

            let (res_reentry, stdout_reentry) =
                crate::updater::capture_json_output_for_test(|| {
                    legacy_worker::with_bridge_target_version("1.5.0", || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    })
                });
            assert_eq!(res_reentry.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_reentry)["state"],
                "program_chosen_pending_new_owner"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert_eq!(
                disk_after.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_b
                    ),
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let err_second = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err_second,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
            assert_eq!(
                rig.fake_launchd.read_state().unwrap().events,
                disk_after.events
            );

            // When `handoff_completed` is true and `OwnerConfirmed` has NOT been recorded yet,
            // unloading the target owner before takeover triggers lease-checked source restore
            // (never re-bootstrapping `gen_b`, never sticking at `program_already_chosen`, and
            // keeping `state.db` untouched).
            {
                let mut unloaded = rig.fake_launchd.read_state().unwrap();
                unloaded.loaded = false;
                unloaded.pid = None;
                unloaded.loaded_generation = None;
                rig.fake_launchd.write_state(&unloaded).unwrap();
            }
            let err_unloaded = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_unloaded.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unloaded unconfirmed target must converge back to source, got: {err_unloaded}"
            );
            let disk_restored = rig.fake_launchd.read_state().unwrap();
            assert!(disk_restored.loaded && disk_restored.running);
            assert_eq!(
                disk_restored.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert_eq!(
                disk_restored
                    .events
                    .iter()
                    .filter(|e| *e
                        == &format!(
                            "bootstrap:{}:{}",
                            crate::instance::DEFAULT_SERVICE_LABEL,
                            rig.gen_b
                        ))
                    .count(),
                1,
                "target generation must never be re-bootstrapped on unconfirmed post-handoff failure"
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
        }

        // Subcase B (W4): Crash after `bootout`, before `bootstrap`.
        // Next run sees `loaded == false`, waits for old owner exit if needed, bootstraps target
        // directly without re-running `bootout`, exits 75, and next re-entry refuses.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));
            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_mid.loaded);
            assert_eq!(
                disk_mid.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                ]
            );

            let (res_reentry, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
            });
            assert_eq!(res_reentry.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert_eq!(
                disk_after.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_b
                    ),
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);

            let err_second = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert_eq!(
                err_second,
                "legacy_bridge_refused:uncertain_commit:program_already_chosen"
            );
        }
    }

    #[test]
    fn legacy_worker_launchd_handoff_restore_survives_both_crash_orders() {
        let _guard = crate::test_env::lock();

        // Crash Order 1: `FailRestoreJobRowUpdate` -> `active.json` MUST NOT be archived,
        // `handoff_restore_reason` is persisted, error is NOT dropped, job row remains
        // `program_chosen_pending_new_owner`, and re-entry finishes row update + archive.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: Some(legacy_worker::BridgeCrashPoint::FailRestoreJobRowUpdate),
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.contains("job_row_update_failed"),
                "unexpected error: {err}"
            );
            let active_journal = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("active.json must be preserved when job row update fails");
            assert!(active_journal.handoff_restore_reason.is_some());
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let row_mid = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_mid.state, "installing");

            // Re-entry finishes updating the job row to `failed` and archives `active.json`.
            let err_reentry = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_reentry.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected re-entry error: {err_reentry}"
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            let row_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_after.state, "failed");
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
        }

        // Crash Order 2: `FailAfterRestoreJobRowBeforeArchive` -> job row IS durably `failed`,
        // `active.json` remains with `handoff_restore_reason`, owner takeover refuses, and
        // re-entry archives `active.json` cleanly while keeping `gen_a` loaded and row `failed`.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: Some(
                        legacy_worker::BridgeCrashPoint::FailAfterRestoreJobRowBeforeArchive,
                    ),
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.contains("simulated_crash_after_restore_row_before_archive"),
                "unexpected error: {err}"
            );
            let active_journal = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("active.json must remain before archive completes");
            assert!(active_journal.handoff_restore_reason.is_some());
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let row_mid = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_mid.state, "failed");

            // Owner takeover refuses while restore journal is pending.
            let owner_hook = Arc::new(BridgeOwnerTestHook {
                allow_named_instance: false,
                target_version: Some(rig.target_version.clone()),
                launchd_pid: Arc::new(Mutex::new(None)),
                match_self_vnode_to_target: true,
                cas_client_override: None,
                link_health_override: Some(Ok(())),
                skip_split_link_reconcile: true,
                split_link_wait_override: None,
                retry_backoff_override: None,
                before_state_store_open_hook: Mutex::new(None),
                before_exec_store_open_hook: Mutex::new(None),
                crash_point: Mutex::new(None),
                steps: Arc::new(Mutex::new(Vec::new())),
                finalization_done_tx: Mutex::new(None),
            });
            let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
            let Err(takeover_err) = takeover_bridge_owner_before_business(&paths, &rig.config)
            else {
                panic!("owner takeover must refuse while restore journal is pending");
            };
            drop(_owner_guard);
            assert_eq!(
                takeover_err,
                "bridge_owner_takeover_refused:handoff_restoring"
            );

            // Re-entry archives `active.json` and leaves `gen_a` loaded + job row `failed`.
            let err_reentry = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_reentry.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected re-entry error: {err_reentry}"
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            let row_after = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_after.state, "failed");
            assert!(
                row_after
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("source_reloaded=true")),
                "unexpected row detail: {:?}",
                row_after.detail
            );
        }
    }

    #[test]
    fn legacy_worker_launchd_handoff_waits_for_observed_pid_and_refuses_bootstrap_when_unproven() {
        let _guard = crate::test_env::lock();

        // Subcase A: `bootout` succeeds, but real child stays alive (`kill_owner_on_bootout = false`) ->
        // `wait_owner_exited` fails -> NO `bootstrap` (neither gen_b nor gen_a), durable retryable
        // state, and after the real child exits, re-entry converges cleanly to gen_b.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = false;
                disk_state.wait_timeout_ms = Some(150);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_wait_owner_exited_retryable:"),
                "unexpected error: {err}"
            );

            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(
                !disk_mid.loaded,
                "no owner may be loaded while old PID lives"
            );
            assert!(
                !disk_mid.events.iter().any(|e| e.starts_with("bootstrap:")),
                "neither gen_b nor gen_a may be bootstrapped when exit is unproven: {:?}",
                disk_mid.events
            );
            assert!(
                disk_mid
                    .events
                    .contains(&format!("wait_owner_exited_failed:{owner_pid}"))
            );
            let journal_mid = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("active.json must remain retryable");
            assert_eq!(journal_mid.phase, BridgeTxPhase::Chosen);
            assert!(!journal_mid.handoff_completed);
            assert_eq!(
                journal_mid.handoff_observed_owner_pid,
                Some(owner_pid as u32)
            );
            assert!(journal_mid.handoff_retry_reason.is_some());

            // Now the old owner actually exits -> unattended `update auto` converges cleanly to gen_b.
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
            let (res_retry, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
                })
            });
            assert_eq!(res_retry.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert!(journal_after.handoff_completed);
            assert!(journal_after.handoff_retry_reason.is_none());
        }

        // Subcase B: KeepAlive restarted the old owner between pre-lease observe (`pid_1`) and
        // `handoff_launchd_owner` (`pid_2`). Handoff MUST wait for `pid_2` (not just `pid_1`),
        // refuse bootstrap while `pid_2` lives, persist `handoff_observed_owner_pid = Some(pid_2)`,
        // and converge only after `pid_2` genuinely exits.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner_1 = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid_1 = rig.fake_launchd.attach_owner(detached_owner_1);
            let gen_a_bin = rig
                .config
                .join("runtime/generations")
                .join(&rig.gen_a)
                .join("herdr-mcp");
            let owner_child_2 = ChildGuard(
                Command::new(&gen_a_bin)
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let owner_pid_2 = rig.fake_launchd.attach_owner(owner_child_2);
            assert_ne!(owner_pid_1, owner_pid_2);

            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();

            // `journal.source_owner_pid` records `owner_pid_1`, while launchd inspect sees
            // KeepAlive-restarted `owner_pid_2`. On `bootout`, `owner_pid_1` exits (so waiting on
            // `source_owner_pid` alone would pass), while `owner_pid_2` remains alive.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.pid = Some(owner_pid_2);
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = false;
                disk_state.kill_pids_on_bootout = vec![owner_pid_1];
                disk_state.wait_timeout_ms = Some(150);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid_1),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_wait_owner_exited_retryable:"),
                "unexpected error when KeepAlive-restarted pid_2 is still alive: {err}"
            );
            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_mid.events.iter().any(|e| e.starts_with("bootstrap:")));
            assert!(
                disk_mid
                    .events
                    .contains(&format!("wait_owner_exited_failed:{owner_pid_2}"))
            );
            let journal_mid = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert_eq!(journal_mid.source_owner_pid, Some(owner_pid_1 as u32));
            assert_eq!(
                journal_mid.handoff_observed_owner_pid,
                Some(owner_pid_2 as u32)
            );

            // Reap `owner_pid_2` and verify unattended `update auto` waits on `owner_pid_2` and succeeds.
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid_2);
            let (res_retry, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
                })
            });
            assert_eq!(res_retry.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert!(
                disk_after
                    .events
                    .contains(&format!("wait_owner_exited:{owner_pid_2}"))
            );
        }
    }

    #[test]
    fn legacy_worker_unattended_update_auto_converges_w3_and_w4_crash_windows() {
        let _guard = crate::test_env::lock();

        // Subcase A (W3 crash): `exit_after_row_reconcile` (exit 82) while `gen_a` is still loaded
        // and config has `update_channel = "preview"` (would otherwise skip `auto`). Unattended
        // `update auto` (with NO `update worker --job` and NO network) converges to `gen_b`, sets
        // `handoff_completed=true`, exits 75, and does not re-consume Edge.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            fs::write(
                rig.config.join("config.json"),
                serde_json::to_vec(&json!({
                    "update_channel": "preview",
                    "update_check": false,
                    "edge": {
                        "link_upstream_origin": "https://edge.example.invalid",
                        "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_row_reconcile",
            );
            assert_eq!(status.code(), Some(82));
            let disk_before = rig.fake_launchd.read_state().unwrap();
            assert!(disk_before.loaded);
            assert_eq!(
                disk_before.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(disk_before.events.is_empty());

            let (res_auto, stdout_auto) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
                })
            });
            assert_eq!(res_auto.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_auto)["state"],
                "program_chosen_pending_new_owner"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert_eq!(
                disk_after.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_b
                    ),
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert!(journal_after.handoff_completed);
        }

        // Subcase B (W4 crash): `exit_after_bootout` (exit 81) leaving NO owner loaded (`loaded=false`).
        // Unattended `update auto` (with NO `update worker --job` and NO network) converges without
        // repeating `bootout`, bootstraps `gen_b`, sets `handoff_completed=true`, and exits 75.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));
            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_mid.loaded);

            let (res_auto, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
                })
            });
            assert_eq!(res_auto.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert_eq!(
                disk_after.events,
                vec![
                    format!("bootout:{}", crate::instance::DEFAULT_SERVICE_LABEL),
                    format!("wait_owner_exited:{owner_pid}"),
                    format!(
                        "bootstrap:{}:{}",
                        crate::instance::DEFAULT_SERVICE_LABEL,
                        rig.gen_b
                    ),
                ]
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert!(journal_after.handoff_completed);
        }

        // Subcase C: `update apply` (even without network manifest) recovers W3 before release fetch.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_row_reconcile",
            );
            assert_eq!(status.code(), Some(82));

            let (res_apply, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(["update", "apply"].map(str::to_owned), |_| Ok(()))
                })
            });
            assert_eq!(res_apply.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
        }
    }

    #[test]
    fn legacy_worker_unattended_update_auto_w4_bootstrap_failure_restores_old_owner() {
        let _guard = crate::test_env::lock();

        // Failure path 1: W4 crash (`loaded = false`) + `gen_b` bootstrap fails -> unattended
        // `update auto` restores `runtime/current` + split plist to `gen_a`, re-bootstraps
        // `gen_a` after proving real old owner exited, marks job row `failed`, archives
        // `active.json`, and leaves `state.db` and sidecars untouched.
        {
            let mut rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let before_ledger = ledger_snapshot(&rig.config);
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            // Kill and reap the real old owner process and enable real PID observation + `gen_b`
            // bootstrap failure before unattended `update auto` runs.
            let _ = rig.owner_child.0.kill();
            let _ = rig.owner_child.0.wait();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected error: {err}"
            );

            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());

            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(disk_after.events.contains(&format!(
                "bootstrap:{}:{}",
                crate::instance::DEFAULT_SERVICE_LABEL,
                rig.gen_a
            )));

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let job = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job.state, "failed");
            assert!(
                job.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("source_reloaded=true")),
                "unexpected job detail: {:?}",
                job.detail
            );

            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
            assert!(ledger_snapshot(&rig.config) == before_ledger);
            rig.assert_untouched_sidecars();
        }

        // Failure path 2: uninstall fence armed -> `update auto` refuses rather than
        // resurrecting an explicitly uninstalled service.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            crate::update_scheduler::arm_service_uninstall_fence().unwrap();
            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err.contains("uninstalled"),
                "uninstall fence must block update auto bridge recovery: {err}"
            );
            assert!(!rig.fake_launchd.read_state().unwrap().loaded);
        }
    }

    #[test]
    fn h3w10_probe_both_bootstraps_fail() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let before_ledger = ledger_snapshot(&rig.config);
        let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let (_child_pid, status) =
            spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
        assert_eq!(status.code(), Some(81));

        // Kill old owner, and fail BOTH target (gen_b) and source (gen_a) bootstrap.
        let _ = rig.owner_child.0.kill();
        let _ = rig.owner_child.0.wait();
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.fail_bootstrap_generations = vec![rig.gen_b.clone(), rig.gen_a.clone()];
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let err = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
        })
        .unwrap_err();
        assert!(
            err.starts_with("legacy_bridge_refused:source_reload_failed:"),
            "unexpected error when both bootstraps fail: {err}"
        );

        let disk_mid = rig.fake_launchd.read_state().unwrap();
        assert!(!disk_mid.loaded, "neither owner should be loaded");
        let journal_mid = read_existing_bridge_journal(&rig.config)
            .unwrap()
            .expect("active.json MUST remain retryable when source reload fails");
        assert!(journal_mid.handoff_restore_reason.is_some());

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let row_mid = UpdateStore::read_existing_job(&paths, &rig.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            row_mid.state, "installing",
            "job row must NOT be marked failed before source owner is proven live"
        );
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_a)
        );
        assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);

        let recovery_plist_path = PathBuf::from(
            disk_mid
                .active_recovery_plist
                .as_deref()
                .expect("recovery LaunchAgent must stay armed when source reload fails"),
        );
        assert!(recovery_plist_path.exists());
        let plist_val = plist::Value::from_file(&recovery_plist_path).unwrap();
        let prog_args: Vec<String> = plist_val
            .as_dictionary()
            .and_then(|d| d.get("ProgramArguments"))
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .map(|v| v.as_string().unwrap().to_owned())
            .collect();
        assert_eq!(
            PathBuf::from(&prog_args[0]),
            rig.config
                .join("runtime/generations")
                .join(&rig.gen_b)
                .join("herdr-mcp"),
            "recovery worker must point to immutable target generation, not runtime/current"
        );

        // Once launchd allows gen_a bootstrap again, the recovery entrypoint retries and
        // converges cleanly to live gen_a, marks failed, archives active.json, and cleans up.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.fail_bootstrap_generations.clear();
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let recovery_err = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(prog_args[1..].iter().cloned(), |_| Ok(()))
        })
        .unwrap_err();
        assert!(
            recovery_err.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
            "unexpected recovery error: {recovery_err}"
        );

        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert!(disk_after.loaded && disk_after.running);
        assert_eq!(
            disk_after.loaded_generation.as_deref(),
            Some(rig.gen_a.as_str())
        );
        assert!(disk_after.active_recovery_label.is_none());
        assert!(!recovery_plist_path.exists());
        assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
        assert_eq!(
            UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap()
                .state,
            "failed"
        );

        let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
        assert_eq!(store_meta_before.dev(), store_meta_after.dev());
        assert_eq!(store_meta_before.ino(), store_meta_after.ino());
        assert!(ledger_snapshot(&rig.config) == before_ledger);
        rig.assert_untouched_sidecars();
    }

    #[test]
    fn legacy_worker_stock_v141_watcher_sees_non_terminal_state_during_handoff() {
        let _guard = crate::test_env::lock();

        // Exact branch logic from `git show v1.4.1:crates/herdr-mcp/src/updater.rs` (`watch_update_job`):
        // only `"succeeded"`, `"failed"`, `"queued"`, `"installing"` are accepted without calling
        // `child.cleanup_after_exit()` + bootout.
        #[derive(Debug, PartialEq, Eq)]
        enum StockV141WatchDecision {
            TerminalSuccess,
            TerminalFailed,
            NonTerminalWait,
            UnexpectedStateBootoutWorker,
        }
        fn classify_stock_v141_watch_state(state: &str) -> StockV141WatchDecision {
            match state {
                "succeeded" => StockV141WatchDecision::TerminalSuccess,
                "failed" => StockV141WatchDecision::TerminalFailed,
                "queued" | "installing" => StockV141WatchDecision::NonTerminalWait,
                _ => StockV141WatchDecision::UnexpectedStateBootoutWorker,
            }
        }

        // 1. W3 crash (`exit_after_row_reconcile`): row is `"installing"` (NonTerminalWait),
        //    bridge substate is persisted in `active.json`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_row_reconcile",
            );
            assert_eq!(status.code(), Some(82));

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let row_w3 = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_w3.state, "installing");
            assert_eq!(
                classify_stock_v141_watch_state(&row_w3.state),
                StockV141WatchDecision::NonTerminalWait
            );
            let journal_w3 = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert_eq!(journal_w3.phase, BridgeTxPhase::Chosen);
            assert!(!journal_w3.handoff_completed);
        }

        // 2. Wait-retry while old owner still lives -> stays `"installing"` (NonTerminalWait),
        //    substate persisted in `handoff_retry_reason`; after old owner exits and handoff
        //    completes -> transitions to `program_chosen_pending_new_owner`.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = false;
                disk_state.wait_timeout_ms = Some(100);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_wait_owner_exited_retryable:"),
                "unexpected error: {err}"
            );

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let row_wait = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_wait.state, "installing");
            assert_eq!(
                classify_stock_v141_watch_state(&row_wait.state),
                StockV141WatchDecision::NonTerminalWait
            );
            let journal_wait = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert!(journal_wait.handoff_retry_reason.is_some());

            // Reap old owner and complete handoff -> now transitions to `program_chosen_pending_new_owner`.
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
            let (res_ok, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                })
            });
            assert_eq!(res_ok.unwrap(), ExitCode::from(75));
            let row_done = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_done.state, "program_chosen_pending_new_owner");
        }
    }

    #[test]
    fn legacy_worker_w4_crash_converges_via_bounded_recovery_agent_not_daily_auto() {
        let _guard = crate::test_env::lock();

        // 1. W4 crash (`exit_after_bootout`): bounded recovery LaunchAgent was scheduled BEFORE
        //    `bootout`, uses `KeepAlive=false`, `RunAtLoad=false`, short `StartInterval=15`,
        //    points to immutable target generation binary, and converges without `update auto`.
        {
            let mut rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_mid.loaded);
            let recovery_label = disk_mid
                .active_recovery_label
                .as_deref()
                .expect("recovery LaunchAgent must be scheduled before bootout");
            let recovery_plist_path = PathBuf::from(
                disk_mid
                    .active_recovery_plist
                    .as_deref()
                    .expect("recovery plist path must be recorded"),
            );
            assert!(
                recovery_plist_path.starts_with(rig.config.join("update/bridge-tx")),
                "recovery plist must live under update/bridge-tx: {}",
                recovery_plist_path.display()
            );
            assert!(recovery_plist_path.exists());

            let plist_val = plist::Value::from_file(&recovery_plist_path).unwrap();
            let dict = plist_val.as_dictionary().unwrap();
            assert_eq!(
                dict.get("Label").and_then(plist::Value::as_string),
                Some(recovery_label)
            );
            assert_eq!(
                dict.get("KeepAlive").and_then(plist::Value::as_boolean),
                Some(false)
            );
            assert_eq!(
                dict.get("RunAtLoad").and_then(plist::Value::as_boolean),
                Some(false)
            );
            assert_eq!(
                dict.get("StartInterval")
                    .and_then(plist::Value::as_signed_integer),
                Some(15)
            );
            let prog_args: Vec<String> = dict
                .get("ProgramArguments")
                .and_then(plist::Value::as_array)
                .unwrap()
                .iter()
                .map(|v| v.as_string().unwrap().to_owned())
                .collect();
            assert_eq!(
                PathBuf::from(&prog_args[0]),
                rig.config
                    .join("runtime/generations")
                    .join(&rig.gen_b)
                    .join("herdr-mcp")
            );
            assert_eq!(
                &prog_args[1..],
                &[
                    "update".to_owned(),
                    "worker".to_owned(),
                    "--job".to_owned(),
                    rig.job_id.clone(),
                    "--bridge-handoff-recovery".to_owned(),
                ]
            );

            // Invoke the recovery entrypoint directly (NOT `update auto`): converges to live `gen_b`.
            let (res_rec, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_bridge_target_version("1.5.0", || {
                    crate::run_public_argv(prog_args[1..].iter().cloned(), |_| Ok(()))
                })
            });
            assert_eq!(res_rec.unwrap(), ExitCode::from(75));
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert!(
                read_existing_bridge_journal(&rig.config)
                    .unwrap()
                    .unwrap()
                    .handoff_completed
            );
            // Recovery stays armed until new owner reads back / confirms `OwnerConfirmed`.
            assert!(disk_after.active_recovery_label.is_some());
            assert!(recovery_plist_path.exists());

            // Another recovery tick before OwnerConfirmed observes live new owner, stays 75 & armed.
            let res_tick2 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(prog_args[1..].iter().cloned(), |_| Ok(()))
            });
            assert_eq!(res_tick2.unwrap(), ExitCode::from(75));
            assert!(recovery_plist_path.exists());

            // New owner executes takeover -> persists `OwnerConfirmed` -> cancels & cleans up recovery!
            let _ = rig.owner_child.0.kill();
            let _ = rig.owner_child.0.wait();
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let owner_hook = Arc::new(BridgeOwnerTestHook {
                allow_named_instance: false,
                target_version: Some(rig.target_version.clone()),
                launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
                match_self_vnode_to_target: true,
                cas_client_override: None,
                link_health_override: Some(Ok(())),
                skip_split_link_reconcile: true,
                split_link_wait_override: None,
                retry_backoff_override: None,
                before_state_store_open_hook: Mutex::new(None),
                before_exec_store_open_hook: Mutex::new(None),
                crash_point: Mutex::new(None),
                steps: Arc::new(Mutex::new(Vec::new())),
                finalization_done_tx: Mutex::new(None),
            });
            let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
            let _takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
                .unwrap()
                .unwrap();
            drop(_owner_guard);
            crate::state_store::unbind_bridge_business_store_for_test(&rig.config);

            let disk_final = rig.fake_launchd.read_state().unwrap();
            assert!(
                disk_final.active_recovery_label.is_none(),
                "recovery LaunchAgent must be cancelled after OwnerConfirmed"
            );
            assert!(!recovery_plist_path.exists());
            assert!(
                !rig.config
                    .join(format!(
                        "update/bridge-tx/handoff-recovery-{}.json",
                        rig.job_id
                    ))
                    .exists()
            );
        }

        // 2. Uninstall fence armed -> recovery cancels & cleans up without starting any owner.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            crate::update_scheduler::arm_service_uninstall_fence().unwrap();
            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(err.contains("uninstalled"), "{err}");
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_after.loaded);
            assert!(disk_after.active_recovery_label.is_none());
        }

        // 3. Exhausted max_attempts -> recovery stops, cancels, and cleans up.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            let recovery_state_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.json",
                rig.job_id
            ));
            let mut rec_json: Value =
                serde_json::from_slice(&fs::read(&recovery_state_path).unwrap()).unwrap();
            rec_json["attempts"] = rec_json["max_attempts"].clone();
            fs::write(
                &recovery_state_path,
                serde_json::to_vec_pretty(&rec_json).unwrap(),
            )
            .unwrap();

            let err = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(err.contains("handoff_recovery_attempts_exhausted"), "{err}");
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(!disk_after.loaded);
            assert!(disk_after.active_recovery_label.is_none());
            assert!(!recovery_state_path.exists());
        }
    }

    #[test]
    fn legacy_worker_launchd_handoff_multi_pid_a_b_c_refuses_bootstrap_until_all_exit() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let detached_a = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let pid_a = rig.fake_launchd.attach_owner(detached_a);
        let gen_a_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.gen_a)
            .join("herdr-mcp");
        let spawn_owner = || {
            ChildGuard(
                Command::new(&gen_a_bin)
                    .arg("60")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        };
        let pid_b = rig.fake_launchd.attach_owner(spawn_owner());
        let pid_c = rig.fake_launchd.attach_owner(spawn_owner());
        assert_ne!(pid_a, pid_b);
        assert_ne!(pid_b, pid_c);
        assert_ne!(pid_a, pid_c);

        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        // Sequence A -> B -> C:
        // - journal `source_owner_pid` is A
        // - `initial_state.pid` is B
        // - `bootout` inner polling observes C (`extra_bootout_observed_pids = [C]`)
        // On bootout, A exits while B and C remain alive.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.pid = Some(pid_b);
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = false;
            disk_state.kill_pids_on_bootout = vec![pid_a];
            disk_state.extra_bootout_observed_pids = vec![pid_c];
            disk_state.wait_timeout_ms = Some(100);
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let (verified, material) = rig.build_release_material(None);
        let err1 = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version: rig.target_version.clone(),
                target_manifest: verified,
                owner_pid: Some(pid_a),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point: None,
                step_trace: Arc::new(Mutex::new(Vec::new())),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        )
        .unwrap_err();
        assert!(
            err1.starts_with("legacy_bridge_refused:handoff_wait_owner_exited_retryable:"),
            "unexpected attempt 1 error: {err1}"
        );
        let disk_1 = rig.fake_launchd.read_state().unwrap();
        assert!(!disk_1.events.iter().any(|e| e.starts_with("bootstrap:")));
        let j1 = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert!(j1.handoff_source_owner_exit_proven);
        let rem1: Vec<u32> = j1
            .handoff_observed_owner_pids
            .iter()
            .map(|ident| ident.pid)
            .collect();
        assert_eq!(rem1, vec![pid_b as u32, pid_c as u32]);

        // Kill B, keep C alive -> Attempt 2 proves B exited & removes B, refuses bootstrap while C lives.
        rig.fake_launchd.kill_and_reap_attached_owner(pid_b);
        let err2 = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(
                [
                    "update",
                    "worker",
                    "--job",
                    &rig.job_id,
                    "--bridge-handoff-recovery",
                ]
                .map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert!(
            err2.starts_with("legacy_bridge_refused:handoff_wait_owner_exited_retryable:"),
            "unexpected attempt 2 error: {err2}"
        );
        let disk_2 = rig.fake_launchd.read_state().unwrap();
        assert!(!disk_2.events.iter().any(|e| e.starts_with("bootstrap:")));
        let j2 = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        let rem2: Vec<u32> = j2
            .handoff_observed_owner_pids
            .iter()
            .map(|ident| ident.pid)
            .collect();
        assert_eq!(rem2, vec![pid_c as u32]);

        // Kill C -> Attempt 3 proves C exited, clears remaining PIDs, and bootstraps live `gen_b`.
        rig.fake_launchd.kill_and_reap_attached_owner(pid_c);
        let (res3, _) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(res3.unwrap(), ExitCode::from(75));
        let disk_3 = rig.fake_launchd.read_state().unwrap();
        assert!(disk_3.loaded && disk_3.running);
        assert_eq!(
            disk_3.loaded_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );
        let j3 = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert!(j3.handoff_completed);
        assert!(j3.handoff_observed_owner_pids.is_empty());
    }

    #[test]
    fn legacy_worker_launchd_handoff_requires_live_new_owner_process() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let detached_owner = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        // Simulate `gen_b` loading into launchd (`loaded=true, generation=gen_b`) WITHOUT
        // a live business process (`running=false, pid=None`). Handoff must NOT mark
        // `handoff_completed`, must boot out the dead `gen_b` label, and restore live `gen_a`.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = true;
            disk_state.bootstrapped_without_live_process_generations = vec![rig.gen_b.clone()];
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let (verified, material) = rig.build_release_material(None);
        let err = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version: rig.target_version.clone(),
                target_manifest: verified,
                owner_pid: Some(owner_pid),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point: None,
                step_trace: Arc::new(Mutex::new(Vec::new())),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        )
        .unwrap_err();
        assert!(
            err.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
            "dead target process must trigger restore, got: {err}"
        );

        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert!(disk_after.loaded && disk_after.running);
        assert_eq!(
            disk_after.loaded_generation.as_deref(),
            Some(rig.gen_a.as_str())
        );
        assert!(disk_after.active_recovery_label.is_none());
        assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        assert_eq!(
            UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap()
                .state,
            "failed"
        );
    }

    #[test]
    fn h3w10_probe_transient_inspect_error_preserves_live_target_and_converges() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let detached_owner = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        // Target is live immediately after bootstrap (real child PID attached for clean reap),
        // while the first two post-bootstrap inspections fail transiently.
        let target_live_child = ChildGuard(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let target_live_pid = rig.fake_launchd.attach_owner(target_live_child);
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = true;
            disk_state.next_pid = target_live_pid;
            disk_state.transient_inspect_error_generation = Some(rig.gen_b.clone());
            disk_state.transient_inspect_errors_remaining = 2;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let (verified, material) = rig.build_release_material(None);
        let err = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version: rig.target_version.clone(),
                target_manifest: verified,
                owner_pid: Some(owner_pid),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point: None,
                step_trace: Arc::new(Mutex::new(Vec::new())),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        )
        .unwrap_err();
        assert!(
            err.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
            "transient inspect error must remain unknown, not trigger restore: {err}"
        );

        let journal_unknown = read_existing_bridge_journal(&rig.config)
            .unwrap()
            .expect("journal remains active without restore intent");
        assert_eq!(journal_unknown.phase, BridgeTxPhase::Chosen);
        assert!(!journal_unknown.handoff_completed);
        assert!(
            journal_unknown.handoff_restore_reason.is_none(),
            "unknown inspect error must NEVER write handoff_restore_reason"
        );
        assert!(!journal_unknown.business_admitted);
        let disk_mid = rig.fake_launchd.read_state().unwrap();
        assert!(disk_mid.active_recovery_label.is_some());

        // Recovery tick 1 hits the 2nd transient inspect error -> stays unknown, no restore intent.
        let err_tick1 = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(
                [
                    "update",
                    "worker",
                    "--job",
                    &rig.job_id,
                    "--bridge-handoff-recovery",
                ]
                .map(str::to_owned),
                |_| Ok(()),
            )
        })
        .unwrap_err();
        assert!(
            err_tick1.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
            "2nd transient inspect error must also stay unknown: {err_tick1}"
        );
        let journal_still_unknown = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert!(journal_still_unknown.handoff_restore_reason.is_none());
        assert!(!journal_still_unknown.handoff_completed);
        assert!(
            rig.fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .is_some()
        );

        // Recovery tick 2 sees the now-readable live target and completes handoff cleanly.
        let (res_rec, _) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
        });
        assert_eq!(res_rec.unwrap(), ExitCode::from(75));
        let journal_done = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert!(journal_done.handoff_completed);
        assert!(journal_done.handoff_restore_reason.is_none());
        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert!(disk_after.loaded && disk_after.running);
        assert_eq!(
            disk_after.loaded_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );
        assert_eq!(
            disk_after
                .events
                .iter()
                .filter(|event| event.starts_with("bootstrap:"))
                .count(),
            1
        );
        rig.fake_launchd
            .kill_and_reap_attached_owner(target_live_pid);
    }

    #[test]
    fn h3w10_probe_dead_owner_after_handoff_completed_converges_to_source() {
        let _guard = crate::test_env::lock();

        // Subcase 1: Dead target after `handoff_completed=true` converges via bounded recovery
        // tick back to live source generation without touching `state.db`.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
            let before_ledger = ledger_snapshot(&rig.config);

            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.running = false;
                disk_state.pid = None;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let recovery_args = [
                "update",
                "worker",
                "--job",
                &rig.job_id,
                "--bridge-handoff-recovery",
            ];
            let err_tick = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_tick.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "dead target after handoff_completed must restore source: {err_tick}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(disk_after.active_recovery_label.is_none());
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
            assert!(ledger_snapshot(&rig.config) == before_ledger);
        }

        // Subcase 2: Exhausted recovery attempts on unconfirmed `handoff_completed=true` (even
        // if target is live/crashlooping without confirming, OR if `update auto` /
        // `recover_or_reject_active_update` runs after recovery exhaustion) converges to live source.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));

            // Temporarily fail source bootstrap so recovery exhausts attempts with source reload
            // blocked, leaving active journal retryable for `update auto` / `recover_or_reject_active_update`.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.running = false;
                disk_state.pid = None;
                disk_state.fail_bootstrap_generation = Some(rig.gen_a.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let recovery_state_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.json",
                rig.job_id
            ));
            let mut rec_json: Value =
                serde_json::from_slice(&fs::read(&recovery_state_path).unwrap()).unwrap();
            rec_json["attempts"] = rec_json["max_attempts"].clone();
            fs::write(
                &recovery_state_path,
                serde_json::to_vec_pretty(&rec_json).unwrap(),
            )
            .unwrap();

            let err_exhausted = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_exhausted.contains("handoff_recovery_attempts_exhausted"),
                "unexpected exhaustion error: {err_exhausted}"
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_some());

            // Clear bootstrap fault: `update auto` MUST still converge to live source even
            // though `runtime/current` was already switched or restored!
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_generation = None;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_auto = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_auto.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "update auto must converge exhausted post-handoff state, got: {err_auto}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
        }

        // Subcase 3: KeepAlive crashloop (target respawns across distinct PIDs P1 -> P2 -> P3
        // without persisting `OwnerConfirmed`) -> detected on 3rd distinct lifetime and restored.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));

            let recovery_args = [
                "update",
                "worker",
                "--job",
                &rig.job_id,
                "--bridge-handoff-recovery",
            ];
            let p1 = ChildGuard(Command::new("/bin/sleep").arg("30").spawn().unwrap());
            let p1_id = rig.fake_launchd.attach_owner(p1);
            let p2 = ChildGuard(Command::new("/bin/sleep").arg("30").spawn().unwrap());
            let p2_id = rig.fake_launchd.attach_owner(p2);
            let p3 = ChildGuard(Command::new("/bin/sleep").arg("30").spawn().unwrap());
            let p3_id = rig.fake_launchd.attach_owner(p3);

            // Tick 1: observes P1 (changes=0) -> stays 75.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.pid = Some(p1_id);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let r1 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap();
            assert_eq!(r1, ExitCode::from(75));

            // Tick 2: observes P2 (changes=1) -> stays 75.
            rig.fake_launchd.kill_and_reap_attached_owner(p1_id);
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.pid = Some(p2_id);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let r2 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap();
            assert_eq!(r2, ExitCode::from(75));

            // Tick 3: observes P3 (changes=2 >= threshold) -> boots out P3 and restores source!
            rig.fake_launchd.kill_and_reap_attached_owner(p2_id);
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.pid = Some(p3_id);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_crashloop = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_crashloop.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "crashloop must trigger source restore: {err_crashloop}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(disk_after.active_recovery_label.is_none());
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
        }

        // Subcase 4: `recover_or_reject_active_update` when `handoff_completed=true` and target
        // is dead converges cleanly to live source (not `program_already_chosen`).
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.running = false;
                disk_state.pid = None;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let mut store = UpdateStore::open(&paths).unwrap();
            let err_rec = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::updater::recover_or_reject_active_update(&mut store, &paths)
            })
            .unwrap_err();
            assert!(
                err_rec.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "recover_or_reject_active_update must converge dead post-handoff target, got: {err_rec}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
        }

        // Subcase 5: `OwnerConfirmed` race safety — if target already persisted `OwnerConfirmed`
        // and `business_admitted=true` before `--bridge-handoff-recovery` runs, recovery must NOT
        // roll back `gen_b`, returns `Ok(ExitCode::SUCCESS)`, and cancels recovery cleanly.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));

            let mut confirmed = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            confirmed.phase = BridgeTxPhase::OwnerConfirmed;
            confirmed.business_admitted = true;
            confirmed.confirmed_owner_pid = Some(90_001);
            fs::write(
                rig.config.join("update/bridge-tx/active.json"),
                serde_json::to_vec_pretty(&confirmed).unwrap(),
            )
            .unwrap();

            let res_rec = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap();
            assert_eq!(res_rec, ExitCode::SUCCESS);
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert!(disk_after.active_recovery_label.is_none());
            assert!(
                !rig.config
                    .join(format!(
                        "update/bridge-tx/handoff-recovery-{}.json",
                        rig.job_id
                    ))
                    .exists()
            );
        }
    }

    #[test]
    fn h3w10_probe_recovery_cancel_failure_preserves_state_until_retry_succeeds() {
        let _guard = crate::test_env::lock();

        let rig = ProductionBridgeRig::new();
        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let (_child_pid, status) =
            spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
        assert_eq!(status.code(), Some(81));

        let recovery_state_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.json",
            rig.job_id
        ));
        let recovery_plist_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.plist",
            rig.job_id
        ));
        assert!(recovery_state_path.exists());
        assert!(recovery_plist_path.exists());

        // Inject cancel/bootout failure after active journal has retired.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.fail_cancel_recovery = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        fs::remove_file(rig.config.join("update/bridge-tx/active.json")).unwrap();
        let recovery_args = [
            "update",
            "worker",
            "--job",
            &rig.job_id,
            "--bridge-handoff-recovery",
        ];
        let err = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
        })
        .unwrap_err();
        assert!(
            err.starts_with("legacy_bridge_refused:handoff_recovery_cancel_failed:"),
            "failed cancel must surface error: {err}"
        );
        let disk_mid = rig.fake_launchd.read_state().unwrap();
        assert!(disk_mid.active_recovery_label.is_some());
        assert!(
            recovery_state_path.exists() && recovery_plist_path.exists(),
            "state and plist must be preserved while recovery label remains loaded"
        );

        // Once launchd allows bootout again, the next tick cancels and cleans up cleanly.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.fail_cancel_recovery = false;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let ok_res = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
        })
        .unwrap();
        assert_eq!(ok_res, ExitCode::SUCCESS);
        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert!(disk_after.active_recovery_label.is_none());
        assert!(!recovery_state_path.exists() && !recovery_plist_path.exists());
    }

    #[test]
    fn legacy_worker_wait_owner_live_retries_transient_err_and_matches_throttle_budget() {
        assert_eq!(
            legacy_worker::LAUNCHD_HANDOFF_LIVE_BUDGET,
            std::time::Duration::from_secs(12),
            "handoff live budget must cover ThrottleInterval=10s + 2s slack"
        );

        struct ScriptedOps {
            responses: Mutex<Vec<Result<BridgeLaunchdJobState, String>>>,
            liveness_override: Mutex<Option<legacy_worker::OwnerLiveness>>,
        }
        impl BridgeLaunchdOps for ScriptedOps {
            fn inspect_job(&self, _label: &str) -> Result<BridgeLaunchdJobState, String> {
                let mut guard = self.responses.lock().unwrap();
                if guard.len() > 1 {
                    guard.remove(0)
                } else {
                    guard[0].clone()
                }
            }
            fn classify_owner_liveness(
                &self,
                state: &BridgeLaunchdJobState,
            ) -> legacy_worker::OwnerLiveness {
                if let Some(ov) = *self.liveness_override.lock().unwrap() {
                    return ov;
                }
                if state.loaded && state.running && state.pid.is_some_and(|p| p > 0) {
                    legacy_worker::OwnerLiveness::Live
                } else {
                    legacy_worker::OwnerLiveness::NotLive
                }
            }
            fn bootout(
                &self,
                _label: &str,
                _on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                Ok(())
            }
            fn wait_owner_exited(
                &self,
                _pid: u32,
                _start_sec: Option<u64>,
                _start_usec: Option<u64>,
            ) -> Result<(), String> {
                Ok(())
            }
            fn bootstrap(
                &self,
                _plist: &Path,
                _label: &str,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                Ok(())
            }
        }

        // Single transient Err followed by delayed live state succeeds.
        let ops_ok = ScriptedOps {
            responses: Mutex::new(vec![
                Err("transient print err".to_owned()),
                Ok(BridgeLaunchdJobState {
                    loaded: true,
                    running: false,
                    pid: None,
                    loaded_generation: Some("gen_b".to_owned()),
                }),
                Ok(BridgeLaunchdJobState {
                    loaded: true,
                    running: true,
                    pid: Some(4242),
                    loaded_generation: Some("gen_b".to_owned()),
                }),
            ]),
            liveness_override: Mutex::new(None),
        };
        let state = legacy_worker::wait_owner_live_with_budget(
            &ops_ok,
            "dev.herdr-mcp.server",
            "gen_b",
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(5),
        )
        .unwrap();
        assert_eq!(state.pid, Some(4242));

        // Persistent Err -> Unknown (not NotLive).
        let ops_unknown_err = ScriptedOps {
            responses: Mutex::new(vec![Err("wedged".to_owned())]),
            liveness_override: Mutex::new(None),
        };
        assert!(matches!(
            legacy_worker::wait_owner_live_with_budget(
                &ops_unknown_err,
                "dev.herdr-mcp.server",
                "gen_b",
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(5),
            ),
            Err(legacy_worker::WaitOwnerLiveError::Unknown(_))
        ));

        // OwnerLiveness::Unknown -> Unknown (not NotLive).
        let ops_unknown_live = ScriptedOps {
            responses: Mutex::new(vec![Ok(BridgeLaunchdJobState {
                loaded: true,
                running: true,
                pid: Some(4242),
                loaded_generation: Some("gen_b".to_owned()),
            })]),
            liveness_override: Mutex::new(Some(legacy_worker::OwnerLiveness::Unknown)),
        };
        assert!(matches!(
            legacy_worker::wait_owner_live_with_budget(
                &ops_unknown_live,
                "dev.herdr-mcp.server",
                "gen_b",
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(5),
            ),
            Err(legacy_worker::WaitOwnerLiveError::Unknown(_))
        ));

        // Explicit NotLive -> NotLive.
        let ops_not_live = ScriptedOps {
            responses: Mutex::new(vec![Ok(BridgeLaunchdJobState {
                loaded: true,
                running: false,
                pid: None,
                loaded_generation: Some("gen_b".to_owned()),
            })]),
            liveness_override: Mutex::new(None),
        };
        assert!(matches!(
            legacy_worker::wait_owner_live_with_budget(
                &ops_not_live,
                "dev.herdr-mcp.server",
                "gen_b",
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(5),
            ),
            Err(legacy_worker::WaitOwnerLiveError::NotLive(_))
        ));

        // wait_job_unloaded_with_budget retries transient Err and separates Unknown vs Failed.
        let ops_unload_ok = ScriptedOps {
            responses: Mutex::new(vec![
                Err("transient print err".to_owned()),
                Ok(BridgeLaunchdJobState {
                    loaded: false,
                    running: false,
                    pid: None,
                    loaded_generation: None,
                }),
            ]),
            liveness_override: Mutex::new(None),
        };
        legacy_worker::wait_job_unloaded_with_budget(
            &ops_unload_ok,
            "dev.herdr-mcp.server",
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(5),
            &mut |_| Ok(()),
        )
        .unwrap();
        assert!(matches!(
            legacy_worker::wait_job_unloaded_with_budget(
                &ops_unknown_err,
                "dev.herdr-mcp.server",
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(5),
                &mut |_| Ok(()),
            ),
            Err(legacy_worker::LaunchdOpError::Unknown(_))
        ));
        assert!(matches!(
            legacy_worker::wait_job_unloaded_with_budget(
                &ops_not_live,
                "dev.herdr-mcp.server",
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(5),
                &mut |_| Ok(()),
            ),
            Err(legacy_worker::LaunchdOpError::Failed(_))
        ));
    }

    #[test]
    fn legacy_worker_launchd_unknown_at_handoff_and_restore_boundaries_never_mutates_irreversibly()
    {
        let _guard = crate::test_env::lock();

        // 1. Unknown initial inspect_job / bootout / bootstrap / schedule_recovery_worker during
        //    handoff NEVER sets `handoff_restore_reason`, NEVER rewinds plist/current, and leaves
        //    retryable state for recovery.
        for mode in [
            "initial_inspect_err",
            "bootout_unknown",
            "bootstrap_unknown",
            "schedule_err",
        ] {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                match mode {
                    "initial_inspect_err" => disk_state.transient_inspect_errors_any_remaining = 1,
                    "bootout_unknown" => disk_state.fail_bootout_unknown = true,
                    "bootstrap_unknown" => {
                        disk_state.fail_bootstrap_unknown_generation = Some(rig.gen_b.clone())
                    }
                    "schedule_err" => disk_state.fail_schedule_recovery = true,
                    _ => unreachable!(),
                }
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "mode={mode} expected unknown refusal, got: {err}"
            );
            let j = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("journal must remain active");
            assert!(j.handoff_restore_reason.is_none(), "mode={mode}");
            assert!(!j.handoff_completed, "mode={mode}");
        }

        // 2. Inside `complete_handoff_restore_under_lease`, `inspect_job` Err or
        //    `OwnerLiveness::Unknown` aborts BEFORE touching `runtime/current` or split plist,
        //    and cancel failure after restore archive preserves recovery files.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                // 1st inspect (in restore precheck) ok -> writes handoff_restore_reason;
                // 2nd inspect (in complete_handoff_restore_under_lease) -> Err.
                disk_state.transient_inspect_error_generation = Some(rig.gen_a.clone());
                disk_state.transient_inspect_errors_remaining = 0;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            // Use `exit_after_bootout` then write `handoff_restore_reason` via failed gen_b bootstrap
            // with `transient_inspect_errors_any_remaining` set after bootout via failing source reload:
            // inject `fail_bootstrap_generation = gen_b` + `fail_bootstrap_unknown_generation = gen_a`
            // first, then test `inspect_job` Err on recovery re-entry.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_unknown_generation = Some(rig.gen_a.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let err1 = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(err1.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"));
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_some());

            // Now on recovery re-entry, inject inspect Err inside complete_handoff_restore_under_lease
            // and verify it returns `handoff_launchd_state_unknown` without archiving journal.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_unknown_generation = None;
                disk_state.transient_inspect_errors_any_remaining = 1;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err2 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(err2.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"));
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_some());

            // Finally allow source bootstrap, but inject cancel failure: restore completes & archives
            // journal, yet recovery plist/state remain so the next tick cancels cleanly.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_cancel_recovery = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err3 = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(err3.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"));
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            let recovery_state_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.json",
                rig.job_id
            ));
            assert!(recovery_state_path.exists());
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_cancel_recovery = false;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let ok_cleanup = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap();
            assert_eq!(ok_cleanup, ExitCode::SUCCESS);
            assert!(!recovery_state_path.exists());
            assert!(
                rig.fake_launchd
                    .read_state()
                    .unwrap()
                    .active_recovery_label
                    .is_none()
            );
        }

        // 3. Pre-restore safety check `inspect_job` Err (when bootstrap of target fails) refuses
        //    with `handoff_launchd_state_unknown` and NEVER writes `handoff_restore_reason`.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                disk_state.inspect_call_count = 0;
                // Call 1 = initial_state in handoff_launchd_owner; Call 2 = pre-restore safety check.
                disk_state.fail_inspect_on_call = Some(2);
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_pre_restore = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_pre_restore.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "pre-restore inspect Err must stay unknown, got: {err_pre_restore}"
            );
            let j = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert!(
                j.handoff_restore_reason.is_none(),
                "pre-restore inspect Err must NEVER write handoff_restore_reason"
            );
        }

        // 4. Inside `complete_handoff_restore_under_lease`, `OwnerLiveness::Unknown` on loaded
        //    target generation aborts BEFORE mutating `runtime/current` or archiving journal.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                disk_state.fail_bootstrap_generation = Some(rig.gen_b.clone());
                disk_state.fail_bootstrap_unknown_generation = Some(rig.gen_a.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let _ = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            // Restore currently points `runtime/current` -> gen_a; switch symlink back to gen_b to
            // prove `OwnerLiveness::Unknown` aborts BEFORE touching `runtime/current`.
            let current_link = rig.config.join("runtime/current");
            fs::remove_file(&current_link).unwrap();
            symlink(Path::new("generations").join(&rig.gen_b), &current_link).unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.loaded = true;
                disk_state.running = true;
                disk_state.pid = Some(90_099);
                disk_state.loaded_generation = Some(rig.gen_b.clone());
                disk_state.simulate_owner_liveness_unknown_generation = Some(rig.gen_b.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_liveness_unknown = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_liveness_unknown
                    .starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "OwnerLiveness::Unknown inside restore must abort cleanly: {err_liveness_unknown}"
            );
            assert_eq!(
                fs::read_link(&current_link).unwrap(),
                Path::new("generations").join(&rig.gen_b),
                "OwnerLiveness::Unknown must abort BEFORE mutating runtime/current"
            );
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_some());
        }
    }

    #[test]
    fn h3w10_probe_recovery_tick_preserves_self_retry_entry_and_self_cleanup_order() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let detached_owner = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = true;
            disk_state.fail_bootout_unknown = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let (verified, material) = rig.build_release_material(None);
        let err_first = legacy_worker::with_declared_bridge_context(
            legacy_worker::DeclaredBridgeTestContext {
                target_version: rig.target_version.clone(),
                target_manifest: verified,
                owner_pid: Some(owner_pid),
                owner_pid_under_lease: None,
                allow_named_instance: false,
                worker_vnode_from_staged: true,
                release_material: Some(material),
                cas_client_override: Some(cas_client),
                crash_point: None,
                step_trace: Arc::new(Mutex::new(Vec::new())),
                after_no_journal_hook: None,
                sync_events: None,
                launchd_override: None,
            },
            || {
                crate::run_public_argv(
                    ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                    |_| Ok(()),
                )
            },
        )
        .unwrap_err();
        assert!(
            err_first.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
            "unknown bootout must stay retryable: {err_first}"
        );
        let disk_armed = rig.fake_launchd.read_state().unwrap();
        let armed = disk_armed
            .active_recovery_label
            .clone()
            .expect("first attempt must arm the bounded recovery agent");
        let events_before_ticks = disk_armed.recovery_events.len();

        // 1. With `terminate_on_self_bootout = true`, a recovery tick while bootout is still
        //    unknown must NOT re-schedule/bootout its own loaded label.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.terminate_on_self_bootout = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let recovery_args = [
            "update",
            "worker",
            "--job",
            &rig.job_id,
            "--bridge-handoff-recovery",
        ];
        let err_tick_still_unknown = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
        })
        .unwrap_err();
        assert!(
            err_tick_still_unknown
                .starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
            "expected unknown bootout on tick 1, got: {err_tick_still_unknown}"
        );
        let disk_after_tick1 = rig.fake_launchd.read_state().unwrap();
        assert_eq!(
            disk_after_tick1.active_recovery_label.as_deref(),
            Some(armed.as_str()),
            "recovery tick must keep its own label armed instead of self-bootout"
        );
        assert!(
            !disk_after_tick1.recovery_events[events_before_ticks..]
                .iter()
                .any(|e| e.starts_with("schedule:") || e.contains("self_bootout_terminated")),
            "recovery tick must not call schedule/self-bootout while already loaded: {:?}",
            &disk_after_tick1.recovery_events[events_before_ticks..]
        );

        // 2. Clear `fail_bootout_unknown` while keeping `terminate_on_self_bootout = true`.
        //    The very next 15s bounded recovery tick completes handoff directly without waiting
        //    for `update auto`, and still keeps `armed` loaded until owner confirmation.
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.fail_bootout_unknown = false;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let (res_tick2, _) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
        });
        assert_eq!(res_tick2.unwrap(), ExitCode::from(75));
        let journal_after_tick2 = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert!(journal_after_tick2.handoff_completed);
        assert!(journal_after_tick2.handoff_restore_reason.is_none());
        let disk_after_tick2 = rig.fake_launchd.read_state().unwrap();
        assert_eq!(
            disk_after_tick2.loaded_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );
        assert_eq!(
            disk_after_tick2.active_recovery_label.as_deref(),
            Some(armed.as_str())
        );

        // 3. Once the new owner confirms (`OwnerConfirmed`), self-cleanup on the recovery tick
        //    MUST delete plist/state/stdout/stderr logs BEFORE booting out its own label.
        let recovery_state_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.json",
            rig.job_id
        ));
        let recovery_plist_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.plist",
            rig.job_id
        ));
        let recovery_out_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.out.log",
            rig.job_id
        ));
        let recovery_err_path = rig.config.join(format!(
            "update/bridge-tx/handoff-recovery-{}.err.log",
            rig.job_id
        ));
        fs::write(&recovery_out_path, b"stdout log\n").unwrap();
        fs::write(&recovery_err_path, b"stderr log\n").unwrap();
        let mut confirmed = journal_after_tick2;
        confirmed.phase = BridgeTxPhase::OwnerConfirmed;
        confirmed.business_admitted = true;
        confirmed.confirmed_owner_pid = Some(90_001);
        fs::write(
            rig.config.join("update/bridge-tx/active.json"),
            serde_json::to_vec_pretty(&confirmed).unwrap(),
        )
        .unwrap();

        let res_cleanup = legacy_worker::with_bridge_target_version("1.5.0", || {
            crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
        })
        .unwrap();
        assert_eq!(res_cleanup, ExitCode::SUCCESS);
        let disk_final = rig.fake_launchd.read_state().unwrap();
        assert!(disk_final.active_recovery_label.is_none());
        assert!(
            disk_final
                .recovery_events
                .iter()
                .any(|e| e == &format!("self_bootout_terminated:cancel:{armed}")),
            "expected self-bootout cancel event, got: {:?}",
            disk_final.recovery_events
        );
        assert!(
            disk_final.files_remaining_at_self_cancel.is_empty(),
            "all recovery files must be deleted BEFORE self-bootout, remaining: {:?}",
            disk_final.files_remaining_at_self_cancel
        );
        assert!(!recovery_state_path.exists());
        assert!(!recovery_plist_path.exists());
        assert!(!recovery_out_path.exists());
        assert!(!recovery_err_path.exists());
    }

    #[test]
    fn h3w10_probe_recovery_cleanup_by_label_and_external_rearm_semantics() {
        let _guard = crate::test_env::lock();

        // Subcase 1: Files (state/plist) deleted while recovery label is still loaded ->
        // next recovery tick still derives the label by job_id, removes remaining log files,
        // and boots itself out cleanly.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_bootout");
            assert_eq!(status.code(), Some(81));

            let recovery_state_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.json",
                rig.job_id
            ));
            let recovery_plist_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.plist",
                rig.job_id
            ));
            let recovery_out_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.out.log",
                rig.job_id
            ));
            let recovery_err_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.err.log",
                rig.job_id
            ));
            fs::write(&recovery_out_path, b"stale out\n").unwrap();
            fs::write(&recovery_err_path, b"stale err\n").unwrap();
            fs::remove_file(&recovery_state_path).unwrap();
            fs::remove_file(&recovery_plist_path).unwrap();
            fs::remove_file(rig.config.join("update/bridge-tx/active.json")).unwrap();

            let armed = rig
                .fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .expect("recovery label must still be loaded");
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let res = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap();
            assert_eq!(res, ExitCode::SUCCESS);
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.active_recovery_label.is_none());
            assert!(
                disk_after
                    .recovery_events
                    .iter()
                    .any(|e| e == &format!("self_bootout_terminated:cancel:{armed}"))
            );
            assert!(disk_after.files_remaining_at_self_cancel.is_empty());
            assert!(!recovery_out_path.exists());
            assert!(!recovery_err_path.exists());
        }

        // Subcase 2: All recovery files missing on disk while label is still loaded ->
        // external caller (`update auto` via `complete_handoff_restore_under_lease` with
        // `cancel_even_if_files_missing=false`) inspects by label name and cancels it.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));
            let armed = rig
                .fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .expect("recovery label must be armed");

            // Delete all recovery files while leaving the label loaded, then kill target owner.
            for ext in ["json", "plist", "out.log", "err.log"] {
                let p = rig.config.join(format!(
                    "update/bridge-tx/handoff-recovery-{}.{ext}",
                    rig.job_id
                ));
                let _ = fs::remove_file(p);
            }
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.running = false;
                disk_state.pid = None;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_auto = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_auto.starts_with("legacy_bridge_refused:handoff_failed_program_restored:"),
                "unexpected update auto restore error: {err_auto}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(
                disk_after.active_recovery_label.is_none(),
                "external caller must still cancel recovery label even when files are already deleted"
            );
            assert!(
                disk_after
                    .recovery_events
                    .iter()
                    .any(|e| e == &format!("cancel:{armed}")),
                "expected external cancel event for {armed}, got: {:?}",
                disk_after.recovery_events
            );
        }

        // Subcase 3: Exhausted attempts + `fail_cancel_recovery = true` restores state/plist
        // with `attempts` preserved (not reset); next tick with `terminate_on_self_bootout = true`
        // deletes files before self-bootout while preserving `active.json` for `update auto`.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let (res, _) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res.unwrap(), ExitCode::from(75));

            let recovery_state_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.json",
                rig.job_id
            ));
            let recovery_plist_path = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.plist",
                rig.job_id
            ));
            let mut rec_json: Value =
                serde_json::from_slice(&fs::read(&recovery_state_path).unwrap()).unwrap();
            let max_attempts = rec_json["max_attempts"].clone();
            rec_json["attempts"] = max_attempts.clone();
            fs::write(
                &recovery_state_path,
                serde_json::to_vec_pretty(&rec_json).unwrap(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.running = false;
                disk_state.pid = None;
                disk_state.fail_bootstrap_generation = Some(rig.gen_a.clone());
                disk_state.fail_cancel_recovery = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let recovery_args = [
                "update",
                "worker",
                "--job",
                &rig.job_id,
                "--bridge-handoff-recovery",
            ];
            let err_cancel_fail = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(err_cancel_fail.contains("handoff_recovery_attempts_exhausted"));
            assert!(err_cancel_fail.contains("recovery_cancel_failed="));
            assert!(recovery_state_path.exists() && recovery_plist_path.exists());
            let rec_restored: Value =
                serde_json::from_slice(&fs::read(&recovery_state_path).unwrap()).unwrap();
            assert_eq!(
                rec_restored["attempts"], max_attempts,
                "restored state after failed self-cancel must preserve attempts"
            );

            // Clear cancel fault and enable `terminate_on_self_bootout`: next tick cleans up
            // files before self-bootout while preserving `active.json` for `update auto`.
            let armed = rig
                .fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_cancel_recovery = false;
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_next = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(recovery_args.map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(err_next.contains("handoff_recovery_attempts_exhausted"));
            assert!(!err_next.contains("recovery_cancel_failed="));
            let disk_after_self = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after_self.active_recovery_label.is_none());
            assert!(
                disk_after_self
                    .recovery_events
                    .iter()
                    .any(|e| e == &format!("self_bootout_terminated:cancel:{armed}"))
            );
            assert!(disk_after_self.files_remaining_at_self_cancel.is_empty());
            assert!(!recovery_state_path.exists() && !recovery_plist_path.exists());
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_some());
        }

        // Subcase 4: Non-recovery process (`update auto`) under `terminate_on_self_bootout = true`
        // still performs bootout+bootstrap re-arm when source is loaded, and also re-arms when
        // recovery files exist on disk while the label was unloaded.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                disk_state.fail_bootout_unknown = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let _ = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            let disk_armed = rig.fake_launchd.read_state().unwrap();
            let armed = disk_armed.active_recovery_label.clone().unwrap();
            let events_before_auto = disk_armed.recovery_events.len();

            // 4a: `update auto` with loaded source re-arms via `schedule_recovery_worker`.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_auto_loaded = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_auto_loaded.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:")
            );
            let disk_after_auto_loaded = rig.fake_launchd.read_state().unwrap();
            assert_eq!(
                disk_after_auto_loaded.active_recovery_label.as_deref(),
                Some(armed.as_str())
            );
            assert!(
                disk_after_auto_loaded.recovery_events[events_before_auto..]
                    .iter()
                    .any(|e| e.starts_with(&format!("schedule:{armed}:"))),
                "non-recovery update auto must re-arm recovery agent"
            );

            // 4b: When files still exist on disk but the recovery label was unloaded,
            //     `update auto` hitting `!initial_state.loaded` re-arms it!
            let events_before_rearm = disk_after_auto_loaded.recovery_events.len();
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.loaded = false;
                disk_state.running = false;
                disk_state.pid = None;
                disk_state.loaded_generation = None;
                disk_state.active_recovery_label = None;
                disk_state.active_recovery_plist = None;
                disk_state.fail_bootout_unknown = false;
                disk_state.fail_bootstrap_unknown_generation = Some(rig.gen_b.clone());
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_auto_unloaded = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(["update", "auto"].map(str::to_owned), |_| Ok(()))
            })
            .unwrap_err();
            assert!(
                err_auto_unloaded
                    .starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "unexpected error in 4b: {err_auto_unloaded}"
            );
            let disk_after_rearm = rig.fake_launchd.read_state().unwrap();
            assert_eq!(
                disk_after_rearm.active_recovery_label.as_deref(),
                Some(armed.as_str()),
                "update auto must re-arm unloaded recovery label even if plist/state files remain"
            );
            assert!(
                disk_after_rearm.recovery_events[events_before_rearm..]
                    .iter()
                    .any(|e| e.starts_with(&format!("schedule:{armed}:")))
            );
        }

        // Subcase 5: `fail_inspect_recovery = true` on a recovery tick aborts as unknown
        // (`handoff_launchd_state_unknown`) instead of assuming unloaded and self-bootouting.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                disk_state.fail_bootout_unknown = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let (verified, material) = rig.build_release_material(None);
            let _ = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            let disk_armed = rig.fake_launchd.read_state().unwrap();
            let armed = disk_armed.active_recovery_label.clone().unwrap();
            let events_before_inspect_err = disk_armed.recovery_events.len();

            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_bootout_unknown = false;
                disk_state.terminate_on_self_bootout = true;
                disk_state.fail_inspect_recovery = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let err_inspect_unknown = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap_err();
            assert!(
                err_inspect_unknown
                    .starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "recovery inspect error must abort as unknown, got: {err_inspect_unknown}"
            );
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert_eq!(
                disk_after.active_recovery_label.as_deref(),
                Some(armed.as_str())
            );
            assert!(
                !disk_after.recovery_events[events_before_inspect_err..]
                    .iter()
                    .any(|e| e.starts_with("schedule:") || e.contains("self_bootout_terminated")),
                "unknown recovery label state must not schedule/self-bootout: {:?}",
                &disk_after.recovery_events[events_before_inspect_err..]
            );
        }
    }

    #[test]
    fn legacy_worker_early_recovery_covers_post_switch_and_chosen_unconfirmed_crashes() {
        let _guard = crate::test_env::lock();

        // Subcase A (Air rc.2 F2-B exact repro): crash right after `Chosen` is persisted,
        // before Edge CAS `complete` and before `handoff_launchd_owner`.
        {
            let mut rig = ProductionBridgeRig::new();
            let before_ledger = ledger_snapshot(&rig.config);
            let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_chosen_before_edge_complete",
            );
            assert_eq!(status.code(), Some(84));

            let journal_mid = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("Chosen journal must exist");
            assert_eq!(journal_mid.phase, BridgeTxPhase::Chosen);
            assert!(!journal_mid.edge_complete_confirmed);
            assert!(!journal_mid.business_admitted);
            assert!(!journal_mid.handoff_completed);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let row_mid = UpdateStore::read_existing_job(&paths, &rig.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(row_mid.state, "queued");
            assert!(
                row_mid
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with("legacy_bridge_claimed:"))
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 0);

            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(disk_mid.loaded && disk_mid.running);
            assert_eq!(
                disk_mid.loaded_generation.as_deref(),
                Some(rig.gen_a.as_str())
            );
            let recovery_label = disk_mid
                .active_recovery_label
                .as_deref()
                .expect("recovery LaunchAgent must be scheduled before Chosen/switch");
            assert_eq!(
                recovery_label,
                format!("dev.herdr-mcp.update-worker.bridge-recovery.{}", rig.job_id)
            );
            let recovery_plist_path = PathBuf::from(
                disk_mid
                    .active_recovery_plist
                    .as_deref()
                    .expect("recovery plist path must be recorded"),
            );
            assert!(recovery_plist_path.exists());
            let plist_val = plist::Value::from_file(&recovery_plist_path).unwrap();
            let dict = plist_val.as_dictionary().unwrap();
            assert_eq!(
                dict.get("KeepAlive").and_then(plist::Value::as_boolean),
                Some(false)
            );
            assert_eq!(
                dict.get("RunAtLoad").and_then(plist::Value::as_boolean),
                Some(false)
            );
            assert_eq!(
                dict.get("StartInterval")
                    .and_then(plist::Value::as_signed_integer),
                Some(15)
            );
            let prog_args: Vec<String> = dict
                .get("ProgramArguments")
                .and_then(plist::Value::as_array)
                .unwrap()
                .iter()
                .map(|v| v.as_string().unwrap().to_owned())
                .collect();
            assert_eq!(
                PathBuf::from(&prog_args[0]),
                rig.config
                    .join("runtime/generations")
                    .join(&rig.gen_b)
                    .join("herdr-mcp")
            );

            // Recovery tick runs with `terminate_on_self_bootout = true`: retries Edge complete
            // idempotently under the same (epoch, serial), hands off launchd to gen_b, and stays armed.
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res_rec, stdout_rec) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || crate::run_public_argv(prog_args[1..].iter().cloned(), |_| Ok(())),
                )
            });
            assert_eq!(res_rec.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_rec)["edge_cas_completion"],
                "confirmed"
            );
            assert_eq!(state.lock().unwrap().consume_calls, 1);
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert_eq!(journal_after.phase, BridgeTxPhase::Chosen);
            assert!(journal_after.edge_complete_confirmed);
            assert!(journal_after.handoff_completed);
            assert!(!journal_after.business_admitted);
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.loaded && disk_after.running);
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert!(disk_after.active_recovery_label.is_some());
            assert!(
                !disk_after
                    .recovery_events
                    .iter()
                    .any(|e| e.contains("self_bootout_terminated")),
                "recovery tick must not self-bootout before OwnerConfirmed: {:?}",
                disk_after.recovery_events
            );
            let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
            assert_eq!(store_meta_before.dev(), store_meta_after.dev());
            assert_eq!(store_meta_before.ino(), store_meta_after.ino());
            assert!(ledger_snapshot(&rig.config) == before_ledger);

            // New owner executes takeover -> OwnerConfirmed -> cancels & cleans up recovery.
            let owner_hook = Arc::new(BridgeOwnerTestHook {
                allow_named_instance: false,
                target_version: Some(rig.target_version.clone()),
                launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
                match_self_vnode_to_target: true,
                cas_client_override: None,
                link_health_override: Some(Ok(())),
                skip_split_link_reconcile: true,
                split_link_wait_override: None,
                retry_backoff_override: None,
                before_state_store_open_hook: Mutex::new(None),
                before_exec_store_open_hook: Mutex::new(None),
                crash_point: Mutex::new(None),
                steps: Arc::new(Mutex::new(Vec::new())),
                finalization_done_tx: Mutex::new(None),
            });
            let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
            let _takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
                .unwrap()
                .unwrap();
            drop(_owner_guard);
            crate::state_store::unbind_bridge_business_store_for_test(&rig.config);

            let disk_final = rig.fake_launchd.read_state().unwrap();
            assert!(disk_final.active_recovery_label.is_none());
            assert!(!recovery_plist_path.exists());
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
        }

        // Subcase B (Mid-switch `Claimed` crash right after `runtime/current` switch):
        // `exit_after_current` (exit 77) leaves `phase == Claimed` and `runtime/current -> gen_b`.
        // Recovery agent MUST already be armed and converge to live `gen_b` without `update auto`.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (_child_pid, status) =
                spawn_and_wait_bridge_crash_child(&rig, owner_pid, &origin, "exit_after_current");
            assert_eq!(status.code(), Some(77));

            let journal_mid = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("Claimed journal must exist");
            assert_eq!(journal_mid.phase, BridgeTxPhase::Claimed);
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_b)
            );
            assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_a));

            let disk_mid = rig.fake_launchd.read_state().unwrap();
            assert!(
                disk_mid.active_recovery_label.is_some(),
                "recovery LaunchAgent must already be scheduled before runtime/current switch"
            );
            let recovery_plist_path = PathBuf::from(
                disk_mid
                    .active_recovery_plist
                    .as_deref()
                    .expect("recovery plist path must be recorded"),
            );
            let plist_val = plist::Value::from_file(&recovery_plist_path).unwrap();
            let prog_args: Vec<String> = plist_val
                .as_dictionary()
                .and_then(|d| d.get("ProgramArguments"))
                .and_then(plist::Value::as_array)
                .unwrap()
                .iter()
                .map(|v| v.as_string().unwrap().to_owned())
                .collect();
            assert_eq!(
                PathBuf::from(&prog_args[0]),
                rig.config
                    .join("runtime/generations")
                    .join(&rig.gen_b)
                    .join("herdr-mcp")
            );

            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res_rec, stdout_rec) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || crate::run_public_argv(prog_args[1..].iter().cloned(), |_| Ok(())),
                )
            });
            assert_eq!(res_rec.unwrap(), ExitCode::from(75));
            assert_eq!(
                parse_bridge_json(&stdout_rec)["edge_cas_completion"],
                "confirmed"
            );
            assert_eq!(state.lock().unwrap().complete_calls, 1);
            let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
            assert_eq!(journal_after.phase, BridgeTxPhase::Chosen);
            assert!(journal_after.edge_complete_confirmed);
            assert!(journal_after.handoff_completed);
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert_eq!(
                disk_after.loaded_generation.as_deref(),
                Some(rig.gen_b.as_str())
            );
            assert!(disk_after.active_recovery_label.is_some());

            // Owner confirms -> recovery cleaned up.
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let owner_hook = Arc::new(BridgeOwnerTestHook {
                allow_named_instance: false,
                target_version: Some(rig.target_version.clone()),
                launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
                match_self_vnode_to_target: true,
                cas_client_override: None,
                link_health_override: Some(Ok(())),
                skip_split_link_reconcile: true,
                split_link_wait_override: None,
                retry_backoff_override: None,
                before_state_store_open_hook: Mutex::new(None),
                before_exec_store_open_hook: Mutex::new(None),
                crash_point: Mutex::new(None),
                steps: Arc::new(Mutex::new(Vec::new())),
                finalization_done_tx: Mutex::new(None),
            });
            let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
            let _takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
                .unwrap()
                .unwrap();
            drop(_owner_guard);
            crate::state_store::unbind_bridge_business_store_for_test(&rig.config);
            assert!(
                rig.fake_launchd
                    .read_state()
                    .unwrap()
                    .active_recovery_label
                    .is_none()
            );
            assert!(!recovery_plist_path.exists());
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
        }
    }

    #[test]
    fn legacy_worker_early_recovery_chosen_unconfirmed_tolerates_edge_down_and_completes_handoff() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let before_ledger = ledger_snapshot(&rig.config);
        let store_meta_before = fs::metadata(rig.config.join("state.db")).unwrap();
        let detached_owner = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
            &rig,
            owner_pid,
            &origin,
            "exit_after_chosen_before_edge_complete",
        );
        assert_eq!(status.code(), Some(84));

        // Edge becomes transiently unavailable before recovery ticks.
        state.lock().unwrap().fail_complete = true;
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.terminate_on_self_bootout = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }
        let recovery_plist_path = PathBuf::from(
            rig.fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_plist
                .unwrap(),
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let (verified, material) = rig.build_release_material(None);
        let (res_rec, stdout_rec) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        [
                            "update",
                            "worker",
                            "--job",
                            &rig.job_id,
                            "--bridge-handoff-recovery",
                        ]
                        .map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        });
        assert_eq!(res_rec.unwrap(), ExitCode::from(75));
        assert_eq!(
            parse_bridge_json(&stdout_rec)["edge_cas_completion"],
            "unconfirmed"
        );
        assert_eq!(state.lock().unwrap().complete_calls, 1);

        let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert_eq!(journal_after.phase, BridgeTxPhase::Chosen);
        assert!(!journal_after.edge_complete_confirmed);
        assert!(journal_after.handoff_completed);
        assert!(!journal_after.business_admitted);
        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert!(disk_after.loaded && disk_after.running);
        assert_eq!(
            disk_after.loaded_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );
        assert!(disk_after.active_recovery_label.is_some());

        let store_meta_after = fs::metadata(rig.config.join("state.db")).unwrap();
        assert_eq!(store_meta_before.dev(), store_meta_after.dev());
        assert_eq!(store_meta_before.ino(), store_meta_after.ino());
        assert!(ledger_snapshot(&rig.config) == before_ledger);

        // New owner takeover confirms OwnerConfirmed and cleans up recovery.
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let owner_hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some(rig.target_version.clone()),
            launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
            match_self_vnode_to_target: true,
            cas_client_override: None,
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: true,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(None),
        });
        let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
        let _takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
            .unwrap()
            .unwrap();
        drop(_owner_guard);
        crate::state_store::unbind_bridge_business_store_for_test(&rig.config);
        assert!(
            rig.fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .is_none()
        );
        assert!(!recovery_plist_path.exists());
        rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
    }

    #[test]
    fn legacy_worker_early_recovery_covers_mid_switch_after_plist_crash() {
        let _guard = crate::test_env::lock();

        let mut rig = ProductionBridgeRig::new();
        let detached_owner = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.observe_real_pid_exit = true;
            disk_state.kill_owner_on_bootout = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
            &rig,
            owner_pid,
            &origin,
            "exit_after_plist_before_sync",
        );
        assert_eq!(status.code(), Some(79));

        let journal_mid = read_existing_bridge_journal(&rig.config)
            .unwrap()
            .expect("Claimed journal must exist");
        assert_eq!(journal_mid.phase, BridgeTxPhase::Claimed);
        assert_eq!(
            fs::read_link(rig.config.join("runtime/current")).unwrap(),
            Path::new("generations").join(&rig.gen_b)
        );
        assert!(fs::read_to_string(&rig.plist).unwrap().contains(&rig.gen_b));

        let disk_mid = rig.fake_launchd.read_state().unwrap();
        assert!(disk_mid.active_recovery_label.is_some());
        let recovery_plist_path = PathBuf::from(disk_mid.active_recovery_plist.unwrap());
        {
            let mut disk_state = rig.fake_launchd.read_state().unwrap();
            disk_state.terminate_on_self_bootout = true;
            rig.fake_launchd.write_state(&disk_state).unwrap();
        }

        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let (verified, material) = rig.build_release_material(None);
        let (res_rec, stdout_rec) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        [
                            "update",
                            "worker",
                            "--job",
                            &rig.job_id,
                            "--bridge-handoff-recovery",
                        ]
                        .map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        });
        assert_eq!(res_rec.unwrap(), ExitCode::from(75));
        assert_eq!(
            parse_bridge_json(&stdout_rec)["edge_cas_completion"],
            "confirmed"
        );
        let journal_after = read_existing_bridge_journal(&rig.config).unwrap().unwrap();
        assert_eq!(journal_after.phase, BridgeTxPhase::Chosen);
        assert!(journal_after.edge_complete_confirmed);
        assert!(journal_after.handoff_completed);
        let disk_after = rig.fake_launchd.read_state().unwrap();
        assert_eq!(
            disk_after.loaded_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );

        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let owner_hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some(rig.target_version.clone()),
            launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
            match_self_vnode_to_target: true,
            cas_client_override: None,
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: true,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(None),
        });
        let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
        let _takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
            .unwrap()
            .unwrap();
        drop(_owner_guard);
        crate::state_store::unbind_bridge_business_store_for_test(&rig.config);
        assert!(
            rig.fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .is_none()
        );
        assert!(!recovery_plist_path.exists());
        rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
    }

    #[test]
    fn legacy_worker_early_recovery_pre_switch_kill_preserves_f2a_and_cleans_up() {
        let _guard = crate::test_env::lock();

        // Subcase A: Recovery ticks before J2 arrives -> detects pre-switch Claimed + dead worker +
        // untouched source program, cleans up recovery files BEFORE self-bootout, leaves Claimed
        // journal untouched for J2 to retire under F2-A.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_recovery_scheduled_before_choose",
            );
            assert_eq!(status.code(), Some(83));

            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            let journal_mid = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("Claimed journal must exist");
            assert_eq!(journal_mid.phase, BridgeTxPhase::Claimed);

            let disk_mid = rig.fake_launchd.read_state().unwrap();
            let armed = disk_mid
                .active_recovery_label
                .clone()
                .expect("recovery must be armed right before commit_program_choice");
            let recovery_plist = PathBuf::from(disk_mid.active_recovery_plist.unwrap());
            assert!(recovery_plist.exists());
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.terminate_on_self_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let res_rec = legacy_worker::with_bridge_target_version("1.5.0", || {
                crate::run_public_argv(
                    [
                        "update",
                        "worker",
                        "--job",
                        &rig.job_id,
                        "--bridge-handoff-recovery",
                    ]
                    .map(str::to_owned),
                    |_| Ok(()),
                )
            })
            .unwrap();
            assert_eq!(res_rec, ExitCode::SUCCESS);

            // Recovery cleaned up its files-then-bootout without touching source program or journal.
            let disk_after_rec = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after_rec.active_recovery_label.is_none());
            assert!(disk_after_rec.files_remaining_at_self_cancel.is_empty());
            assert!(
                disk_after_rec
                    .recovery_events
                    .iter()
                    .any(|e| e == &format!("self_bootout_terminated:cancel:{armed}"))
            );
            assert!(!recovery_plist.exists());
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            assert_eq!(
                read_existing_bridge_journal(&rig.config)
                    .unwrap()
                    .unwrap()
                    .phase,
                BridgeTxPhase::Claimed
            );

            // Next worker J2 retires J1 cleanly (F2-A preserved) and executes fresh upgrade.
            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            assert_eq!(parse_bridge_json(&stdout_j2)["job"], j2_id);
            assert_eq!(
                UpdateStore::read_existing_job(&paths, &rig.job_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "failed"
            );
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
        }

        // Subcase B: J2 runs before recovery ticks -> `retire_pre_switch_bridge_journal_for_j2`
        // retires J1 AND cancels/removes J1's early-registered recovery agent & files before J2 runs.
        {
            let mut rig = ProductionBridgeRig::new();
            let detached_owner = std::mem::replace(
                &mut rig.owner_child,
                ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
            );
            let owner_pid = rig.fake_launchd.attach_owner(detached_owner);
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.observe_real_pid_exit = true;
                disk_state.kill_owner_on_bootout = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }

            let (_child_pid, status) = spawn_and_wait_bridge_crash_child(
                &rig,
                owner_pid,
                &origin,
                "exit_after_recovery_scheduled_before_choose",
            );
            assert_eq!(status.code(), Some(83));

            let j1_recovery_label = rig
                .fake_launchd
                .read_state()
                .unwrap()
                .active_recovery_label
                .expect("J1 early recovery must be armed");
            let j1_recovery_plist = rig.config.join(format!(
                "update/bridge-tx/handoff-recovery-{}.plist",
                rig.job_id
            ));
            assert!(j1_recovery_plist.exists());

            let paths = crate::paths::RuntimePaths::discover().unwrap();
            let j2_id = format!("{}-retry", rig.job_id);
            simulate_stock_v141_recovery(&paths, &rig.job_id, &j2_id, &rig.target_bytes, true);
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let (res_j2, stdout_j2) = crate::updater::capture_json_output_for_test(|| {
                legacy_worker::with_declared_bridge_context(
                    legacy_worker::DeclaredBridgeTestContext {
                        target_version: rig.target_version.clone(),
                        target_manifest: verified,
                        owner_pid: Some(owner_pid),
                        owner_pid_under_lease: None,
                        allow_named_instance: false,
                        worker_vnode_from_staged: true,
                        release_material: Some(material),
                        cas_client_override: Some(cas_client),
                        crash_point: None,
                        step_trace: Arc::new(Mutex::new(Vec::new())),
                        after_no_journal_hook: None,
                        sync_events: None,
                        launchd_override: None,
                    },
                    || {
                        crate::run_public_argv(
                            ["update", "worker", "--job", &j2_id].map(str::to_owned),
                            |_| Ok(()),
                        )
                    },
                )
            });
            assert_eq!(res_j2.unwrap(), ExitCode::from(75));
            assert_eq!(parse_bridge_json(&stdout_j2)["job"], j2_id);

            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(
                disk_after
                    .recovery_events
                    .iter()
                    .any(|e| e == &format!("cancel:{j1_recovery_label}")),
                "J2 retiring J1 must cancel J1's early-registered recovery agent: {:?}",
                disk_after.recovery_events
            );
            assert!(!j1_recovery_plist.exists());
            assert_eq!(
                disk_after.active_recovery_label.as_deref(),
                Some(format!("dev.herdr-mcp.update-worker.bridge-recovery.{j2_id}").as_str())
            );
            rig.fake_launchd.kill_and_reap_attached_owner(owner_pid);
        }
    }

    #[test]
    fn legacy_worker_pre_switch_lease_and_schedule_failures_leave_no_program_change() {
        let _guard = crate::test_env::lock();

        // Subcase A (F1 pre-switch lease failure): holding `ServiceMutationLease` fails before
        // any journal, recovery agent, or program change.
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let _held_lease =
                crate::service_manager::ServiceMutationLease::acquire(&rig.config).unwrap();

            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(err.starts_with("legacy_bridge_refused:lease:"), "{err}");
            assert!(read_existing_bridge_journal(&rig.config).unwrap().is_none());
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            let disk_after = rig.fake_launchd.read_state().unwrap();
            assert!(disk_after.active_recovery_label.is_none());
            assert!(
                !rig.config
                    .join(format!(
                        "update/bridge-tx/handoff-recovery-{}.plist",
                        rig.job_id
                    ))
                    .exists()
            );
        }

        // Subcase B: pre-switch `schedule_recovery_worker` error aborts BEFORE touching
        // `runtime/current` or split plist (`gen_a` remains intact).
        {
            let rig = ProductionBridgeRig::new();
            let owner_pid = rig.owner_child.0.id() as libc::pid_t;
            let state = Arc::new(Mutex::new(FakeEdgeServerState {
                records: HashMap::new(),
                consume_calls: 0,
                complete_calls: 0,
                mismatch_complete_echo: false,
                fail_complete: false,
            }));
            let origin = spawn_fake_edge_cas_server(
                Arc::clone(&state),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "sec_edge_test_credential",
            );
            {
                let mut disk_state = rig.fake_launchd.read_state().unwrap();
                disk_state.fail_schedule_recovery = true;
                rig.fake_launchd.write_state(&disk_state).unwrap();
            }
            let cas_client = EdgeCasClient::new(
                Url::parse(&origin).unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_edge_test_credential".to_owned(),
            )
            .unwrap();
            let (verified, material) = rig.build_release_material(None);
            let err = legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: Arc::new(Mutex::new(Vec::new())),
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: None,
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.starts_with("legacy_bridge_refused:handoff_launchd_state_unknown:"),
                "{err}"
            );
            assert_eq!(
                fs::read_link(rig.config.join("runtime/current")).unwrap(),
                Path::new("generations").join(&rig.gen_a)
            );
            assert_eq!(fs::read(&rig.plist).unwrap(), rig.plist_bytes);
            let journal = read_existing_bridge_journal(&rig.config)
                .unwrap()
                .expect("Claimed journal must remain pre-switch");
            assert_eq!(journal.phase, BridgeTxPhase::Claimed);
            assert!(
                rig.fake_launchd
                    .read_state()
                    .unwrap()
                    .active_recovery_label
                    .is_none()
            );
        }
    }

    #[test]
    fn legacy_worker_bridge_takeover_updates_runtime_generation_ledger_for_host_migrate() {
        let _guard = crate::test_env::lock();
        let mut rig = ProductionBridgeRig::new();
        let source_sha = sha256_bytes(&rig.source_bytes);
        let target_sha = sha256_bytes(&rig.target_bytes);
        let gen_a_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.gen_a)
            .join("herdr-mcp");
        rig.writer
            .stage_runtime_generation(
                &rig.gen_a,
                &gen_a_bin.to_string_lossy(),
                &source_sha,
                "service-install",
                10,
            )
            .unwrap();
        rig.writer
            .prepare_service_rollback(&crate::state_store::ServiceRollbackRecord {
                rollback_id: "rb-pre-bridge-source".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: rig.gen_a.clone(),
                server_plist_backup: None,
                watchdog_plist_backup: None,
                previous_current_target: None,
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 10,
                state: "prepared".to_owned(),
            })
            .unwrap();
        rig.writer
            .activate_runtime_generation_with_rollback(&rig.gen_a, Some("rb-pre-bridge-source"), 11)
            .unwrap();

        let owner_pid = rig.owner_child.0.id() as libc::pid_t;
        let old_child = std::mem::replace(
            &mut rig.owner_child,
            ChildGuard(Command::new("/usr/bin/true").spawn().unwrap()),
        );
        let state = Arc::new(Mutex::new(FakeEdgeServerState {
            records: HashMap::new(),
            consume_calls: 0,
            complete_calls: 0,
            mismatch_complete_echo: false,
            fail_complete: false,
        }));
        let origin = spawn_fake_edge_cas_server(
            Arc::clone(&state),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "sec_edge_test_credential",
        );
        let cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();
        let owner_cas_client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap();

        let owner_launchd_pid = Arc::new(Mutex::new(Some(owner_pid)));
        struct SplitHandoffLaunchd {
            config_dir: PathBuf,
            gen_b: String,
            old_owner: Mutex<Option<ChildGuard>>,
            loaded: Mutex<bool>,
            pid: Arc<Mutex<Option<libc::pid_t>>>,
            loaded_generation: Mutex<Option<String>>,
        }
        impl BridgeLaunchdOps for SplitHandoffLaunchd {
            fn inspect_job(&self, _label: &str) -> Result<BridgeLaunchdJobState, String> {
                let loaded = *self.loaded.lock().unwrap();
                let pid = *self.pid.lock().unwrap();
                Ok(BridgeLaunchdJobState {
                    loaded,
                    running: loaded && pid.is_some(),
                    pid,
                    loaded_generation: self.loaded_generation.lock().unwrap().clone(),
                })
            }

            fn bootout(
                &self,
                _label: &str,
                on_observed_pid: &mut dyn FnMut(libc::pid_t) -> Result<(), String>,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                let current_pid = *self.pid.lock().unwrap();
                if let Some(pid) = current_pid {
                    on_observed_pid(pid).map_err(legacy_worker::LaunchdOpError::Unknown)?;
                }
                if let Some(mut child) = self.old_owner.lock().unwrap().take() {
                    let _ = child.0.kill();
                    let _ = child.0.wait();
                }
                *self.loaded.lock().unwrap() = false;
                *self.pid.lock().unwrap() = None;
                *self.loaded_generation.lock().unwrap() = None;
                Ok(())
            }

            fn wait_owner_exited(
                &self,
                pid: u32,
                _start_sec: Option<u64>,
                _start_usec: Option<u64>,
            ) -> Result<(), String> {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    match crate::platform_observe_macos::observe_pid(pid as libc::pid_t) {
                        Err(crate::platform_observe_macos::ObserveError::ProcessGone) => {
                            return Ok(());
                        }
                        _ if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        other => {
                            return Err(format!("old owner {pid} did not exit: {other:?}"));
                        }
                    }
                }
            }

            fn bootstrap(
                &self,
                plist: &Path,
                _label: &str,
            ) -> Result<(), legacy_worker::LaunchdOpError> {
                let _ = &self.config_dir;
                let plist_gen = read_plist_runtime_generation(plist)
                    .map_err(legacy_worker::LaunchdOpError::Failed)?;
                assert_eq!(plist_gen.as_deref(), Some(self.gen_b.as_str()));
                *self.loaded.lock().unwrap() = true;
                *self.pid.lock().unwrap() = Some(std::process::id() as libc::pid_t);
                *self.loaded_generation.lock().unwrap() = plist_gen;
                Ok(())
            }
        }

        let fake_launchd = Arc::new(SplitHandoffLaunchd {
            config_dir: rig.config.clone(),
            gen_b: rig.gen_b.clone(),
            old_owner: Mutex::new(Some(old_child)),
            loaded: Mutex::new(true),
            pid: Arc::clone(&owner_launchd_pid),
            loaded_generation: Mutex::new(Some(rig.gen_a.clone())),
        });
        let (verified, material) = rig.build_release_material(None);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let (result, _) = crate::updater::capture_json_output_for_test(|| {
            legacy_worker::with_declared_bridge_context(
                legacy_worker::DeclaredBridgeTestContext {
                    target_version: rig.target_version.clone(),
                    target_manifest: verified,
                    owner_pid: Some(owner_pid),
                    owner_pid_under_lease: None,
                    allow_named_instance: false,
                    worker_vnode_from_staged: true,
                    release_material: Some(material),
                    cas_client_override: Some(cas_client),
                    crash_point: None,
                    step_trace: trace,
                    after_no_journal_hook: None,
                    sync_events: None,
                    launchd_override: Some(fake_launchd as Arc<dyn BridgeLaunchdOps>),
                },
                || {
                    crate::run_public_argv(
                        ["update", "worker", "--job", &rig.job_id].map(str::to_owned),
                        |_| Ok(()),
                    )
                },
            )
        });
        assert_eq!(result.unwrap(), ExitCode::from(75));

        // Before OwnerConfirmed / takeover finalization, worker must NOT mutate state.db ledger.
        assert_eq!(
            rig.writer
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            rig.gen_a
        );
        assert_eq!(
            rig.writer
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-pre-bridge-source"
        );

        let owner_hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some(rig.target_version.clone()),
            launchd_pid: Arc::clone(&owner_launchd_pid),
            match_self_vnode_to_target: true,
            cas_client_override: Some(owner_cas_client),
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: true,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(None),
        });
        let _owner_guard = install_bridge_owner_test_hook(&rig.config, owner_hook);
        let paths = crate::paths::RuntimePaths::discover().unwrap();
        let takeover = takeover_bridge_owner_before_business(&paths, &rig.config)
            .expect("new owner takeover must succeed after handoff")
            .expect("active bridge journal must admit takeover");

        // Bind a tiny local /health server for finalize_bridge_owner_takeover.
        let health_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bound_port = health_listener.local_addr().unwrap().port();
        let health_thread = std::thread::spawn(move || {
            use std::io::Write;
            if let Ok((mut stream, _)) = health_listener.accept() {
                let mut buf = [0u8; 512];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                );
            }
        });

        let bound_store = Arc::new(Mutex::new(
            crate::state_store::StateStore::open_in_dir(&rig.config, "state").unwrap(),
        ));
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        legacy_worker::finalize_bridge_owner_takeover(
            &takeover,
            &bound_store,
            bound_port,
            &shutdown_rx,
            || Ok(()),
        )
        .expect("bridge owner finalization must succeed");
        health_thread.join().unwrap();

        let store = bound_store.lock().unwrap();
        let active = store
            .active_runtime_generation()
            .unwrap()
            .expect("active runtime generation after bridge");
        let expected_target_path = rig
            .config
            .join("runtime/generations")
            .join(&rig.gen_b)
            .join("herdr-mcp");
        assert_eq!(active.generation_id, rig.gen_b);
        assert_eq!(active.sha256, target_sha);
        assert_eq!(
            active.runtime_path,
            expected_target_path.to_string_lossy().as_ref()
        );
        assert_eq!(active.source, "legacy-bridge");
        assert!(store.latest_ready_service_rollback().unwrap().is_none());
        drop(store);

        let conn = rusqlite::Connection::open(rig.config.join("state.db")).unwrap();
        let (prev_state, prev_deactivated): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, deactivated_at FROM runtime_generations WHERE generation_id = ?1",
                [&rig.gen_a],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(prev_state, "previous");
        assert!(prev_deactivated.is_some());
        let rb_state: String = conn
            .query_row(
                "SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-pre-bridge-source'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rb_state, "superseded");

        let home = rig.root.join("home");
        let (cfg, _) =
            crate::config::Config::read_only_for_instance(&paths.config_file, &paths.instance)
                .unwrap();
        let probes = crate::single_host::SingleHostLiveProbes {
            mcp_loaded: Some(true),
            mcp_running: Some(true),
            link_loaded: Some(true),
            ..Default::default()
        };
        let inventory = crate::migration_journal::preflight::capture_preflight_inventory(
            &home,
            &rig.config,
            &paths.instance,
            Some(&cfg),
            &probes,
            Some(false),
            1_000,
        );
        assert_eq!(
            inventory.generation_ledger.current_generation.as_deref(),
            Some(rig.gen_b.as_str())
        );
        assert_eq!(
            inventory
                .generation_ledger
                .ledger_active_generation
                .as_deref(),
            Some(rig.gen_b.as_str())
        );
        assert_eq!(
            inventory.generation_ledger.ledger_active_sha256.as_deref(),
            Some(target_sha.as_str())
        );
        assert!(inventory.generation_ledger.ready_rollback_id.is_none());
        assert!(
            !inventory
                .preflight_issues
                .iter()
                .any(|issue| issue == "generation_ledger_mismatch"),
            "unexpected generation_ledger_mismatch: {:?}",
            inventory.preflight_issues
        );
    }
}
