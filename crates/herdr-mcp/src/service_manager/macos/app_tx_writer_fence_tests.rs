// Test-only, included inside app_tx::tests. The service and signer remain fake;
// the ledger writers below are distinct OS processes using real StateStore SQL.
use std::io::Write as FenceWrite;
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
    assert!(matches!(role.as_str(), "owner" | "external" | "candidate"));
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

// Executable acceptance specification only. There is NO fake maintenance-proof
// issuer: the production implementation does not supply one at this commit.
#[derive(PartialEq, Eq)]
struct GuardSurface {
    pid: Option<u64>,
    stops: usize,
    boots: usize,
    generation: Option<PathBuf>,
    bundle: String,
    plist: String,
    marker: String,
    db_inode: u64,
    ledger: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    transactions: std::collections::BTreeMap<PathBuf, Vec<u8>>,
}

fn guard_surface(p: &ServicePaths, ops: &FakeAppTransactionOps) -> GuardSurface {
    use std::os::unix::fs::MetadataExt;
    let s = ops.state.lock().unwrap();
    let tx = app_transactions_dir(p);
    GuardSurface {
        pid: s.pid,
        stops: s.stop_calls.len(),
        boots: s.bootstrap_calls.len(),
        generation: current_target(p).unwrap(),
        bundle: bundle_manifest_sha256(&p.stable_app_bundle).unwrap(),
        plist: sha256_bytes(&fs::read(&p.plist).unwrap()),
        marker: sha256_bytes(&fs::read(app_layout_marker_path(p)).unwrap()),
        db_inode: fs::metadata(p.config_dir.join("state.db")).unwrap().ino(),
        ledger: snapshot_ledger_bytes(&p.config_dir),
        transactions: if tx.is_dir() {
            snapshot_dir_bytes(&tx)
        } else {
            Default::default()
        },
    }
}

fn require_undisturbed(before: &GuardSurface, after: &GuardSurface, status: &str, admitted: bool) {
    let host_ok = before.pid.is_some()
        && before.pid == after.pid
        && before.stops == after.stops
        && before.boots == after.boots;
    let disk_ok = before.generation == after.generation
        && before.bundle == after.bundle
        && before.plist == after.plist
        && before.marker == after.marker;
    let ledger_ok = before.db_inode == after.db_inode && before.ledger == after.ledger;
    let journal_ok = before.transactions == after.transactions;
    eprintln!(
        "MAINT_CONTRACT status={status} expected_disposition={admitted} same_host_no_stop={host_ok} unchanged_layout={disk_ok} identical_ledger={ledger_ok} unchanged_journal={journal_ok}"
    );
    assert!(
        admitted && host_ok && disk_ok && ledger_ok && journal_ok,
        "maintenance was not refused/deferred before touching the protected surface: {status}"
    );
}

fn rejected_without_maintenance<T>(r: &Result<T, String>) -> bool {
    r.as_ref()
        .err()
        .is_some_and(|s| s.contains("offline_maintenance_required"))
}

fn db_file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn assert_restored_owner_and_disk(
    paths: &ServicePaths,
    ops: &FakeAppTransactionOps,
    expected_gen: &str,
    before: &GuardSurface,
) {
    let s = ops.state.lock().unwrap();
    assert!(s.loaded, "restored owner is not loaded");
    assert!(s.pid.is_some(), "restored owner has no PID");
    assert_eq!(
        s.running_generation.as_deref(),
        Some(expected_gen),
        "restored owner generation mismatch"
    );
    drop(s);

    let after = guard_surface(paths, ops);
    assert_eq!(after.generation, before.generation, "generation mismatch");
    assert_eq!(after.bundle, before.bundle, "bundle bytes changed");
    assert_eq!(after.plist, before.plist, "plist bytes changed");
    assert_eq!(after.marker, before.marker, "layout marker bytes changed");
    assert!(
        sibling_temp_entries(&paths.applications_dir).is_empty(),
        "leftover sibling temp entries in applications dir"
    );
}

fn count_wal_commit_frames(wal_path: &Path) -> usize {
    let bytes = fs::read(wal_path).expect("expected state.db-wal to exist");
    assert!(bytes.len() >= 32, "WAL shorter than 32-byte header");
    let magic = u32::from_be_bytes(bytes[0..4].try_into().unwrap());
    assert!(
        matches!(magic, 0x377f_0682 | 0x377f_0683),
        "unexpected WAL magic {magic:#x}"
    );
    let version = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    assert_eq!(version, 3_007_000, "unexpected WAL format version");
    let page_size = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    assert!(
        page_size >= 512 && page_size.is_power_of_two(),
        "invalid WAL page size {page_size}"
    );
    let header_salt = &bytes[16..24];
    let frame_size = 24 + page_size;
    let mut offset = 32;
    let mut commits = 0;
    while offset + frame_size <= bytes.len() {
        let frame = &bytes[offset..offset + frame_size];
        if &frame[8..16] != header_salt {
            break;
        }
        let db_size_after_commit = u32::from_be_bytes(frame[4..8].try_into().unwrap());
        if db_size_after_commit > 0 {
            commits += 1;
        }
        offset += frame_size;
    }
    commits
}

const ABORT_COMMIT_TRIGGER_SQL: &str = "
CREATE TRIGGER test_abort_commit_tx
BEFORE INSERT ON service_events
WHEN NEW.action = 'generation_transition'
BEGIN
    SELECT RAISE(ABORT, 'injected_single_tx_abort');
END;";

fn install_generation_transition_abort_trigger(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path)
        .unwrap_or_else(|e| panic!("cannot open {} to install abort trigger: {e}", db_path.display()));
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_else(|e| panic!("cannot set 2s busy_timeout on {}: {e}", db_path.display()));
    conn.execute_batch(ABORT_COMMIT_TRIGGER_SQL)
        .unwrap_or_else(|e| panic!("cannot install abort trigger on {}: {e}", db_path.display()));
}

fn drop_generation_transition_abort_trigger(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path)
        .unwrap_or_else(|e| panic!("cannot open {} to drop abort trigger: {e}", db_path.display()));
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_else(|e| panic!("cannot set 2s busy_timeout on {}: {e}", db_path.display()));
    conn.execute_batch("DROP TRIGGER IF EXISTS test_abort_commit_tx;")
        .unwrap_or_else(|e| panic!("cannot drop abort trigger on {}: {e}", db_path.display()));
}

#[derive(Debug, PartialEq, Eq)]
struct LedgerCounts {
    active_gen: Option<String>,
    generations_total: i64,
    rollbacks_total: i64,
    ready_rollbacks: i64,
    transitions_total: i64,
}

fn read_ledger_counts(conn: &rusqlite::Connection) -> LedgerCounts {
    let active_gen = conn
        .query_row(
            "SELECT generation_id FROM runtime_generations WHERE state = 'active'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok();
    let generations_total: i64 = conn
        .query_row("SELECT count(*) FROM runtime_generations", [], |r| r.get(0))
        .unwrap();
    let rollbacks_total: i64 = conn
        .query_row("SELECT count(*) FROM service_rollbacks", [], |r| r.get(0))
        .unwrap();
    let ready_rollbacks: i64 = conn
        .query_row(
            "SELECT count(*) FROM service_rollbacks WHERE state = 'ready'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let transitions_total: i64 = conn
        .query_row(
            "SELECT count(*) FROM service_events WHERE action = 'generation_transition'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    LedgerCounts {
        active_gen,
        generations_total,
        rollbacks_total,
        ready_rollbacks,
        transitions_total,
    }
}

fn read_ledger_counts_via_snapshot(config_dir: &Path) -> LedgerCounts {
    let store = StateStore::open_existing_for_service_preflight(config_dir).unwrap();
    let active_gen = store
        .active_runtime_generation()
        .unwrap()
        .map(|g| g.generation_id);
    let generations_total = store
        .scalar_i64("SELECT count(*) FROM runtime_generations")
        .unwrap()
        .unwrap();
    let rollbacks_total = store
        .scalar_i64("SELECT count(*) FROM service_rollbacks")
        .unwrap()
        .unwrap();
    let ready_rollbacks = store
        .scalar_i64("SELECT count(*) FROM service_rollbacks WHERE state = 'ready'")
        .unwrap()
        .unwrap();
    let transitions_total = store
        .scalar_i64("SELECT count(*) FROM service_events WHERE action = 'generation_transition'")
        .unwrap()
        .unwrap();
    LedgerCounts {
        active_gen,
        generations_total,
        rollbacks_total,
        ready_rollbacks,
        transitions_total,
    }
}

#[test]
fn maintenance_contract_update_without_proof_must_leave_healthy_owner_and_disk_intact() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Arc;

    let e = setup_active_app_env("guard-update");
    let db_path = e.paths.config_dir.join("state.db");

    // Phase A: Zero business-DB writes before Commit + healthy owner & disk intact on failure.
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
    let before = guard_surface(&e.paths, &e.ops);
    let commit_reached = Arc::new(Mutex::new(false));
    {
        let db_path = db_path.clone();
        let config_dir = e.paths.config_dir.clone();
        let before_inode = before.db_inode;
        let before_ledger = before.ledger.clone();
        let commit_reached = Arc::clone(&commit_reached);
        *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| {
            assert_eq!(
                db_file_mode(&db_path),
                0o640,
                "precommit update touched state.db mode at {point:?}"
            );
            assert_eq!(
                fs::metadata(&db_path).unwrap().ino(),
                before_inode,
                "precommit update changed state.db inode at {point:?}"
            );
            assert!(
                snapshot_ledger_bytes(&config_dir) == before_ledger,
                "precommit update wrote state.db or sidecars at {point:?}"
            );
            if point == AppTxFailurePoint::Commit {
                *commit_reached.lock().unwrap() = true;
            }
        }));
    }
    e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);
    let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    assert!(err.contains("injected failure at Commit"), "{err}");
    assert!(
        *commit_reached.lock().unwrap(),
        "expected Commit checkpoint to be reached"
    );
    assert_restored_owner_and_disk(&e.paths, &e.ops, &e.gen_a, &before);
    assert_eq!(db_file_mode(&db_path), 0o640);
    assert_eq!(fs::metadata(&db_path).unwrap().ino(), before.db_inode);
    assert!(snapshot_ledger_bytes(&e.paths.config_dir) == before.ledger);
    let aborted_j = read_active_app_transaction(&e.paths).unwrap().unwrap();
    assert_eq!(aborted_j.state, AppTransactionState::RolledBack);
    assert!(!aborted_j.cutover_committed);
    let recovery = aborted_j.recovery.as_ref().unwrap();
    assert!(!recovery.ledger_restore_proven);
    assert!(recovery.ledger_files.is_empty());

    // Phase B1: Single-transaction atomicity on mid-commit failure (no partial DB writes).
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    e.ops.state.lock().unwrap().fail_at = None;
    let counts_before = read_ledger_counts_via_snapshot(&e.paths.config_dir);
    assert_eq!(counts_before.active_gen.as_deref(), Some(e.gen_a.as_str()));
    install_generation_transition_abort_trigger(&db_path);
    let abort_err =
        run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
    assert!(
        abort_err.contains("injected_single_tx_abort"),
        "{abort_err}"
    );
    assert_eq!(
        read_ledger_counts_via_snapshot(&e.paths.config_dir),
        counts_before,
        "failed update commit leaked partial database mutations"
    );
    assert_restored_owner_and_disk(&e.paths, &e.ops, &e.gen_a, &before);
    drop_generation_transition_abort_trigger(&db_path);

    // Phase B2: Commit executes in a single SQLite transaction (1 WAL commit frame + snapshot isolation).
    let single_tx_verified = Arc::new(Mutex::new(false));
    let observer_slot: Arc<Mutex<Option<rusqlite::Connection>>> = Arc::new(Mutex::new(None));
    {
        let db_path = db_path.clone();
        let wal_path = e.paths.config_dir.join("state.db-wal");
        let gen_a = e.gen_a.clone();
        let single_tx_verified = Arc::clone(&single_tx_verified);
        let observer_slot = Arc::clone(&observer_slot);
        *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| match point {
            AppTxFailurePoint::Commit => {
                let obs = rusqlite::Connection::open(&db_path).unwrap_or_else(|e| {
                    panic!(
                        "update Commit observer cannot open {}: {e}",
                        db_path.display()
                    )
                });
                obs.busy_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_else(|e| {
                        panic!("update Commit observer busy_timeout failed: {e}")
                    });
                obs.execute_batch("BEGIN DEFERRED;")
                    .unwrap_or_else(|e| panic!("update Commit observer BEGIN DEFERRED failed: {e}"));
                assert_eq!(read_ledger_counts(&obs), counts_before);
                *observer_slot.lock().unwrap() = Some(obs);
            }
            AppTxFailurePoint::AfterDbCommitBeforeJournal => {
                assert_eq!(
                    count_wal_commit_frames(&wal_path),
                    1,
                    "update commit did not execute as a single SQLite WAL transaction"
                );
                let obs = observer_slot
                    .lock()
                    .unwrap()
                    .take()
                    .expect("missing WAL observer");
                // Snapshot isolation: pinned pre-commit reader sees none of the updates yet.
                assert_eq!(read_ledger_counts(&obs), counts_before);
                obs.execute_batch("END;")
                    .unwrap_or_else(|e| panic!("update AfterDbCommit observer END failed: {e}"));
                let after = read_ledger_counts(&obs);
                assert_ne!(after.active_gen.as_deref(), Some(gen_a.as_str()));
                assert_eq!(after.generations_total, counts_before.generations_total + 1);
                assert_eq!(after.rollbacks_total, counts_before.rollbacks_total + 1);
                assert_eq!(after.ready_rollbacks, 1);
                assert_eq!(after.transitions_total, counts_before.transitions_total + 1);
                let old_state: String = obs
                    .query_row(
                        "SELECT state FROM runtime_generations WHERE generation_id = ?1",
                        [&gen_a],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(old_state, "previous");
                drop(obs);
                *single_tx_verified.lock().unwrap() = true;
            }
            _ => {}
        }));
    }
    let res = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    assert!(res["ok"] == true);
    assert!(
        *single_tx_verified.lock().unwrap(),
        "single-transaction commit verification did not run"
    );
}

#[test]
fn maintenance_contract_rollback_without_proof_must_leave_healthy_owner_and_disk_intact() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Arc;

    let e = setup_active_app_env("guard-rollback");
    let update_res = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
    let gen_b = update_res["generation"].as_str().unwrap().to_owned();
    let rollback_id = update_res["rollback_id"].as_str().unwrap().to_owned();
    let db_path = e.paths.config_dir.join("state.db");

    // Phase A: Zero business-DB writes before Commit + healthy owner & disk intact on failure.
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
    let before = guard_surface(&e.paths, &e.ops);
    let commit_reached = Arc::new(Mutex::new(false));
    {
        let db_path = db_path.clone();
        let config_dir = e.paths.config_dir.clone();
        let before_inode = before.db_inode;
        let before_ledger = before.ledger.clone();
        let commit_reached = Arc::clone(&commit_reached);
        *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| {
            assert_eq!(
                db_file_mode(&db_path),
                0o640,
                "precommit rollback touched state.db mode at {point:?}"
            );
            assert_eq!(
                fs::metadata(&db_path).unwrap().ino(),
                before_inode,
                "precommit rollback changed state.db inode at {point:?}"
            );
            assert!(
                snapshot_ledger_bytes(&config_dir) == before_ledger,
                "precommit rollback wrote state.db or sidecars at {point:?}"
            );
            if point == AppTxFailurePoint::Commit {
                *commit_reached.lock().unwrap() = true;
            }
        }));
    }
    e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);
    let err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
    assert!(err.contains("injected failure at Commit"), "{err}");
    assert!(
        *commit_reached.lock().unwrap(),
        "expected Commit checkpoint to be reached"
    );
    assert_restored_owner_and_disk(&e.paths, &e.ops, &gen_b, &before);
    assert_eq!(db_file_mode(&db_path), 0o640);
    assert_eq!(fs::metadata(&db_path).unwrap().ino(), before.db_inode);
    assert!(snapshot_ledger_bytes(&e.paths.config_dir) == before.ledger);
    let aborted_j = read_active_app_transaction(&e.paths).unwrap().unwrap();
    assert_eq!(aborted_j.state, AppTransactionState::RolledBack);
    assert!(!aborted_j.cutover_committed);
    let recovery = aborted_j.recovery.as_ref().unwrap();
    assert!(!recovery.ledger_restore_proven);
    assert!(recovery.ledger_files.is_empty());

    // Phase B1: Single-transaction atomicity on mid-commit failure (no partial DB writes).
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    e.ops.state.lock().unwrap().fail_at = None;
    let counts_before = read_ledger_counts_via_snapshot(&e.paths.config_dir);
    assert_eq!(counts_before.active_gen.as_deref(), Some(gen_b.as_str()));
    install_generation_transition_abort_trigger(&db_path);
    let abort_err = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap_err();
    assert!(
        abort_err.contains("injected_single_tx_abort"),
        "{abort_err}"
    );
    assert_eq!(
        read_ledger_counts_via_snapshot(&e.paths.config_dir),
        counts_before,
        "failed rollback commit leaked partial database mutations"
    );
    {
        let store = StateStore::open_existing_for_service_preflight(&e.paths.config_dir).unwrap();
        assert_eq!(
            store.latest_ready_service_rollback().unwrap().unwrap().rollback_id,
            rollback_id
        );
    }
    assert_restored_owner_and_disk(&e.paths, &e.ops, &gen_b, &before);
    drop_generation_transition_abort_trigger(&db_path);

    // Phase B2: Commit executes in a single SQLite transaction (1 WAL commit frame + snapshot isolation).
    let single_tx_verified = Arc::new(Mutex::new(false));
    let observer_slot: Arc<Mutex<Option<rusqlite::Connection>>> = Arc::new(Mutex::new(None));
    {
        let db_path = db_path.clone();
        let wal_path = e.paths.config_dir.join("state.db-wal");
        let gen_a = e.gen_a.clone();
        let gen_b = gen_b.clone();
        let rollback_id = rollback_id.clone();
        let single_tx_verified = Arc::clone(&single_tx_verified);
        let observer_slot = Arc::clone(&observer_slot);
        *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |_ops, point| match point {
            AppTxFailurePoint::Commit => {
                let obs = rusqlite::Connection::open(&db_path).unwrap_or_else(|e| {
                    panic!(
                        "rollback Commit observer cannot open {}: {e}",
                        db_path.display()
                    )
                });
                obs.busy_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_else(|e| {
                        panic!("rollback Commit observer busy_timeout failed: {e}")
                    });
                obs.execute_batch("BEGIN DEFERRED;").unwrap_or_else(|e| {
                    panic!("rollback Commit observer BEGIN DEFERRED failed: {e}")
                });
                assert_eq!(read_ledger_counts(&obs), counts_before);
                *observer_slot.lock().unwrap() = Some(obs);
            }
            AppTxFailurePoint::AfterDbCommitBeforeJournal => {
                assert_eq!(
                    count_wal_commit_frames(&wal_path),
                    1,
                    "rollback commit did not execute as a single SQLite WAL transaction"
                );
                let obs = observer_slot
                    .lock()
                    .unwrap()
                    .take()
                    .expect("missing WAL observer");
                // Snapshot isolation: pinned pre-commit reader still sees gen_b active and rollback ready.
                assert_eq!(read_ledger_counts(&obs), counts_before);
                obs.execute_batch("END;")
                    .unwrap_or_else(|e| panic!("rollback AfterDbCommit observer END failed: {e}"));
                let after = read_ledger_counts(&obs);
                assert_eq!(after.active_gen.as_deref(), Some(gen_a.as_str()));
                assert_eq!(after.generations_total, counts_before.generations_total);
                assert_eq!(after.rollbacks_total, counts_before.rollbacks_total);
                assert_eq!(after.ready_rollbacks, 0);
                assert_eq!(after.transitions_total, counts_before.transitions_total + 1);
                let new_state: String = obs
                    .query_row(
                        "SELECT state FROM runtime_generations WHERE generation_id = ?1",
                        [&gen_b],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(new_state, "rolled_back");
                let rb_state: String = obs
                    .query_row(
                        "SELECT state FROM service_rollbacks WHERE rollback_id = ?1",
                        [&rollback_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(rb_state, "consumed");
                drop(obs);
                *single_tx_verified.lock().unwrap() = true;
            }
            _ => {}
        }));
    }
    let res = rollback_app_bundle(&e.paths, &e.lease, &e.ops).unwrap();
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    assert_eq!(res["to_generation"], e.gen_a);
    assert!(
        *single_tx_verified.lock().unwrap(),
        "single-transaction rollback commit verification did not run"
    );
}

#[test]
fn maintenance_contract_pending_journal_service_mutation_must_not_rewind_online() {
    let s = seed_crashed_update(
        "guard-pending-mutation",
        AppBundleRenameStage::OldHostStopped,
        false,
    );
    let p = &s.env.paths;
    let before = guard_surface(p, &s.fresh_ops);
    let r = recover_unfinished_app_transaction_if_needed(p, &s.env.lease, &s.fresh_ops);
    let status = r
        .as_ref()
        .err()
        .map(String::as_str)
        .unwrap_or("attempted online recovery");
    require_undisturbed(
        &before,
        &guard_surface(p, &s.fresh_ops),
        status,
        rejected_without_maintenance(&r),
    );
}

#[test]
fn maintenance_contract_pending_journal_same_owner_start_must_not_restore_over_healthy_service() {
    let s = seed_crashed_update(
        "guard-pending-start",
        AppBundleRenameStage::OldHostStopped,
        false,
    );
    let p = &s.env.paths;
    drop(s.env.lease);
    let before = guard_surface(p, &s.fresh_ops);
    let r = recover_app_transaction_on_host_start_in(
        p,
        &s.fresh_ops,
        before.pid.unwrap(),
        Some(&s.env.gen_a),
    );
    let status = r.as_ref().err().map(String::as_str).unwrap_or("proceed");
    // Same, verified generation may continue *without* modifying the journal/DB.
    require_undisturbed(
        &before,
        &guard_surface(p, &s.fresh_ops),
        status,
        matches!(r, Ok(HostStartRecoveryAction::Proceed)) || rejected_without_maintenance(&r),
    );
}

#[test]
fn orphan_quarantine_refuses_twice_without_recreating_missing_lease_file() {
    let s = seed_crashed_update("q-stable", AppBundleRenameStage::OldHostStopped, false);
    let p = &s.env.paths;
    drop(s.env.lease);
    let lock = p
        .config_dir
        .join(crate::service_manager::MUTATION_LOCK_FILE);
    fs::remove_file(&lock).unwrap(); // only the isolated fixture's abandoned coordination file
    let before = guard_surface(p, &s.fresh_ops);
    for _ in 0..2 {
        let a = ServiceMutationLease::acquire(&p.config_dir);
        assert!(rejected_without_maintenance(&a));
        let b = recover_app_transaction_on_host_start_in(
            p,
            &s.fresh_ops,
            before.pid.unwrap(),
            Some(&s.env.gen_a),
        );
        assert!(rejected_without_maintenance(&b));
        assert!(!lock.exists(), "refusal created a new lease file");
        require_undisturbed(
            &before,
            &guard_surface(p, &s.fresh_ops),
            "offline_maintenance_required",
            true,
        );
    }
}

#[test]
fn orphan_quarantine_clean_journal_is_not_quarantined() {
    let e = setup_active_app_env("q-clean");
    assert!(read_active_app_transaction(&e.paths).unwrap().is_none());
    let before = guard_surface(&e.paths, &e.ops);
    assert_eq!(
        recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap(),
        AppTxRecoveryOutcome::Clean
    );
    assert_eq!(
        recover_app_transaction_on_host_start_in(
            &e.paths,
            &e.ops,
            before.pid.unwrap(),
            Some(&e.gen_a)
        )
        .unwrap(),
        HostStartRecoveryAction::Proceed
    );
    require_undisturbed(
        &before,
        &guard_surface(&e.paths, &e.ops),
        "clean/proceed",
        true,
    );
}

#[test]
fn maintenance_litmus_candidate_must_not_ack_business_writes_precommit() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Arc;

    let mut e = setup_active_app_env("writer-fence-candidate");
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    e.paths.port = port;
    let updated_plist = build_updated_app_plist(
        &e.paths,
        &describe_service(Some(&e.plist_a), &e.paths).unwrap(),
        &e.gen_a,
    )
    .unwrap();
    fs::write(&e.paths.plist, &updated_plist).unwrap();
    e.plist_a = updated_plist;

    let db_path = e.paths.config_dir.join("state.db");
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
    let db_inode_before = fs::metadata(&db_path).unwrap().ino();
    let ledger_before = snapshot_ledger_bytes(&e.paths.config_dir);

    *e.ops.real_candidate_config.lock().unwrap() = Some(RealCandidateConfig {
        home: e.paths.home.clone(),
        config_dir: e.paths.config_dir.clone(),
        applications_dir: e.paths.applications_dir.clone(),
        instance: e.paths.instance.name().unwrap().to_owned(),
        port,
        expected_ledger_before: ledger_before.clone(),
    });
    e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::Commit);

    let probed = Arc::new(Mutex::new(false));
    {
        let paths = e.paths.clone();
        let db_path = db_path.clone();
        let ledger_before = ledger_before.clone();
        let probed = Arc::clone(&probed);
        *e.ops.checkpoint_hook.lock().unwrap() = Some(Box::new(move |ops, point| {
            if point != AppTxFailurePoint::Commit {
                return;
            }
            let j = read_active_app_transaction(&paths).unwrap().unwrap();
            assert_eq!(j.state, AppTransactionState::InProgress);
            assert!(!j.cutover_committed);
            assert_eq!(
                j.app_bundle.rename_stage,
                AppBundleRenameStage::Bootstrapped
            );

            let candidate_pid = {
                let guard = ops.real_candidate_child.lock().unwrap();
                let active = guard
                    .as_ref()
                    .expect("expected live PrecommitHealthOnly candidate child");
                assert!(active.observed_precommit_503);
                u64::from(active.child.id())
            };

            let client = reqwest::blocking::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(1))
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .unwrap();

            let health_resp = client
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .unwrap_or_else(|e| {
                    panic!(
                        "precommit GET /health timed out or failed on 127.0.0.1:{port} (pid={candidate_pid}): {e}"
                    )
                });
            assert_eq!(health_resp.status(), reqwest::StatusCode::OK);
            let health: Value = health_resp.json().unwrap();
            assert_eq!(health["ok"], true);
            assert_eq!(health["precommit"]["mode"], "health_only");
            assert_eq!(health["precommit"]["business_admitted"], false);
            assert_eq!(health["precommit"]["transaction_id"], j.transaction_id);
            assert_eq!(
                health["precommit"]["generation_id"],
                j.app_bundle.new_generation_id
            );
            assert_eq!(health["precommit"]["pid"], candidate_pid);
            assert_eq!(health["single_host"]["precommit_health_only"], true);
            assert_eq!(health["single_host"]["business_admitted"], false);
            assert_eq!(health["single_host"]["subsystems"]["mcp"]["running"], false);

            for (id, method, params) in [
                (
                    1,
                    "initialize",
                    json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": { "name": "precommit-litmus", "version": "1.0" }
                    }),
                ),
                (
                    2,
                    "tools/call",
                    json!({
                        "name": "herdr_mcp.continuity.write",
                        "arguments": { "summary": "must-not-ack-precommit" }
                    }),
                ),
            ] {
                let mcp_resp = client
                    .post(format!("http://127.0.0.1:{port}/mcp"))
                    .header("Authorization", "Bearer isolated-precommit-test-only")
                    .header("Accept", "application/json, text/event-stream")
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": method,
                        "params": params
                    }))
                    .send()
                    .unwrap_or_else(|e| {
                        panic!(
                            "precommit POST /mcp ({method}) timed out or failed on 127.0.0.1:{port} (pid={candidate_pid}): {e}"
                        )
                    });
                assert_eq!(
                    mcp_resp.status(),
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    "precommit {method} must fail with 503"
                );
                let body: Value = mcp_resp.json().unwrap();
                assert_eq!(body["ok"], false);
                assert_eq!(body["error"], "precommit_business_not_admitted");
                assert_eq!(body["transaction_id"], j.transaction_id);
            }

            assert_eq!(
                db_file_mode(&db_path),
                0o640,
                "PrecommitHealthOnly candidate opened StateStore before commit"
            );
            assert_eq!(fs::metadata(&db_path).unwrap().ino(), db_inode_before);
            assert!(snapshot_ledger_bytes(&paths.config_dir) == ledger_before);

            // Prevent pre-commit restoration of the old fake owner from spawning a second
            // real host process (which would legitimately open StateStore after recovery).
            *ops.real_candidate_config.lock().unwrap() = None;
            *probed.lock().unwrap() = true;
        }));
    }

    let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
    *e.ops.checkpoint_hook.lock().unwrap() = None;
    assert!(err.contains("injected failure at Commit"), "{err}");
    assert!(*probed.lock().unwrap(), "Commit probe never executed");
    assert!(
        e.ops.real_candidate_child.lock().unwrap().is_none(),
        "precommit candidate child was not stopped on rollback"
    );
    let j = read_active_app_transaction(&e.paths).unwrap().unwrap();
    assert_eq!(j.state, AppTransactionState::RolledBack);
    assert!(!j.cutover_committed);
    assert_eq!(db_file_mode(&db_path), 0o640);
    assert_eq!(fs::metadata(&db_path).unwrap().ino(), db_inode_before);
    assert!(snapshot_ledger_bytes(&e.paths.config_dir) == ledger_before);
    assert_eq!(independently_visible(&e.paths, "candidate"), 0);
}

fn postcommit_receipt(p: &ServicePaths) {
    let mut w = FenceProbe::start(p, "external");
    w.channel.write_all(b"G").unwrap();
    assert_eq!(fence_recv(&mut w.channel), b'S');
    assert_eq!(fence_recv(&mut w.channel), b'A');
    assert!(w.child.wait().unwrap().success());
    assert_eq!(independently_visible(p, "external"), 1);
}

fn downgrade_with_postcommit_ack(fail: bool) {
    let e = setup_active_app_env("writer-fence-downgrade");
    run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap();
    postcommit_receipt(&e.paths);
    let before = guard_surface(&e.paths, &e.ops);
    if fail {
        e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
    }
    let res = rollback_app_bundle(&e.paths, &e.lease, &e.ops);
    let after = guard_surface(&e.paths, &e.ops);
    if rejected_without_maintenance(&res) {
        require_undisturbed(&before, &after, "refused downgrade", true);
    } else if fail {
        assert!(
            res.unwrap_err()
                .contains("injected failure at RenameOldToBackup")
        );
        assert_eq!(after.generation, before.generation);
        assert!(
            after.ledger == before.ledger,
            "failed rollback must restore its own entry ledger bytes"
        );
    } else {
        assert_eq!(res.unwrap()["to_generation"], e.gen_a);
    }
    let count = independently_visible(&e.paths, "external");
    eprintln!("POSTCOMMIT_ACK injected_rollback_failure={fail} fresh_read_after={count}");
    assert_eq!(
        count, 1,
        "downgrade discarded newer independently ACKed state"
    );
}
#[test]
fn maintenance_litmus_successful_downgrade_preserves_postcommit_ack() {
    downgrade_with_postcommit_ack(false)
}
#[test]
fn maintenance_litmus_failed_downgrade_restores_own_starting_bytes_and_ack() {
    downgrade_with_postcommit_ack(true)
}

#[test]
fn quarantine_terminal_proof_committed_journal_pointer_split_still_reaps_without_relaunch() {
    let s = seed_crashed_update("q-committed-pointer", AppBundleRenameStage::Committed, true);
    let p = &s.env.paths;
    let o = &s.fresh_ops;
    let parent = app_transactions_dir(p);
    let snap = parent.join(tx_snapshot_dir_name(&s.tx_id));
    let ptr = fs::read(parent.join(ACTIVE_APP_TX_FILE)).unwrap();
    o.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalBeforePointer);
    let err = recover_unfinished_app_transaction_if_needed(p, &s.env.lease, o).unwrap_err();
    assert!(err.contains("TerminalBeforePointer"), "{err}");
    assert_eq!(
        read_active_app_transaction(p).unwrap().unwrap().state,
        AppTransactionState::Committed
    );
    assert_eq!(ptr, fs::read(parent.join(ACTIVE_APP_TX_FILE)).unwrap());
    assert!(snap.exists());
    let n = o.state.lock().unwrap().bootstrap_calls.len();
    o.state.lock().unwrap().fail_at = None;
    assert_eq!(
        recover_unfinished_app_transaction_if_needed(p, &s.env.lease, o).unwrap(),
        AppTxRecoveryOutcome::Clean
    );
    assert!(!snap.exists());
    assert_eq!(n, o.state.lock().unwrap().bootstrap_calls.len());
}

#[test]
fn quarantine_terminal_proof_owned_rollback_pointer_failure_and_terminal_gc_are_not_orphan_replay()
{
    let e = setup_active_app_env("q-rolledback-owned");
    e.ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::RenameOldToBackup);
    // Fail the same live coordinator's activation, then interrupt its in-process
    // rollback after RolledBack is persisted and before the pointer write.
    // Never ask a detached coordinator to manufacture this terminal state.
    *e.ops.extra_inprocess_fault.lock().unwrap() = Some(AppTxFailurePoint::TerminalBeforePointer);
    let err = run_app_bundle_update(&e.paths, &e.lease, &e.bin_b, "1.5.1", &e.ops).unwrap_err();
    assert!(err.contains("TerminalBeforePointer"), "{err}");
    let j = read_active_app_transaction(&e.paths).unwrap().unwrap();
    assert_eq!(j.state, AppTransactionState::RolledBack);
    assert!(!j.cutover_committed);
    let parent = app_transactions_dir(&e.paths);
    let snap = parent.join(tx_snapshot_dir_name(&j.transaction_id));
    assert!(snap.is_dir());
    let n = e.ops.state.lock().unwrap().bootstrap_calls.len();
    let ledger = snapshot_ledger_bytes(&e.paths.config_dir);
    e.ops.state.lock().unwrap().fail_at = None;
    *e.ops.extra_inprocess_fault.lock().unwrap() = None;
    set_terminal_sync_fault(
        &e.ops,
        AppTransactionKind::Update,
        AppTransactionState::RolledBack,
        &parent,
    );
    for _ in 0..2 {
        let err =
            recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap_err();
        assert!(err.contains("injected cleanup fsync"), "{err}");
        assert!(!snap.exists());
    }
    *e.ops.cleanup_sync_fault.lock().unwrap() = None;
    assert_eq!(
        recover_unfinished_app_transaction_if_needed(&e.paths, &e.lease, &e.ops).unwrap(),
        AppTxRecoveryOutcome::Clean
    );
    assert_eq!(n, e.ops.state.lock().unwrap().bootstrap_calls.len());
    assert!(ledger == snapshot_ledger_bytes(&e.paths.config_dir));
}

#[test]
fn cli_quarantine_precheck_does_not_reap_or_serve_a_known_orphan() {
    let s = seed_crashed_update("q-cli-spy", AppBundleRenameStage::OldHostStopped, false);
    let p = &s.env.paths;
    drop(s.env.lease);
    let before = guard_surface(p, &s.fresh_ops);
    let reaped = std::cell::Cell::new(false);
    let served = std::cell::Cell::new(false);
    let r = crate::candidate_startup_with_precheck(
        Ok(crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        }),
        || precheck_app_journal_before_host_reap(&p.config_dir),
        || reaped.set(true),
        |_| {
            served.set(true);
            Ok(())
        },
    );
    eprintln!(
        "HOST_OUTER_SPY refused={} reap={} serve={}",
        rejected_without_maintenance(&r),
        reaped.get(),
        served.get()
    );
    assert!(rejected_without_maintenance(&r));
    assert!(!reaped.get());
    assert!(!served.get());
    require_undisturbed(
        &before,
        &guard_surface(p, &s.fresh_ops),
        "outer guard",
        true,
    );
}

#[test]
fn legacy_scope_boundary_fresh_cli_only_and_corrupt_plist() {
    let root = isolated_root("legacy-scope");
    let _cleanup = RootCleanup(root.clone());
    let p = ServicePaths::for_values(
        InstanceId::parse("legacy-scope").unwrap(),
        root.join("home"),
        root.join("config"),
        root.join("src"),
        root.join("orchestrator"),
        root.join("socket"),
    );
    fs::create_dir_all(p.plist.parent().unwrap()).unwrap();
    fs::create_dir_all(&p.config_dir).unwrap();
    let observe =
        || crate::service_manager::inspect_service_artifacts(&p.home, &p.config_dir, &p.instance);
    let layout =
        || crate::service_manager::installed_service_layout(&p.home, &p.config_dir, &p.instance);
    let pristine = observe();
    assert!(pristine.plist_error.is_none() && !pristine.current_target_present);
    assert_eq!(layout(), None);
    assert!(!p.config_dir.join("state.db").exists());
    drop(StateStore::open_in_dir(&p.config_dir, "state").unwrap());
    let before = fs::read(p.config_dir.join("state.db")).unwrap();
    assert!(!before.is_empty());
    assert_eq!(
        observe(),
        pristine,
        "launch artifacts cannot establish a fresh data store"
    );
    assert_eq!(layout(), None);
    // No pending signed-App journal, irrespective of the legacy ledger.
    assert!(precheck_orphan_before_lease(&p.config_dir).is_ok());
    fs::write(&p.plist, b"not a plist").unwrap();
    assert_eq!(layout(), None);
    assert!(
        observe().plist_error.is_some(),
        "richer inspection distinguishes damaged plist"
    );
    assert_eq!(fs::read(p.config_dir.join("state.db")).unwrap(), before);
}

#[test]
fn legacy_scope_boundary_current_renderer_reuses_v141_markerless_shape() {
    let e = setup_active_app_env("legacy-shape");
    let p = &e.paths;
    let layout =
        || crate::service_manager::installed_service_layout(&p.home, &p.config_dir, &p.instance);
    assert_eq!(layout(), Some(ServiceLayout::SingleHostAppV1));
    let mut env = BTreeMap::new();
    env.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
    env.insert("HERDR_MCP_RUNTIME_GENERATION".to_owned(), e.gen_a.clone());
    let bytes = encode_service_plist_for_layout(p, &env, ServiceLayout::SplitCandidateV1).unwrap();
    let desc = describe_service(Some(&bytes), p).unwrap();
    assert!(!desc.env.contains_key(SERVICE_LAYOUT_ENV_KEY));
    assert_eq!(desc.layout, Some(ServiceLayout::SplitCandidateV1));
    fs::write(&p.plist, bytes).unwrap();
    assert_eq!(layout(), Some(ServiceLayout::SplitCandidateV1));
    assert!(!layout().unwrap().is_single_host());
    assert!(precheck_orphan_before_lease(&p.config_dir).is_ok());
}

#[test]
fn lifecycle_intent_split_source_target_and_sidecars_are_real_evidence() {
    use crate::service_manager::lifecycle_probe::{LifecycleIntent as I, LifecycleRequest as R};
    let root = isolated_root("split-intent");
    let _cleanup = RootCleanup(root.clone());
    let p = ServicePaths::for_values(
        InstanceId::parse("split-intent").unwrap(),
        root.join("home"),
        root.join("config"),
        root.join("config/update/jobs/task-1234/target"),
        root.join("orch"),
        root.join("sock"),
    );
    fs::create_dir_all(&p.home).unwrap();
    let project = |r| lifecycle_intent::project_in(&p, r);
    assert!(matches!(
        project(R::DirectInstall {
            override_payload: Some(Path::new("/usr/bin/true"))
        }),
        I::FreshOnDisk { .. }
    ));
    fs::create_dir_all(&p.config_dir).unwrap();
    fs::write(p.config_dir.join("state.db-wal"), b"sidecar only").unwrap();
    assert!(matches!(
        project(R::DirectInstall {
            override_payload: None
        }),
        I::Unknown(_)
    ));
    fs::write(
        p.config_dir.join("state.db"),
        b"read-only classification must not open this DB",
    )
    .unwrap();
    let old = b"old-runtime";
    let new = b"new-runtime";
    let source_sha = sha256_bytes(old);
    let target_sha = sha256_bytes(new);
    let generation = format!("rust-{}", &source_sha[..16]);
    let g = p.generations_dir.join(&generation);
    fs::create_dir_all(&g).unwrap();
    fs::write(g.join("herdr-mcp"), old).unwrap();
    symlink(
        PathBuf::from("generations").join(&generation),
        &p.current_link,
    )
    .unwrap();
    fs::create_dir_all(p.plist.parent().unwrap()).unwrap();
    let env = BTreeMap::from([
        ("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned()),
        ("HERDR_MCP_RUNTIME_GENERATION".to_owned(), generation),
    ]);
    fs::write(
        &p.plist,
        encode_service_plist_for_layout(&p, &env, ServiceLayout::SplitCandidateV1).unwrap(),
    )
    .unwrap();
    fs::create_dir_all(p.source_binary.parent().unwrap()).unwrap();
    fs::write(&p.source_binary, new).unwrap();
    let same_target = g.join("herdr-mcp");
    let expected = I::RequiresOffline {
        source_sha256: source_sha,
        target_sha256: target_sha,
    };
    assert_eq!(
        project(R::DirectInstall {
            override_payload: None
        }),
        expected
    );
    assert_eq!(
        project(R::Worker {
            job_id: "task-1234"
        }),
        I::Unknown("worker_job_target_digest_not_yet_bound")
    );
    assert!(matches!(
        project(R::Worker {
            job_id: "task-1235"
        }),
        I::Unknown(_)
    ));
    assert!(matches!(project(R::DirectRollback), I::Unknown(_)));
    assert!(matches!(
        project(R::DirectInstall {
            override_payload: Some(&same_target)
        }),
        I::Unknown("equal_payload_without_health_or_effective_noop")
    ));
    fs::write(g.join("herdr-mcp"), b"tampered").unwrap();
    assert!(matches!(
        project(R::DirectInstall {
            override_payload: None
        }),
        I::Unknown("source_bytes_disagree_with_generation")
    ));
    assert_eq!(
        fs::read(p.config_dir.join("state.db")).unwrap(),
        b"read-only classification must not open this DB"
    );
    assert_eq!(
        fs::read(p.config_dir.join("state.db-wal")).unwrap(),
        b"sidecar only"
    );
    assert!(!p.config_dir.join("state.db-shm").exists());
}

#[test]
fn lifecycle_intent_terminal_proof_is_tied_to_action_and_actual_active_bytes() {
    use crate::service_manager::lifecycle_probe::{
        LifecycleIntent as I, LifecycleRequest as R, NoTransition as N,
    };
    let s = seed_crashed_update("intent-terminal", AppBundleRenameStage::Committed, true);
    let p = &s.env.paths;
    assert!(matches!(
        lifecycle_intent::project_in(p, R::CleanupOnly),
        I::Unknown(_)
    ));
    s.fresh_ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalBeforePointer);
    let _ =
        recover_unfinished_app_transaction_if_needed(p, &s.env.lease, &s.fresh_ops).unwrap_err();
    let before = snapshot_ledger_bytes(&p.config_dir);
    assert!(matches!(
        lifecycle_intent::project_in(p, R::CleanupOnly),
        I::NoTransition(N::TerminalCleanup { .. })
    ));
    assert!(matches!(
        lifecycle_intent::project_in(p, R::DirectRollback),
        I::Unknown(_)
    ));
    let old = fs::read(&p.plist).unwrap();
    let mut edited = old.clone();
    edited.push(b'\n');
    fs::write(&p.plist, edited).unwrap();
    assert!(matches!(
        lifecycle_intent::project_in(p, R::CleanupOnly),
        I::Unknown(_)
    ));
    assert!(before == snapshot_ledger_bytes(&p.config_dir));
}

#[test]
fn lifecycle_intent_nondefault_root_preserves_bytes_modes_and_sidecar_absence() {
    use crate::service_manager::lifecycle_probe::{LifecycleIntent as I, LifecycleRequest as R};
    use std::os::unix::fs::PermissionsExt;
    let root = isolated_root("intent-split-roots");
    let _cleanup = RootCleanup(root.clone());
    let p = ServicePaths::for_values(
        InstanceId::parse("split-roots").unwrap(),
        root.join("home"),
        root.join("config"),
        PathBuf::from("/usr/bin/true"),
        PathBuf::from("/usr/bin/true"),
        root.join("sock"),
    );
    fs::create_dir_all(&p.home).unwrap();
    let alt = root.join("elsewhere");
    fs::create_dir_all(&alt).unwrap();
    let wal = alt.join("state.db-wal");
    fs::write(&wal, b"original wal bytes").unwrap();
    fs::set_permissions(&wal, fs::Permissions::from_mode(0o640)).unwrap();
    let req = R::DirectInstall {
        override_payload: None,
    };
    let inspect = |a: &Path| lifecycle_intent::project_with_root(&p, req, Some(a));
    let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
    let alt_mode = mode(&alt);
    assert_eq!(
        inspect(&alt),
        I::Unknown("another_state_root_contains_ledger_or_sidecar")
    );
    assert!(!alt.join("state.db").exists() && !p.plist.exists() && !p.config_dir.exists());
    let db = alt.join("state.db");
    fs::write(&db, b"old standalone ledger").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o440)).unwrap();
    assert_eq!(
        inspect(&alt),
        I::Unknown("another_state_root_contains_ledger_or_sidecar")
    );
    assert!(matches!(inspect(Path::new("relative-root")), I::Unknown(_)));
    // ENOTDIR, independent of CI UID: an untraversable path is not absence.
    assert!(matches!(inspect(&db.join("bad-parent")), I::Unknown(_)));
    assert!(matches!(inspect(&root.join("unknown-root")), I::Unknown(_)));
    assert_eq!(fs::read(&db).unwrap(), b"old standalone ledger");
    assert_eq!(fs::read(&wal).unwrap(), b"original wal bytes");
    assert_eq!(
        (mode(&db), mode(&wal), mode(&alt)),
        (0o440, 0o640, alt_mode)
    );
    assert!(!alt.join("state.db-shm").exists() && !alt.join("state.db-journal").exists());
    assert!(!p.config_dir.exists() && !p.plist.exists());
    assert!(matches!(
        lifecycle_intent::project_with_root(&p, req, None),
        I::FreshOnDisk { .. }
    ));
    fs::create_dir_all(&p.applications_dir).unwrap();
    let leftover = sibling_backup_path(&p, "aptx-old-evidence-123");
    fs::create_dir(&leftover).unwrap();
    assert!(matches!(
        lifecycle_intent::project_with_root(&p, req, None),
        I::Unknown(_)
    ));
    assert!(leftover.is_dir());
}

#[test]
#[ignore = "private subprocess helper; requires an isolated app-transaction fixture"]
fn actual_boot_precommit_helper() {
    let root = fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap();
    let root = root.parent().unwrap();
    assert_eq!(
        root.parent(),
        Some(fs::canonicalize(std::env::temp_dir()).unwrap().as_path())
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("herdr-tcc3-real-boot-")
    );
    let config = PathBuf::from(std::env::var_os("HERDR_MCP_CONFIG_DIR").unwrap());
    assert!(config == root.join("config") || config == root.join("standalone-config"));
    assert_eq!(
        PathBuf::from(std::env::var_os("HERDR_MCP_STATE_DIR").unwrap()),
        root.join("config")
    );
    let role = std::env::var("H3_BOOT_ROLE").unwrap();
    let port = std::env::var("H3_OCCUPIED_PORT").unwrap();
    let args = match role.as_str() {
        "host" => vec!["host", "run", "--port", &port],
        "standalone" | "alias" => vec!["candidate", "--port", &port],
        _ => panic!("bad isolated role"),
    };
    let error =
        crate::run_public_argv(args.into_iter().map(str::to_owned), |_| Ok(())).unwrap_err();
    eprintln!("ACTUAL_STARTUP_DISPOSITION={error}");
}

fn actual_precommit_startup(role: &str) {
    use std::os::unix::fs::PermissionsExt;
    let s = seed_crashed_update(
        &format!("real-boot-{role}"),
        AppBundleRenameStage::Bootstrapped,
        true,
    );
    let p = &s.env.paths;
    let db = p.config_dir.join("state.db");
    fs::set_permissions(&db, fs::Permissions::from_mode(0o640)).unwrap();
    let before = snapshot_ledger_bytes(&p.config_dir);
    let n = s.fresh_ops.state.lock().unwrap().stop_calls.len();
    // Bind before spawn: even the vulnerable path cannot publish a service,
    // launch supervisors or establish Link. The real Rust CLI/HTTP startup is not
    // simulated; StateStore::open_in_dir changes the canary mode before bind.
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let actual_config = if role == "alias" {
        s.env.root.join("standalone-config")
    } else {
        p.config_dir.clone()
    };
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "service_manager::macos::app_tx::tests::actual_boot_precommit_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &p.home)
        .env("TMPDIR", fs::canonicalize(std::env::temp_dir()).unwrap())
        .env("HERDR_MCP_CONFIG_DIR", actual_config)
        .env("HERDR_MCP_STATE_DIR", &p.config_dir)
        .env("HERDR_MCP_INSTANCE", p.instance.name().unwrap())
        .env("HERDR_MCP_RUNTIME_BACKEND", "none")
        .env("HERDR_MCP_RUNTIME_GENERATION", &s.gen_b)
        .env("HERDR_MCP_CHILD_REGISTRY", "0")
        .env("HERDR_MCP_TOKEN", "isolated-test-only")
        .env("H3_BOOT_ROLE", role)
        .env("H3_OCCUPIED_PORT", port)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    let detail = String::from_utf8_lossy(&out.stderr);
    let mode = fs::symlink_metadata(&db).unwrap().permissions().mode() & 0o777;
    eprintln!("REAL_STARTUP role={role} db_mode_after={mode:o} {detail}");
    assert_eq!(
        mode, 0o640,
        "a real business StateStore was opened before serving or committing"
    );
    assert!(before == snapshot_ledger_bytes(&p.config_dir));
    assert!(
        detail.contains("precommit_candidate_not_admitted"),
        "{detail}"
    );
    assert_eq!(n, s.fresh_ops.state.lock().unwrap().stop_calls.len());
}

#[test]
fn real_boot_precommit_standalone_must_not_open_live_db() {
    actual_precommit_startup("standalone");
}
#[test]
fn real_boot_precommit_alias_config_same_db_must_not_open_live_db() {
    actual_precommit_startup("alias");
}
#[test]
fn real_boot_precommit_managed_host_must_not_open_live_db() {
    actual_precommit_startup("host");
}

#[test]
fn real_standalone_gate_keeps_clean_and_valid_terminal_start_possible() {
    let e = setup_active_app_env("standalone-clean");
    assert!(precheck_standalone_candidate(&e.paths.config_dir, &e.paths.config_dir).is_ok());
    let s = seed_crashed_update(
        "standalone-committed",
        AppBundleRenameStage::Committed,
        true,
    );
    let p = &s.env.paths;
    assert!(precheck_standalone_candidate(&p.config_dir, &p.config_dir).is_err());
    s.fresh_ops.state.lock().unwrap().fail_at = Some(AppTxFailurePoint::TerminalBeforePointer);
    let _ =
        recover_unfinished_app_transaction_if_needed(p, &s.env.lease, &s.fresh_ops).unwrap_err();
    let j = read_active_app_transaction(p).unwrap().unwrap();
    assert_eq!(j.state, AppTransactionState::Committed);
    let before = snapshot_ledger_bytes(&p.config_dir);
    assert!(precheck_standalone_candidate(&p.config_dir, &p.config_dir).is_ok());
    assert!(before == snapshot_ledger_bytes(&p.config_dir));
}

fn write_mixed_legacy_plist(
    p: &ServicePaths,
    previous_generation: &str,
    broker: bool,
) -> (std::net::TcpListener, ServicePaths, Vec<u8>) {
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut old = p.clone();
    old.port = occupied.local_addr().unwrap().port();
    let cfg = old.config_dir.display().to_string();
    let mut env = BTreeMap::from([
        ("HERDR_MCP_CONFIG_DIR".into(), cfg.clone()),
        ("HERDR_MCP_STATE_DIR".into(), cfg),
        ("HERDR_MCP_SERVICE_IMPL".into(), SERVICE_IMPL.into()),
        (
            "HERDR_MCP_RUNTIME_GENERATION".into(),
            previous_generation.to_owned(),
        ),
        ("HERDR_MCP_RUNTIME_BACKEND".into(), "none".into()),
        ("HERDR_MCP_TOKEN".into(), "test-only".into()),
        (
            "HERDR_MCP_INSTANCE".into(),
            p.instance.name().unwrap().to_owned(),
        ),
        ("HERDR_MCP_CHILD_REGISTRY".into(), "0".into()),
        ("HOME".into(), old.home.display().to_string()),
        ("PATH".into(), "/usr/bin:/bin".into()),
    ]);
    if broker {
        env.insert("HERDR_MCP_TCC_BROKER".into(), "1".into());
    }
    let legacy =
        encode_service_plist_for_layout(&old, &env, ServiceLayout::SplitCandidateV1).unwrap();
    atomic_write_fsynced(&p.plist, &legacy, 0o600).unwrap();
    let bytes = fs::read(&p.plist).unwrap();
    (occupied, old, bytes)
}

#[test]
#[ignore = "requires the independently built candidate CLI and its exact SHA-256; mixed-owner release-gate receipt"]
fn legacy_owner_launch_receipt_does_not_assume_standalone_or_admit_business() {
    use std::os::unix::fs::PermissionsExt;
    let exe =
        PathBuf::from(std::env::var_os("HERDR_TEST_MIXED_CLI").expect("compiled candidate CLI"));
    let digest = std::env::var("HERDR_TEST_MIXED_SHA256").expect("compiled candidate digest");
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(file_sha256(&exe).unwrap(), digest);
    let s = seed_crashed_update_with_payload(
        "legacy-owner-boot",
        AppBundleRenameStage::Bootstrapped,
        false,
        Some(&exe),
    );
    let p = &s.env.paths;
    let j = read_active_app_transaction(p).unwrap().unwrap();
    assert_eq!(j.transaction_id, s.tx_id);
    assert_eq!(j.state, AppTransactionState::InProgress);
    assert!(!j.cutover_committed);
    assert_eq!(
        j.app_bundle.rename_stage,
        AppBundleRenameStage::Bootstrapped
    );
    assert_eq!(j.app_bundle.new_generation_id, s.gen_b);
    assert_eq!(
        j.app_bundle.old_generation_id.as_deref(),
        Some(s.env.gen_a.as_str())
    );
    assert_eq!(j.recovery.as_ref().unwrap().new_executable_sha256, digest);
    assert_eq!(
        current_target(p).unwrap().unwrap(),
        PathBuf::from("generations").join(&s.gen_b)
    );
    assert_eq!(
        fs::canonicalize(&p.current_binary).unwrap(),
        fs::canonicalize(p.generation_app_executable(&s.gen_b)).unwrap()
    );
    assert_eq!(
        file_sha256(&fs::canonicalize(&p.current_binary).unwrap()).unwrap(),
        digest
    );
    let marker = read_app_layout_marker(p).unwrap().unwrap();
    assert_eq!(marker.generation_id, s.gen_b);
    assert_eq!(marker.executable_sha256, digest);
    // Explicitly construct the mixed field condition. This does not claim this
    // plist is produced by the normal forward App transaction, or by launchd.
    let (_occupied, old, bytes) = write_mixed_legacy_plist(p, &s.env.gen_a, false);
    let plist_hash = sha256_bytes(&bytes);
    let observed = describe_service(Some(&bytes), p).unwrap();
    assert_eq!(observed.layout, Some(ServiceLayout::SplitCandidateV1));
    assert!(!observed.env.contains_key(SERVICE_LAYOUT_ENV_KEY));
    let doc = PlistValue::from_reader(std::io::Cursor::new(&bytes)).unwrap();
    let root = doc.as_dictionary().unwrap();
    assert_eq!(root["KeepAlive"].as_boolean(), Some(true));
    assert_eq!(root["RunAtLoad"].as_boolean(), Some(true));
    assert_eq!(root["Label"].as_string(), Some(p.service_label.as_str()));
    let args: Vec<&str> = root["ProgramArguments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_string().unwrap())
        .collect();
    let port = old.port.to_string();
    assert_eq!(
        args,
        vec![
            p.current_binary.to_str().unwrap(),
            "candidate",
            "--port",
            port.as_str()
        ]
    );
    let vars: BTreeMap<String, String> = root["EnvironmentVariables"]
        .as_dictionary()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.to_owned(), v.as_string().unwrap().to_owned()))
        .collect();
    assert_eq!(vars["HERDR_MCP_STATE_DIR"], vars["HERDR_MCP_CONFIG_DIR"]);
    assert_eq!(vars["HERDR_MCP_RUNTIME_GENERATION"], s.env.gen_a);
    assert_ne!(s.env.gen_a, s.gen_b);
    // Simulate an abandoned coordinator; there is no valid maintenance lease
    // or claim that this new process owns the old recovery transaction.
    drop(s.env.lease);
    assert!(!an_existing_mutator_holds_lock(&p.config_dir));
    let db = p.config_dir.join("state.db");
    fs::set_permissions(&db, fs::Permissions::from_mode(0o640)).unwrap();
    let ledger = snapshot_ledger_bytes(&p.config_dir);
    let ptr = fs::read(app_transactions_dir(p).join(ACTIVE_APP_TX_FILE)).unwrap();
    // Execute the exact file and argv selected by the legacy-shaped plist.
    // The occupied loopback listener prevents an operational endpoint even if
    // the legacy distinction regresses; no actual launchd/TCC state is used.
    let output = std::process::Command::new(args[0])
        .args(&args[1..])
        .env_clear()
        .envs(vars)
        .current_dir(root["WorkingDirectory"].as_string().unwrap())
        .output()
        .unwrap();
    let detail = String::from_utf8_lossy(&output.stderr);
    eprintln!(
        "MIXED_OWNER label={} keepalive=true run_at_load=true layout=split_candidate_v1 old_env_generation={} current_generation={} journal_tx={} journal_stage={:?} chosen=false coordinator_lease=false current_exe_sha256={} plist_sha256={} exit={:?} stderr={}",
        p.service_label,
        s.env.gen_a,
        s.gen_b,
        j.transaction_id,
        j.app_bundle.rename_stage,
        digest,
        plist_hash,
        output.status.code(),
        detail.trim()
    );
    assert!(
        !output.status.success(),
        "ambiguous recovered owner must not silently serve"
    );
    assert!(ledger == snapshot_ledger_bytes(&p.config_dir));
    assert_eq!(
        fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        ptr,
        fs::read(app_transactions_dir(p).join(ACTIVE_APP_TX_FILE)).unwrap()
    );
    assert_eq!(j, read_active_app_transaction(p).unwrap().unwrap());
    assert_eq!(plist_hash, sha256_bytes(&fs::read(&p.plist).unwrap()));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        detail.contains(&format!("transaction_id={}", j.transaction_id)),
        "refusal must belong to this exact journal: {detail}"
    );
    // Current e3982e0b fails here: it misidentifies the configured legacy
    // service as ad hoc. Recognition does NOT mean it may start business writers.
    assert!(
        !detail.contains("standalone candidate is not the transaction's managed host"),
        "legacy-shaped configured owner received the ad-hoc standalone disposition"
    );
}
