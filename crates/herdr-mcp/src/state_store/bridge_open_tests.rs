#[cfg(target_os = "macos")]
mod bridge_open_cases {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    const HELPER: &str = "state_store::tests::bridge_open_cases::bridge_store_boot_child";
    type LedgerSnapshot = (u32, Vec<Option<(u32, Vec<u8>)>>);
    struct Rig {
        root: PathBuf,
        dir: PathBuf,
        snapshot: PathBuf,
    }
    impl Rig {
        fn new(kind: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static ID: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "h3-compat-store-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("home")).unwrap();
            let dir = root.join("config");
            let mut store = StateStore::open_in_dir(&dir, "state").unwrap();
            fs::create_dir(dir.join("exec-spools")).unwrap();
            fs::set_permissions(dir.join("exec-spools"), fs::Permissions::from_mode(0o700))
                .unwrap();
            match kind {
                "exec" => {
                    store.conn.execute("INSERT INTO exec_sessions(session_id,started_at,state) VALUES('retained',1,'closed')",[]).unwrap();
                }
                "spool" => {
                    fs::write(dir.join("exec-spools/untouched.spool"), b"retain me").unwrap();
                }
                "old" => {
                    store
                        .conn
                        .execute("UPDATE meta SET value='15' WHERE key='schema_version'", [])
                        .unwrap();
                }
                "aux" => {
                    store
                        .conn
                        .execute_batch("DROP TABLE browser_cross_device_caller_sessions")
                        .unwrap();
                }
                "stale" => {
                    let url = "https://chatgpt.com/c/bridge-fixture";
                    let (_, a) = observe_browser_session_url(
                        &mut store,
                        "chatgpt",
                        "bridge-profile-isolated",
                        1,
                        "account-a",
                        url,
                        100,
                    );
                    observe_browser_session_url(
                        &mut store,
                        "chatgpt",
                        "bridge-profile-isolated",
                        2,
                        "account-b",
                        url,
                        200,
                    );
                    store.conn.execute("INSERT OR REPLACE INTO browser_resource_locators(resource_ref,canonical_url,observation_generation,observed_at) VALUES (?1,?2,1,100)",params![a,url]).unwrap();
                }
                "healthy" | "active" => {}
                _ => panic!("unknown fixture"),
            }
            let snapshot = root.join("detached.db");
            store
                .conn
                .execute("VACUUM INTO ?1", [snapshot.to_str().unwrap()])
                .unwrap();
            drop(store);
            fs::set_permissions(dir.join("state.db"), fs::Permissions::from_mode(0o640)).unwrap();
            Self {
                root,
                dir,
                snapshot,
            }
        }
        fn files(&self) -> LedgerSnapshot {
            (
                fs::metadata(&self.dir).unwrap().mode() & 0o777,
                [
                    "state.db",
                    "state.db-wal",
                    "state.db-shm",
                    "state.db-journal",
                ]
                .iter()
                .map(|f| {
                    let p = self.dir.join(f);
                    match fs::symlink_metadata(&p) {
                        Ok(m) => Some((m.mode() & 0o777, fs::read(p).unwrap())),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => panic!("{e}"),
                    }
                })
                .collect(),
            )
        }
        fn boot(&self) -> String {
            // Occupied loopback ensures no server, extension, Link or authorization can go live.
            let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = occupied.local_addr().unwrap().port().to_string();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--ignored", HELPER, "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", self.root.join("home"))
                .env("TMPDIR", std::env::temp_dir().canonicalize().unwrap())
                .env("HERDR_MCP_STATE_DIR", &self.dir)
                .env("HERDR_MCP_CONFIG_DIR", &self.dir)
                .env("HERDR_MCP_RUNTIME_BACKEND", "none")
                .env("HERDR_MCP_CHILD_REGISTRY", "0")
                .env("HERDR_MCP_TOKEN", "isolated-test-only")
                .env("HERDR_TEST_OCCUPIED_PORT", &port)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            fs::read_to_string(self.root.join("boot-result")).unwrap()
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    #[test]
    #[ignore = "isolated test-only process exercising real candidate HTTP preparation"]
    fn bridge_store_boot_child() {
        let dir = PathBuf::from(std::env::var_os("HERDR_MCP_STATE_DIR").unwrap());
        let root = dir.parent().unwrap();
        assert_eq!(
            root.parent().unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("h3-compat-store-")
        );
        let proof = bridge_open::fixture_witness(&dir, &root.join("detached.db"));
        let backend = crate::runtime_adapter::RuntimeBackendSelection {
            backend: crate::runtime_adapter::RuntimeBackend::None,
            source: "isolated",
            herdr_core_socket: None,
        };
        let port = std::env::var("HERDR_TEST_OCCUPIED_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = match runtime.block_on(crate::mcp_http::prepare_admitted_compat_candidate(
            port, backend, &proof,
        )) {
            Err(e) => e,
            Ok(_) => panic!("occupied port unexpectedly active"),
        };
        fs::write(root.join("boot-result"), error).unwrap();
    }
    #[test]
    fn bridge_store_quiet_start_passes_db_gate_without_touching_bytes_modes_or_sidecars() {
        let rig = Rig::new("healthy");
        let before = rig.files();
        let result = rig.boot();
        assert!(result.contains("cannot bind candidate runtime"), "{result}");
        assert!(rig.files() == before);
    }
    #[test]
    fn bridge_store_old_schema_missing_aux_and_stale_data_refuse_before_opening_live_store() {
        for (kind, want) in [
            ("old", "numbered schema"),
            ("aux", "auxiliary/schema repair"),
            ("stale", "locator cleanup"),
            ("exec", "exec recovery not qualified"),
            ("spool", "empty existing exec spool"),
        ] {
            let rig = Rig::new(kind);
            let before = rig.files();
            let result = rig.boot();
            assert!(result.contains(want), "case={kind} result={result}");
            assert!(
                rig.files() == before,
                "{kind} changed live bytes, modes, or sidecars"
            );
        }
    }
    #[test]
    fn bridge_store_live_wal_preserves_old_and_new_acknowledged_rows() {
        let rig = Rig::new("active");
        let old = rusqlite::Connection::open(rig.dir.join("state.db")).unwrap();
        old.execute_batch("PRAGMA wal_autocheckpoint=0").unwrap();
        let write = |id: i64| {
            old.execute("INSERT INTO service_events(action,outcome,generation_id,at,detail) VALUES('bridge-fixture','ok',NULL,?1,?2)",params![id,format!("old-{id}")]).unwrap();
        };
        write(1);
        let captured = rig.root.join("coherent-wal-export.db");
        old.execute("VACUUM INTO ?1", [captured.to_str().unwrap()])
            .unwrap();
        fs::rename(captured, &rig.snapshot).unwrap();
        assert!(rig.dir.join("state.db-wal").exists());
        let result = rig.boot();
        assert!(result.contains("cannot bind candidate runtime"), "{result}");
        let proof = bridge_open::fixture_witness(&rig.dir, &rig.snapshot);
        let new = bridge_open::open_existing_for_admitted_bridge(&rig.dir, &proof).unwrap();
        write(2);
        new.record_service_event("bridge-fixture", "ok", None, 3, Some("new-3"))
            .unwrap();
        write(4);
        drop(new);
        let read = rusqlite::Connection::open_with_flags(
            rig.dir.join("state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let details: Vec<String> = read
            .prepare("SELECT detail FROM service_events WHERE action='bridge-fixture' ORDER BY at")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(details, ["old-1", "old-2", "new-3", "old-4"]);
        assert_eq!(
            fs::metadata(rig.dir.join("state.db")).unwrap().mode() & 0o777,
            0o640
        );
    }
    #[test]
    fn bridge_store_ambiguous_live_wal_shm_and_rollback_journal_decline_without_recovery() {
        for (suffix, message) in [
            ("-wal", "incomplete WAL/SHM"),
            ("-shm", "incomplete WAL/SHM"),
            ("-journal", "hot/unknown sidecar"),
        ] {
            let rig = Rig::new("healthy");
            assert!(
                !rig.dir.join("state.db-wal").exists() && !rig.dir.join("state.db-shm").exists()
            );
            fs::write(
                rig.dir.join(format!("state.db{suffix}")),
                b"ambiguous isolated sidecar",
            )
            .unwrap();
            let before = rig.files();
            let proof = bridge_open::fixture_witness(&rig.dir, &rig.snapshot);
            let error =
                bridge_open::open_existing_for_admitted_bridge(&rig.dir, &proof).unwrap_err();
            assert!(error.contains(message), "{suffix}: {error}");
            assert!(before == rig.files());
        }
    }
    #[test]
    fn bridge_store_never_treats_raw_live_db_or_unresolved_snapshot_wal_as_immutable() {
        let rig = Rig::new("healthy");
        let before = rig.files();
        let bad = bridge_open::fixture_witness(&rig.dir, &rig.dir.join("state.db"));
        assert!(
            bridge_open::open_existing_for_admitted_bridge(&rig.dir, &bad)
                .unwrap_err()
                .contains("detached snapshot identity")
        );
        fs::write(rig.snapshot.with_extension("db-wal"), b"unresolved").unwrap();
        let bad = bridge_open::fixture_witness(&rig.dir, &rig.snapshot);
        assert!(
            bridge_open::open_existing_for_admitted_bridge(&rig.dir, &bad)
                .unwrap_err()
                .contains("unresolved sidecar")
        );
        assert!(rig.files() == before);
    }
}
