// Test-only, included inside app_tx::tests. The service and signer remain fake;
// the ledger writers below are distinct OS processes using real StateStore SQL.
use std::io::{Read as FenceRead, Write as FenceWrite};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};

const FENCE_HELPER: &str = "service_manager::macos::app_tx::tests::subprocess_writer_helper";
const FENCE_ROOT_ENV: &str = "HERDR_TEST_APP_TX_FENCE_ROOT";
const FENCE_ROLE_ENV: &str = "HERDR_TEST_APP_TX_FENCE_ROLE";
const FENCE_ACTION: &str = "app_tx_test_receipt";

fn fence_recv(channel: &mut UnixStream) -> u8 {
    let mut byte = [0; 1];
    channel
        .read_exact(&mut byte)
        .expect("writer barrier EOF or timeout");
    byte[0]
}

fn independently_visible(paths: &ServicePaths, marker: &str) -> i64 {
    let db = rusqlite::Connection::open_with_flags(
        paths.config_dir.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT count(*) FROM service_events WHERE action=?1 AND detail=?2",
        (FENCE_ACTION, marker),
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
#[ignore = "helper launched with a private Unix socket by the two writer-fence tests"]
fn subprocess_writer_helper() {
    let role = std::env::var(FENCE_ROLE_ENV).expect("missing isolated test role");
    assert!(matches!(role.as_str(), "owner" | "external"));
    let dir =
        fs::canonicalize(std::env::var_os(FENCE_ROOT_ENV).expect("missing isolated test dir"))
            .unwrap();
    let root = dir.parent().unwrap();
    assert_eq!(dir.file_name().unwrap(), "config");
    assert_eq!(
        root.parent().unwrap(),
        fs::canonicalize(std::env::temp_dir()).unwrap()
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("herdr-tcc3-writer-fence-")
    );
    assert!(dir.join("state.db").is_file());
    let sockfd: OwnedFd = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
    let mut channel = UnixStream::from(sockfd);
    channel
        .set_read_timeout(Some(std::time::Duration::from_secs(20)))
        .unwrap();
    // Old host owns an already-open connection. The independent CLI simulation
    // instead opens its own normal StateStore only when the cutover barrier fires.
    let old = (role == "owner").then(|| StateStore::open_in_dir(&dir, "state").unwrap());
    channel.write_all(b"R").unwrap();
    assert_eq!(fence_recv(&mut channel), b'G');
    channel.write_all(b"S").unwrap();
    let result = match old {
        Some(ref db) => {
            db.record_service_event(FENCE_ACTION, "ok", None, now_ms_i64(), Some(&role))
        }
        None => StateStore::open_in_dir(&dir, "state").and_then(|db| {
            db.record_service_event(FENCE_ACTION, "ok", None, now_ms_i64(), Some(&role))
        }),
    };
    match result {
        Ok(()) => channel.write_all(b"A").unwrap(),
        Err(e)
            if role == "external" && {
                let s = e.to_ascii_lowercase();
                ["database is locked", "database is busy", "write fence"]
                    .iter()
                    .any(|k| s.contains(k))
            } =>
        {
            eprintln!("writer explicitly rejected: {e}");
            channel.write_all(b"B").unwrap();
        }
        Err(e) => panic!("unexpected writer error, not a valid fence: {e}"),
    }
    drop(old);
}

struct FenceProbe {
    role: &'static str,
    paths: ServicePaths,
    channel: UnixStream,
    child: Child,
    ack: Option<bool>,
}

impl FenceProbe {
    fn start(paths: &ServicePaths, role: &'static str) -> Self {
        let (parent, child_end) = UnixStream::pair().unwrap();
        parent
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                FENCE_HELPER,
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FENCE_ROOT_ENV, &paths.config_dir)
            .env(FENCE_ROLE_ENV, role)
            .stdin(Stdio::from(OwnedFd::from(child_end)))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut p = Self {
            role,
            paths: paths.clone(),
            channel: parent,
            child,
            ack: None,
        };
        assert_ne!(p.child.id(), std::process::id());
        assert_eq!(fence_recv(&mut p.channel), b'R');
        p
    }

    fn reach(&mut self, role: &str, owner_pid: Option<u64>, old_stopped: bool) {
        if self.role != role || self.ack.is_some() {
            return;
        }
        if role == "owner" {
            assert_eq!(owner_pid, Some(u64::from(self.child.id())));
        } else {
            assert!(
                old_stopped,
                "independent write attempted before old owner stopped"
            );
        }
        // Record, but do not require, the premature snapshot on the old-owner
        // path: a repair is expected to reorder that snapshot after owner exit.
        let journal = read_active_app_transaction(&self.paths).unwrap();
        let snapshot = journal.as_ref().is_some_and(|j| {
            app_transactions_dir(&self.paths)
                .join(tx_snapshot_dir_name(&j.transaction_id))
                .is_dir()
        });
        if role == "external" {
            let j = journal.as_ref().expect("missing durable cutover intent");
            assert!(
                !j.cutover_committed && snapshot,
                "expected snapshot to terminal-commit window"
            );
        }
        self.channel.write_all(b"G").unwrap();
        assert_eq!(fence_recv(&mut self.channel), b'S');
        let ack = fence_recv(&mut self.channel);
        assert!(matches!(ack, b'A' | b'B'));
        assert!(
            self.child.wait().unwrap().success(),
            "writer subprocess failed"
        );
        let before = independently_visible(&self.paths, role);
        assert_eq!(
            before,
            if ack == b'A' { 1 } else { 0 },
            "receipt disagrees with independent pre-recovery read"
        );
        eprintln!(
            "FENCE_BEFORE role={role} coordinator_pid={} writer_pid={} old_stopped={old_stopped} snapshot_exists={snapshot} ack={} fresh_read={before}",
            std::process::id(),
            self.child.id(),
            ack == b'A'
        );
        self.ack = Some(ack == b'A');
    }
}

impl Drop for FenceProbe {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn exercise_two_process_ledger_rollback(role: &'static str) {
    let e = setup_active_app_env(&format!("writer-fence-{role}"));
    let probe = FenceProbe::start(&e.paths, role);
    if role == "owner" {
        e.ops.state.lock().unwrap().pid = Some(u64::from(probe.child.id()));
    }
    *e.ops.fence_probe.lock().unwrap() = Some(probe);
    e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
    let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
    assert!(
        err.contains("injected failure at RenameOldToBackup"),
        "{err}"
    );
    let journal = read_active_app_transaction(&e.paths).unwrap().unwrap();
    assert_eq!(journal.state, AppTransactionState::RolledBack);
    let ack = e
        .ops
        .fence_probe
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .ack
        .expect("barrier was not reached");
    if role == "owner" {
        assert!(ack, "expected old owner's in-flight final ACK");
    }
    let after = independently_visible(&e.paths, role);
    eprintln!(
        "FENCE_AFTER role={role} terminal={:?} ack={ack} fresh_read={after}",
        journal.state
    );
    assert_eq!(
        after,
        if ack { 1 } else { 0 },
        "rollback discarded an independently witnessed {role} ACK"
    );
}

#[test]
fn writer_fence_red_old_owner_final_ack_survives_rollback() {
    exercise_two_process_ledger_rollback("owner");
}

#[test]
fn writer_fence_red_independent_writer_ack_cannot_be_lost_in_cutover() {
    exercise_two_process_ledger_rollback("external");
}
