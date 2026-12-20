use super::{
    edge_cas::EdgeCasClient,
    legacy_worker::{
        self, BridgeOwnerCrashPoint, BridgeOwnerTestHook, BridgeOwnerTestHookGuard,
        BridgeProgramTxJournal, BridgeTxPhase, bridge_chosen_detail_marker,
        bridge_claim_detail_marker, install_bridge_owner_test_hook, read_existing_bridge_journal,
        write_bridge_journal,
    },
    sha256_bytes,
};
use crate::{
    config::{Config, RuntimeBackend as ConfigRuntimeBackend},
    instance::InstanceId,
    paths::RuntimePaths,
    platform_observe_macos,
    runtime_adapter::{RuntimeBackend, RuntimeBackendSelection},
    state_store::StateStore,
    updater_store::{FileObjectIdentity, UpdateJobRecord, UpdateStore},
};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use url::Url;

const SOURCE_BYTES: &[u8] = b"herdr-mcp-v141-source-fixture";
const TARGET_BYTES: &[u8] = b"herdr-mcp-v150-target-fixture";

struct EnvRestore {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvRestore {
    fn set(
        pairs: &[(&'static str, Option<&Path>)],
        strings: &[(&'static str, Option<&str>)],
    ) -> Self {
        let mut saved = Vec::new();
        for (key, val) in pairs {
            saved.push((*key, std::env::var_os(key)));
            match val {
                Some(path) => unsafe { std::env::set_var(key, path) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        for (key, val) in strings {
            saved.push((*key, std::env::var_os(key)));
            match val {
                Some(text) => unsafe { std::env::set_var(key, text) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        Self { saved }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..).rev() {
            match prev {
                Some(val) => unsafe { std::env::set_var(key, val) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn_sleep() -> Self {
        let child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn /bin/sleep");
        Self(Some(child))
    }

    fn pid(&self) -> u32 {
        self.0.as_ref().expect("child").id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn exited_true_pid() -> u32 {
    let mut child = Command::new("/usr/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn /usr/bin/true");
    let pid = child.id();
    let status = child.wait().expect("wait /usr/bin/true");
    assert!(status.success());
    pid
}

struct FakeEdgeCompleteServer {
    origin: String,
    calls: Arc<AtomicU64>,
    fail_complete: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

type FakeEdgeRequestHook = Arc<dyn Fn() + Send + Sync>;

impl FakeEdgeCompleteServer {
    fn start(fail_initially: bool) -> Self {
        Self::start_with_request_hook(fail_initially, None)
    }

    /// `on_request` runs after a complete request is received and before the
    /// response is written, i.e. while the caller's Edge call is in flight.
    fn start_with_request_hook(
        fail_initially: bool,
        on_request: Option<FakeEdgeRequestHook>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake edge");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking fake edge");
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let fail_complete = Arc::new(AtomicBool::new(fail_initially));
        let stop = Arc::new(AtomicBool::new(false));
        let calls_t = Arc::clone(&calls);
        let fail_t = Arc::clone(&fail_complete);
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // macOS hands back the accepted socket nonblocking like the
                        // listener; a read before the request bytes arrive would see
                        // WouldBlock, drop the request unanswered and fail the
                        // caller's Edge call. Read it blocking with a bounded timeout.
                        stream
                            .set_nonblocking(false)
                            .expect("set blocking fake edge stream");
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let mut read_len = 0usize;
                        loop {
                            match stream.read(&mut buf[read_len..]) {
                                Ok(0) => break,
                                Ok(n) => {
                                    read_len += n;
                                    if let Some(hdr_end) =
                                        buf[..read_len].windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        let hdr = String::from_utf8_lossy(&buf[..hdr_end]);
                                        let content_len = hdr
                                            .lines()
                                            .find_map(|line| {
                                                let (k, v) = line.split_once(':')?;
                                                if k.eq_ignore_ascii_case("content-length") {
                                                    v.trim().parse::<usize>().ok()
                                                } else {
                                                    None
                                                }
                                            })
                                            .unwrap_or(0);
                                        if read_len >= hdr_end + 4 + content_len {
                                            break;
                                        }
                                    }
                                    if read_len == buf.len() {
                                        break;
                                    }
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                    ) =>
                                {
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        if let Some(hdr_end) =
                            buf[..read_len].windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let body: serde_json::Value =
                                serde_json::from_slice(&buf[hdr_end + 4..read_len])
                                    .unwrap_or_default();
                            calls_t.fetch_add(1, Ordering::SeqCst);
                            if let Some(on_request) = on_request.as_ref() {
                                on_request();
                            }
                            let (status, resp_body) = if fail_t.load(Ordering::SeqCst) {
                                (
                                    "500 Internal Server Error",
                                    serde_json::json!({"ok": false, "code": "edge_unavailable"}),
                                )
                            } else {
                                (
                                    "200 OK",
                                    serde_json::json!({
                                        "ok": true,
                                        "outcome": "spent",
                                        "serial": 7,
                                        "attempt_id": body["attempt_id"],
                                        "instance": body["instance"],
                                        "epoch": body["epoch"],
                                        "pair_digest": body["pair_digest"],
                                    }),
                                )
                            };
                            let encoded = serde_json::to_vec(&resp_body).unwrap();
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                encoded.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(&encoded);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            origin: format!("http://{addr}"),
            calls,
            fail_complete,
            stop,
            handle: Some(handle),
        }
    }

    fn client(&self) -> EdgeCasClient {
        EdgeCasClient::new(
            Url::parse(&self.origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_edge_test_credential".to_owned(),
        )
        .unwrap()
    }
}

impl Drop for FakeEdgeCompleteServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.origin.strip_prefix("http://").unwrap());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct OwnerRig {
    root: PathBuf,
    config: PathBuf,
    plist_path: PathBuf,
    job_id: String,
    target_version: String,
    source_gen: String,
    target_gen: String,
    source_sha: String,
    target_sha: String,
    source_plist_bytes: Vec<u8>,
    target_plist_bytes: Vec<u8>,
    store_identity: FileObjectIdentity,
    _env: EnvRestore,
}

impl OwnerRig {
    fn new(tag: &str, dead_source_owner_pid: u32) -> Self {
        Self::new_for_version(tag, dead_source_owner_pid, "1.5.0")
    }

    fn new_for_version(tag: &str, dead_source_owner_pid: u32, target_version: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir()
            .canonicalize()
            .expect("canonical temp dir");
        let root = base.join(format!("h3w6-owner-{tag}-{}-{id}", std::process::id()));
        let home = root.join("home");
        let config = home.join(".config/herdr-mcp");
        let launch_agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(config.join("runtime/generations")).unwrap();
        fs::create_dir_all(config.join("update/bridge-tx")).unwrap();

        let source_sha = sha256_bytes(SOURCE_BYTES);
        let target_sha = sha256_bytes(TARGET_BYTES);
        let source_gen = format!("rust-{}", &source_sha[..16]);
        let target_gen = format!("rust-{}", &target_sha[..16]);

        let source_dir = config.join("runtime/generations").join(&source_gen);
        let target_dir = config.join("runtime/generations").join(&target_gen);
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(source_dir.join("herdr-mcp"), SOURCE_BYTES).unwrap();
        fs::write(target_dir.join("herdr-mcp"), TARGET_BYTES).unwrap();
        fs::set_permissions(
            source_dir.join("herdr-mcp"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(
            target_dir.join("herdr-mcp"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        // Point runtime/current at the chosen target generation.
        symlink(
            Path::new("generations").join(&target_gen),
            config.join("runtime/current"),
        )
        .unwrap();

        let label = InstanceId::default_instance().service_label();
        let plist_path = launch_agents.join(format!("{label}.plist"));
        let current_bin = config.join("runtime/current/herdr-mcp");
        let make_plist = |generation: &str| {
            format!(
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
                generation,
                config.display(),
                config.display()
            )
            .into_bytes()
        };
        let source_plist_bytes = make_plist(&source_gen);
        let target_plist_bytes = make_plist(&target_gen);
        fs::write(&plist_path, &target_plist_bytes).unwrap();
        fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o600)).unwrap();

        let mut cfg = Config::fresh_install_default_for_instance(&InstanceId::default_instance());
        cfg.runtime_backend = ConfigRuntimeBackend::None;
        fs::write(config.join("config.json"), cfg.render()).unwrap();
        fs::set_permissions(
            config.join("config.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let state_store = StateStore::open_in_dir(&config, "state").unwrap();
        state_store
            .record_service_event("pre_bridge_ack", "ok", Some(&source_gen), 50, Some("kept"))
            .unwrap();
        drop(state_store);
        let store_meta = fs::metadata(config.join("state.db")).unwrap();
        let store_identity = FileObjectIdentity {
            dev: store_meta.dev(),
            ino: store_meta.ino(),
        };

        let env = EnvRestore::set(
            &[
                ("HOME", Some(home.as_path())),
                ("HERDR_MCP_CONFIG_DIR", Some(config.as_path())),
                ("HERDR_MCP_STATE_DIR", Some(config.as_path())),
            ],
            &[
                ("HERDR_MCP_INSTANCE", None),
                ("HERDR_MCP_RUNTIME_BACKEND", Some("none")),
                ("HERDR_MCP_TOKEN", Some("isolated-owner-test-token")),
                ("HERDR_MCP_CHILD_REGISTRY", Some("0")),
                ("HERDR_MCP_SERVICE_LAYOUT", None),
            ],
        );

        let job_id = format!("upd-1000-{}-{id}", std::process::id());
        let staged_bin = config
            .join("update/jobs")
            .join(&job_id)
            .join("herdr-mcp-candidate");
        fs::create_dir_all(staged_bin.parent().unwrap()).unwrap();
        fs::write(&staged_bin, TARGET_BYTES).unwrap();

        let paths = RuntimePaths::discover().unwrap();
        let update_store = UpdateStore::open(&paths).unwrap();
        let target_platform = crate::updater::current_target().unwrap().to_owned();
        let asset_name = format!("herdr-mcp-{target_version}-{target_platform}");
        update_store
            .create_update_job(&UpdateJobRecord {
                job_id: job_id.clone(),
                version: target_version.to_owned(),
                target: target_platform,
                asset_name,
                sha256: target_sha.clone(),
                binary_path: staged_bin.display().to_string(),
                state_schema_source: crate::state_store::SCHEMA_VERSION,
                state_schema_target: crate::state_store::SCHEMA_VERSION,
                state: "queued".to_owned(),
                detail: None,
                worker_pid: Some(dead_source_owner_pid),
                created_at: 100,
                updated_at: 100,
            })
            .unwrap();
        drop(update_store);

        let rig = Self {
            root,
            config,
            plist_path,
            job_id,
            target_version: target_version.to_owned(),
            source_gen,
            target_gen,
            source_sha,
            target_sha,
            source_plist_bytes,
            target_plist_bytes,
            store_identity,
            _env: env,
        };
        rig.write_journal(BridgeTxPhase::Chosen, true, dead_source_owner_pid, true);
        rig
    }

    fn config_identity(&self) -> FileObjectIdentity {
        let meta = fs::metadata(&self.config).unwrap();
        FileObjectIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    fn write_journal(
        &self,
        phase: BridgeTxPhase,
        edge_complete_confirmed: bool,
        source_owner_pid: u32,
        reconcile_row: bool,
    ) {
        let cfg_id = self.config_identity();
        let target_platform = crate::updater::current_target().unwrap().to_owned();
        let asset_name = format!("herdr-mcp-{}-{target_platform}", self.target_version);
        let pair_digest = "a".repeat(64);
        let worker_pid = exited_true_pid();
        let journal = BridgeProgramTxJournal {
            schema_version: 1,
            job_id: self.job_id.clone(),
            instance: "default".to_owned(),
            epoch: 100,
            edge_serial: 7,
            pair_digest,
            source_sha256: self.source_sha.clone(),
            target_sha256: self.target_sha.clone(),
            target_version: Some(self.target_version.clone()),
            target_platform: Some(target_platform),
            target_asset_name: Some(asset_name),
            source_generation: self.source_gen.clone(),
            target_generation: self.target_gen.clone(),
            install_dev: cfg_id.dev,
            install_ino: cfg_id.ino,
            store_dev: self.store_identity.dev,
            store_ino: self.store_identity.ino,
            service_label: InstanceId::default_instance().service_label(),
            source_plist_sha256: sha256_bytes(&self.source_plist_bytes),
            target_plist_sha256: sha256_bytes(&self.target_plist_bytes),
            claimed_worker_pid: worker_pid,
            initial_worker_pid: Some(worker_pid),
            source_owner_pid: Some(source_owner_pid),
            source_owner_start_sec: Some(1),
            source_owner_start_usec: Some(2),
            confirmed_owner_pid: None,
            confirmed_owner_start_sec: None,
            confirmed_owner_start_usec: None,
            confirmed_owner_vnode_dev: None,
            confirmed_owner_vnode_ino: None,
            phase,
            edge_complete_confirmed,
            business_admitted: phase == BridgeTxPhase::OwnerConfirmed,
            handoff_completed: false,
            handoff_observed_owner_pid: None,
            handoff_observed_owner_pids: Vec::new(),
            handoff_source_owner_exit_proven: false,
            handoff_observed_owner_start_sec: None,
            handoff_observed_owner_start_usec: None,
            handoff_retry_reason: None,
            handoff_restore_reason: None,
        };
        let backup_path = self
            .config
            .join("update/bridge-tx")
            .join(format!("source-plist-{}.bak", self.job_id));
        fs::write(backup_path, &self.source_plist_bytes).unwrap();
        let journal_path = self.config.join("update/bridge-tx/active.json");
        write_bridge_journal(&journal_path, &journal).unwrap();

        if reconcile_row {
            let paths = RuntimePaths::discover().unwrap();
            let store = UpdateStore::open(&paths).unwrap();
            if phase == BridgeTxPhase::Chosen {
                let marker = bridge_chosen_detail_marker(
                    &journal,
                    if edge_complete_confirmed {
                        "confirmed"
                    } else {
                        "unconfirmed"
                    },
                );
                store
                    .update_update_job(
                        &self.job_id,
                        "program_chosen_pending_new_owner",
                        Some(&marker),
                        Some(worker_pid),
                        200,
                    )
                    .unwrap();
            } else {
                let marker = bridge_claim_detail_marker(
                    journal.epoch,
                    journal.edge_serial,
                    &journal.pair_digest,
                );
                store
                    .update_update_job(&self.job_id, "queued", Some(&marker), Some(worker_pid), 200)
                    .unwrap();
            }
        }
    }

    fn hook(
        &self,
        match_vnode: bool,
        launchd_pid: Option<libc::pid_t>,
        cas_client_override: Option<EdgeCasClient>,
        link_health_override: Option<Result<(), String>>,
        crash_point: Option<BridgeOwnerCrashPoint>,
    ) -> (
        Arc<BridgeOwnerTestHook>,
        BridgeOwnerTestHookGuard,
        mpsc::Receiver<Result<(), String>>,
    ) {
        let (tx, rx) = mpsc::channel();
        let hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some(self.target_version.clone()),
            launchd_pid: Arc::new(Mutex::new(launchd_pid)),
            match_self_vnode_to_target: match_vnode,
            cas_client_override,
            link_health_override,
            skip_split_link_reconcile: false,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(crash_point),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(Some(tx)),
        });
        let guard = install_bridge_owner_test_hook(&self.config, Arc::clone(&hook));
        (hook, guard, rx)
    }

    fn read_journal(&self) -> Option<BridgeProgramTxJournal> {
        read_existing_bridge_journal(&self.config).unwrap()
    }

    fn read_job(&self) -> UpdateJobRecord {
        let paths = RuntimePaths::discover().unwrap();
        let store = UpdateStore::open(&paths).unwrap();
        store.update_job(&self.job_id).unwrap().unwrap()
    }
}

impl Drop for OwnerRig {
    fn drop(&mut self) {
        crate::state_store::unbind_bridge_business_store_for_test(&self.config);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn none_backend() -> RuntimeBackendSelection {
    RuntimeBackendSelection {
        backend: RuntimeBackend::None,
        source: "test",
        herdr_core_socket: None,
    }
}

fn run_candidate_entry(
    finalization_rx: Option<mpsc::Receiver<Result<(), String>>>,
) -> Result<(), String> {
    crate::service_manager::precheck_standalone_candidate(
        &RuntimePaths::discover()?.config_dir,
        &RuntimePaths::discover()?.effective_candidate_state_dir(),
    )?;
    let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
    rt_builder.worker_threads(2).enable_all();
    crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
    let rt = rt_builder.build().unwrap();
    rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let waiter = tokio::spawn(async move {
            if let Some(rx) = finalization_rx {
                let _ =
                    tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)))
                        .await;
            }
            let _ = shutdown_tx.send(());
        });
        let res = crate::mcp_http::serve_candidate_with_shutdown(0, none_backend(), async move {
            let _ = shutdown_rx.await;
        })
        .await;
        let _ = waiter.await;
        res.map(|_| ())
    })
}

fn run_host_entry(
    finalization_rx: Option<mpsc::Receiver<Result<(), String>>>,
) -> Result<(), String> {
    let paths = RuntimePaths::discover()?;
    let _ = crate::service_manager::precheck_app_journal_before_host_reap_disposition(
        &paths.config_dir,
        &paths.effective_candidate_state_dir(),
    )?;
    let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
    rt_builder.worker_threads(2).enable_all();
    crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
    let rt = rt_builder.build().unwrap();
    rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let waiter = tokio::spawn(async move {
            if let Some(rx) = finalization_rx {
                let _ =
                    tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)))
                        .await;
            }
            let _ = shutdown_tx.send(());
        });
        let res = crate::host::run_host_for_bridge_takeover_test(0, none_backend(), async move {
            let _ = shutdown_rx.await;
        })
        .await;
        let _ = waiter.await;
        res.map(|_| ())
    })
}

#[test]
fn legacy_owner_takeover_chosen_candidate_and_host_persist_before_business_finish_and_retire() {
    let _env_guard = crate::test_env::lock();

    // Direct platform observation check on the live running executable.
    let self_obs = platform_observe_macos::observe_self().unwrap();
    let self_file = OpenOptions::new()
        .read(true)
        .open(std::env::current_exe().unwrap())
        .unwrap();
    let self_vnode = platform_observe_macos::vnode_id_of_open_file(&self_file).unwrap();
    assert_eq!(self_obs.text_vnode, self_vnode);

    // (a1) Split candidate path with Chosen journal.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("happy-candidate", dead_old_owner);
        let (hook, _hook_guard, rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );

        run_candidate_entry(Some(rx)).expect("candidate takeover must succeed");

        let steps = hook.steps.lock().unwrap().clone();
        assert_eq!(
            steps,
            vec![
                "owner_confirmed_persisted",
                "before_state_store_open",
                "before_exec_store_open",
                "business_rw_verified",
                "link_health_verified",
                "edge_complete_confirmed",
                "finish_install_succeeded",
                "journal_retired",
            ]
        );
        assert!(rig.read_journal().is_none(), "active.json must be retired");
        let paths = RuntimePaths::discover().unwrap();
        assert!(!legacy_worker::has_bridge_journal_or_corrupt(&paths));
        assert!(rig.config.join("update/bridge-tx/retired").is_dir());

        let job = rig.read_job();
        assert_eq!(job.state, "succeeded");
        assert_eq!(job.worker_pid, None);
        assert!(job.detail.as_deref().unwrap().contains("verified"));

        // Verify same business store preserved pre-existing row AND recorded transition.
        let store = StateStore::open_in_dir(&rig.config, "state").unwrap();
        let transition = store.latest_generation_transition().unwrap().unwrap();
        assert_eq!(
            transition.previous_generation.as_deref(),
            Some(rig.source_gen.as_str())
        );
        assert_eq!(
            transition.new_generation.as_deref(),
            Some(rig.target_gen.as_str())
        );
        assert!(transition.trigger.contains(&rig.job_id));
        let post_meta = fs::metadata(rig.config.join("state.db")).unwrap();
        assert_eq!(
            (post_meta.dev(), post_meta.ino()),
            (rig.store_identity.dev, rig.store_identity.ino)
        );
    }

    // (a2) Host path with Claimed-already-switched + edge_complete_confirmed=false.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("happy-host-claimed-switched", dead_old_owner);
        rig.write_journal(BridgeTxPhase::Claimed, false, dead_old_owner, true);
        let edge = FakeEdgeCompleteServer::start(false);
        let (hook, _hook_guard, rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            Some(edge.client()),
            None,
            None,
        );

        run_host_entry(Some(rx)).expect("host takeover from switched Claimed must succeed");

        let steps = hook.steps.lock().unwrap().clone();
        assert_eq!(
            steps,
            vec![
                "owner_confirmed_persisted",
                "before_state_store_open",
                "before_exec_store_open",
                "business_rw_verified",
                "link_health_verified",
                "edge_complete_confirmed",
                "finish_install_succeeded",
                "journal_retired",
            ]
        );
        assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }
}

#[test]
fn legacy_owner_takeover_refuses_invalid_proofs_with_zero_business_open() {
    let _env_guard = crate::test_env::lock();

    enum FailureCase {
        WrongLabelPid,
        MissingLabelPid,
        WrongTextVnode,
        WrongCurrentTarget,
        TamperedPlist,
        ReplacedStoreInode,
        PhaseClaiming,
    }

    for (tag, case, expected_err) in [
        (
            "wrong-pid",
            FailureCase::WrongLabelPid,
            "launchd_label_pid_mismatch",
        ),
        (
            "missing-label",
            FailureCase::MissingLabelPid,
            "launchd_label_pid_mismatch",
        ),
        (
            "wrong-vnode",
            FailureCase::WrongTextVnode,
            "text_vnode_mismatch",
        ),
        (
            "wrong-current",
            FailureCase::WrongCurrentTarget,
            "current_target_mismatch",
        ),
        (
            "tampered-plist",
            FailureCase::TamperedPlist,
            "plist_digest_mismatch",
        ),
        (
            "replaced-store",
            FailureCase::ReplacedStoreInode,
            "store_identity_mismatch",
        ),
        ("claiming", FailureCase::PhaseClaiming, "program_not_chosen"),
    ] {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new(tag, dead_old_owner);
        let self_pid = std::process::id() as libc::pid_t;
        let (match_vnode, launchd_pid) = match case {
            FailureCase::WrongLabelPid => (true, Some(self_pid + 10_000)),
            FailureCase::MissingLabelPid => (true, None),
            FailureCase::WrongTextVnode => (false, Some(self_pid)),
            FailureCase::WrongCurrentTarget => {
                fs::remove_file(rig.config.join("runtime/current")).unwrap();
                symlink(
                    Path::new("generations").join(&rig.source_gen),
                    rig.config.join("runtime/current"),
                )
                .unwrap();
                (true, Some(self_pid))
            }
            FailureCase::TamperedPlist => {
                let mut tampered = rig.target_plist_bytes.clone();
                tampered.extend_from_slice(b"<!-- tampered -->");
                fs::write(&rig.plist_path, tampered).unwrap();
                (true, Some(self_pid))
            }
            FailureCase::ReplacedStoreInode => {
                let store_path = rig.config.join("state.db");
                let tmp_db = rig.root.join("replacement-state.db");
                fs::copy(&store_path, &tmp_db).unwrap();
                fs::rename(&tmp_db, &store_path).unwrap();
                (true, Some(self_pid))
            }
            FailureCase::PhaseClaiming => {
                rig.write_journal(BridgeTxPhase::Claiming, false, dead_old_owner, true);
                (true, Some(self_pid))
            }
        };

        let journal_bytes_before =
            fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap();
        let (hook, _hook_guard, _rx) = rig.hook(match_vnode, launchd_pid, None, Some(Ok(())), None);

        let err = run_candidate_entry(None).expect_err(tag);
        assert!(err.contains(expected_err), "case={tag} err={err}");
        assert!(
            !hook
                .steps
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "before_state_store_open"),
            "case={tag} opened business store on refusal!"
        );
        assert_eq!(
            fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap(),
            journal_bytes_before,
            "case={tag} mutated active.json on refusal"
        );
        let paths = RuntimePaths::discover().unwrap();
        let status = legacy_worker::bridge_takeover_status_view(&paths).unwrap();
        assert_eq!(status["finish_pending"], true);
        assert_ne!(rig.read_job().state, "succeeded");
    }
}

#[test]
fn legacy_owner_takeover_refuses_old_owner_holding_label_and_live_confirmed_receipt() {
    let _env_guard = crate::test_env::lock();

    // (c) Old owner still holding the launchd label -> refused, zero business open.
    {
        let live_old_owner = ChildGuard::spawn_sleep();
        let rig = OwnerRig::new("old-owner-alive", live_old_owner.pid());
        let (hook, _hook_guard, _rx) = rig.hook(
            true,
            Some(live_old_owner.pid() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );

        let err = run_host_entry(None).unwrap_err();
        assert!(err.contains("old_owner_still_holds_label"), "{err}");
        assert!(hook.steps.lock().unwrap().is_empty());
        assert_eq!(rig.read_job().state, "program_chosen_pending_new_owner");
    }

    // (c2 / restart semantics) An existing OwnerConfirmed receipt for a still-live other PID
    // must never admit a different PID.
    {
        let live_confirmed_owner = ChildGuard::spawn_sleep();
        let live_obs =
            platform_observe_macos::observe_pid(live_confirmed_owner.pid() as libc::pid_t).unwrap();
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("receipt-other-pid-alive", dead_old_owner);
        let mut journal = rig.read_journal().unwrap();
        journal.phase = BridgeTxPhase::OwnerConfirmed;
        journal.business_admitted = true;
        journal.confirmed_owner_pid = Some(live_confirmed_owner.pid());
        journal.confirmed_owner_start_sec = Some(live_obs.lifetime.started.seconds);
        journal.confirmed_owner_start_usec = Some(live_obs.lifetime.started.micros);
        journal.confirmed_owner_vnode_dev = Some(live_obs.text_vnode.device);
        journal.confirmed_owner_vnode_ino = Some(live_obs.text_vnode.inode);
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &journal).unwrap();

        let (hook, _hook_guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let err = run_candidate_entry(None).unwrap_err();
        assert!(err.contains("previous_confirmed_owner_alive"), "{err}");
        assert!(hook.steps.lock().unwrap().is_empty());
        assert_eq!(
            rig.read_journal().unwrap().phase,
            BridgeTxPhase::OwnerConfirmed
        );
    }
}

#[test]
fn legacy_owner_takeover_recovers_from_crash_at_every_window() {
    let _env_guard = crate::test_env::lock();

    // Window 1: Crash before persisting OwnerConfirmed -> Chosen intact, zero business open -> retry succeeds.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("crash-before-persist", dead_old_owner);
        let (hook1, guard1, _rx1) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            Some(BridgeOwnerCrashPoint::BeforePersistOwnerConfirmed),
        );
        let err = run_candidate_entry(None).unwrap_err();
        assert!(err.contains("simulated_crash_before_persist"), "{err}");
        assert!(hook1.steps.lock().unwrap().is_empty());
        assert_eq!(rig.read_journal().unwrap().phase, BridgeTxPhase::Chosen);
        drop(guard1);

        let (_hook2, _guard2, rx2) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx2)).unwrap();
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }

    // Window 2: Crash after persisting OwnerConfirmed before business open -> KeepAlive new PID recovers.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("crash-after-persist", dead_old_owner);
        let (hook1, guard1, _rx1) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            Some(BridgeOwnerCrashPoint::AfterPersistBeforeBusinessOpen),
        );
        let err = run_candidate_entry(None).unwrap_err();
        assert!(
            err.contains("simulated_crash_after_persist_before_business"),
            "{err}"
        );
        assert_eq!(
            *hook1.steps.lock().unwrap(),
            vec!["owner_confirmed_persisted"]
        );
        drop(guard1);

        // Simulate KeepAlive restart as a new PID by replacing confirmed_owner_pid with a dead PID.
        let mut persisted = rig.read_journal().unwrap();
        assert_eq!(persisted.phase, BridgeTxPhase::OwnerConfirmed);
        persisted.confirmed_owner_pid = Some(exited_true_pid());
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &persisted).unwrap();

        let (_hook2, _guard2, rx2) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx2)).unwrap();
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }

    // Window 3: Crash after business open before finish_install -> KeepAlive new PID finishes and retires.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("crash-before-finish", dead_old_owner);
        let (_hook1, guard1, rx1) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            Some(BridgeOwnerCrashPoint::AfterBusinessOpenBeforeFinishInstall),
        );
        let (fwd_tx, fwd_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(res.unwrap_err().contains("simulated_crash_before_finish"));
            let _ = fwd_tx.send(Ok(()));
        });
        run_candidate_entry(Some(fwd_rx)).unwrap();
        waiter.join().unwrap();
        drop(guard1);
        assert_ne!(rig.read_job().state, "succeeded");
        assert!(rig.read_journal().is_some());

        let mut persisted = rig.read_journal().unwrap();
        persisted.confirmed_owner_pid = Some(exited_true_pid());
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &persisted).unwrap();

        let (_hook2, _guard2, rx2) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx2)).unwrap();
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }

    // Window 4: Crash after finish_install before journal retire -> KeepAlive new PID idempotently retires.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("crash-before-retire", dead_old_owner);
        let (_hook1, guard1, rx1) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            Some(BridgeOwnerCrashPoint::AfterFinishBeforeRetire),
        );
        let (fwd_tx, fwd_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                res.unwrap_err()
                    .contains("simulated_crash_after_finish_before_retire")
            );
            let _ = fwd_tx.send(Ok(()));
        });
        run_candidate_entry(Some(fwd_rx)).unwrap();
        waiter.join().unwrap();
        drop(guard1);
        assert_eq!(rig.read_job().state, "succeeded");
        assert_eq!(
            rig.read_journal().unwrap().phase,
            BridgeTxPhase::OwnerConfirmed
        );

        let mut persisted = rig.read_journal().unwrap();
        persisted.confirmed_owner_pid = Some(exited_true_pid());
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &persisted).unwrap();

        let (_hook2, _guard2, rx2) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx2)).unwrap();
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }
}

#[test]
fn legacy_owner_takeover_retries_unconfirmed_edge_complete_and_blocks_succeeded_on_failure() {
    let _env_guard = crate::test_env::lock();
    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("edge-complete-retry", dead_old_owner);
    rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
    let edge = FakeEdgeCompleteServer::start(true);

    // Run 1: Edge complete returns 500 -> never mark succeeded, never retire journal.
    {
        let (_hook1, _guard1, rx1) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            Some(edge.client()),
            Some(Ok(())),
            None,
        );
        let (fwd_tx, fwd_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = rx1.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(res.unwrap_err().contains("edge_complete_unconfirmed"));
            let _ = fwd_tx.send(Ok(()));
        });
        run_host_entry(Some(fwd_rx)).unwrap();
        waiter.join().unwrap();
        assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
        assert_ne!(rig.read_job().state, "succeeded");
        let persisted = rig.read_journal().unwrap();
        assert_eq!(persisted.phase, BridgeTxPhase::OwnerConfirmed);
        assert!(!persisted.edge_complete_confirmed);
    }

    // Run 2: Simulate KeepAlive restart + Link health failure -> still blocks succeeded and retire.
    {
        let mut persisted = rig.read_journal().unwrap();
        persisted.confirmed_owner_pid = Some(exited_true_pid());
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &persisted).unwrap();
        edge.fail_complete.store(false, Ordering::SeqCst);

        let (_hook2, _guard2, rx2) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            Some(edge.client()),
            Some(Err("simulated link offline".to_owned())),
            None,
        );
        let (fwd_tx, fwd_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = rx2.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(res.unwrap_err().contains("simulated link offline"));
            let _ = fwd_tx.send(Ok(()));
        });
        run_host_entry(Some(fwd_rx)).unwrap();
        waiter.join().unwrap();
        assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
        assert_ne!(rig.read_job().state, "succeeded");
        assert!(rig.read_journal().is_some());
    }

    // Run 3: Link healthy + Edge returns 200 -> retries complete, confirms journal, finishes, retires.
    {
        let mut persisted = rig.read_journal().unwrap();
        persisted.confirmed_owner_pid = Some(exited_true_pid());
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &persisted).unwrap();

        let (_hook3, _guard3, rx3) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            Some(edge.client()),
            Some(Ok(())),
            None,
        );
        run_host_entry(Some(rx3)).unwrap();
        assert_eq!(edge.calls.load(Ordering::SeqCst), 2);
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }
}

#[test]
fn legacy_owner_host_precheck_refuses_before_reaper_across_state_dir_and_precommit() {
    let _env_guard = crate::test_env::lock();

    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("host-reaper-ordering", dead_old_owner);
    let config_empty = rig.root.join("empty-config");
    let separate_state = rig.root.join("separate-state");
    fs::create_dir_all(&config_empty).unwrap();
    fs::create_dir_all(separate_state.join("update/bridge-tx")).unwrap();

    let _registry_env = EnvRestore::set(
        &[
            ("HERDR_MCP_CONFIG_DIR", Some(config_empty.as_path())),
            ("HERDR_MCP_STATE_DIR", Some(separate_state.as_path())),
        ],
        &[("HERDR_MCP_CHILD_REGISTRY", Some("1"))],
    );

    // Part A: Chosen and corrupt journals in separate HERDR_MCP_STATE_DIR must be refused
    // by precheck before any reaper/registry file is created.
    let active_bytes = fs::read(rig.config.join("update/bridge-tx/active.json")).unwrap();
    fs::write(
        separate_state.join("update/bridge-tx/active.json"),
        &active_bytes,
    )
    .unwrap();
    let err = crate::service_manager::precheck_app_journal_before_host_reap_disposition(
        &config_empty,
        &separate_state,
    )
    .unwrap_err();
    assert!(err.contains("store_identity_mismatch"), "{err}");
    assert!(!config_empty.join("child-process-registry.json").exists());
    assert!(!config_empty.join("child-process-reap-last.json").exists());
    assert!(!separate_state.join("child-process-registry.json").exists());

    fs::write(
        separate_state.join("update/bridge-tx/active.json"),
        b"{corrupt",
    )
    .unwrap();
    let err = crate::service_manager::precheck_app_journal_before_host_reap_disposition(
        &config_empty,
        &separate_state,
    )
    .unwrap_err();
    assert!(err.contains("corrupt_journal"), "{err}");
    assert!(!config_empty.join("child-process-registry.json").exists());

    // Part B: host.rs PrecommitHealthOnly -> AdmitBusiness transition must also precheck
    // before reap_confirmed_orphans_on_boot().
    let tx_id = "aptx-precommit-bridge-reaper";
    let gen_id = "rust-1234567890abcdef";
    let tx_dir = config_empty.join("runtime/app-transactions");
    fs::create_dir_all(&tx_dir).unwrap();
    let self_pid = u64::from(std::process::id());
    let tx_journal = serde_json::json!({
        "schema_version": 1,
        "transaction_id": tx_id,
        "kind": "update",
        "state": "in_progress",
        "cutover_committed": true,
        "from_layout": "single_host_app_v1",
        "to_layout": "single_host_app_v1",
        "app_bundle": {
            "app_path": "/Applications/Herdr MCP.app",
            "new_bundle_sha256": "b".repeat(64),
            "old_generation_id": "rust-0000000000000000",
            "new_generation_id": gen_id,
            "signing_certificate_fingerprint": "f".repeat(64),
            "signing_designated_requirement": "identifier \"dev.herdr.mcp\"",
            "rename_stage": "committed",
            "new_owner_pid": self_pid,
            "owner_launch_id": null
        },
        "created_at_ms": 1,
        "updated_at_ms": 2
    });
    fs::write(
        tx_dir.join(format!("{tx_id}.json")),
        serde_json::to_vec(&tx_journal).unwrap(),
    )
    .unwrap();
    let ptr = serde_json::json!({
        "schema_version": 1,
        "transaction_id": tx_id,
        "journal_file": format!("{tx_id}.json"),
        "cutover_committed": true,
        "committed_owner_pid": self_pid
    });
    fs::write(
        tx_dir.join("active.json"),
        serde_json::to_vec(&ptr).unwrap(),
    )
    .unwrap();

    let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
    rt_builder.worker_threads(2).enable_all();
    crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
    let rt = rt_builder.build().unwrap();
    let action = crate::service_manager::HostStartRecoveryAction::PrecommitHealthOnly {
        transaction_id: tx_id.to_owned(),
        generation_id: gen_id.to_owned(),
        config_dir: config_empty.clone(),
    };
    let res = rt.block_on(crate::host::run_host_for_precommit_test(
        0,
        none_backend(),
        action,
        std::future::pending::<()>(),
    ));
    let precommit_err = res.unwrap_err();
    assert!(precommit_err.contains("corrupt_journal"), "{precommit_err}");
    assert!(!config_empty.join("child-process-registry.json").exists());
    assert!(!config_empty.join("child-process-reap-last.json").exists());
    assert!(!separate_state.join("child-process-registry.json").exists());
    assert!(!config_empty.join("tcc-runtime-auth.json").exists());
}

#[test]
fn legacy_owner_link_run_refuses_before_lock_and_edge_probe_until_owner_confirmed() {
    let _env_guard = crate::test_env::lock();

    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("link-run-admission", dead_old_owner);
    let edge_hits = Arc::new(AtomicU64::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let edge_port = listener.local_addr().unwrap().port();
    let stop_edge = Arc::new(AtomicBool::new(false));
    let stop_edge_bg = Arc::clone(&stop_edge);
    let edge_hits_bg = Arc::clone(&edge_hits);
    let _ = listener.set_nonblocking(true);
    let edge_thread = std::thread::spawn(move || {
        while !stop_edge_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // Accepted sockets inherit the listener's nonblocking mode on macOS.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    edge_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ =
                        stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let edge_url = format!("ws://127.0.0.1:{edge_port}");
    let _link_env = EnvRestore::set(
        &[("HERDR_RUNTIME_CONTROL_DIR", Some(rig.config.as_path()))],
        &[
            ("HERDR_WORKSTATION_ID", Some("dev_local_fixture")),
            ("HERDR_DEVICE_NAME", Some("fixture")),
            ("HERDR_LINK_TOKEN", Some("test-only")),
            ("HERDR_EDGE_URL", Some(edge_url.as_str())),
            ("HERDR_MCP_ENDPOINT", Some("http://127.0.0.1:1/mcp")),
        ],
    );

    // 1. Chosen (business_admitted=false): refuses before Link lock and before Edge /health.
    let err = crate::link::run_link().unwrap_err();
    assert!(
        err.contains("bridge_link_start_refused:pending_new_owner"),
        "{err}"
    );
    assert_eq!(edge_hits.load(Ordering::SeqCst), 0);
    assert!(!rig.config.join("link-owner.lock").exists());

    // 2. Switched-Claimed (business_admitted=false, runtime/current -> target): also refuses.
    rig.write_journal(BridgeTxPhase::Claimed, false, dead_old_owner, true);
    let err = crate::link::run_link().unwrap_err();
    assert!(
        err.contains("bridge_link_start_refused:pending_new_owner"),
        "{err}"
    );
    assert_eq!(edge_hits.load(Ordering::SeqCst), 0);
    assert!(!rig.config.join("link-owner.lock").exists());

    // 3. Corrupt journal: refuses before Link lock and before Edge /health.
    fs::write(rig.config.join("update/bridge-tx/active.json"), b"{corrupt").unwrap();
    let err = crate::link::run_link().unwrap_err();
    assert!(
        err.contains("bridge_link_start_refused:corrupt_journal"),
        "{err}"
    );
    assert_eq!(edge_hits.load(Ordering::SeqCst), 0);
    assert!(!rig.config.join("link-owner.lock").exists());

    // 4. OwnerConfirmed (business_admitted=true + owner fields): precheck passes.
    rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
    let mut confirmed = rig.read_journal().unwrap();
    confirmed.phase = BridgeTxPhase::OwnerConfirmed;
    confirmed.business_admitted = true;
    confirmed.confirmed_owner_pid = Some(std::process::id());
    confirmed.confirmed_owner_start_sec = Some(1);
    confirmed.confirmed_owner_start_usec = Some(2);
    confirmed.confirmed_owner_vnode_dev = Some(3);
    confirmed.confirmed_owner_vnode_ino = Some(4);
    write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &confirmed).unwrap();
    crate::updater::precheck_bridge_admission_for_link_start(&[&rig.config]).unwrap();

    stop_edge.store(true, Ordering::SeqCst);
    let _ = edge_thread.join();
}

#[test]
fn legacy_owner_finalize_preserves_sqlite_posix_lock_on_business_store() {
    let _env_guard = crate::test_env::lock();

    let probe_posix_lock = |db_path: &Path| -> String {
        let out = Command::new("/usr/bin/python3")
            .arg("-c")
            .arg(
                "import fcntl, sys\nwith open(sys.argv[1], 'r+b') as f:\n try:\n  fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, 510, 0x40000002)\n  print('free')\n except BlockingIOError:\n  print('held')\n",
            )
            .arg(db_path)
            .output()
            .expect("run python3 lock probe");
        assert!(
            out.status.success(),
            "lock probe failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("sqlite-posix-lock", dead_old_owner);
    let db_path = rig.config.join("state.db");
    let edge = FakeEdgeCompleteServer::start(false);
    let (hook, _hook_guard, _rx) = rig.hook(
        true,
        Some(std::process::id() as libc::pid_t),
        Some(edge.client()),
        Some(Ok(())),
        None,
    );

    // 1. Prove prove_new_owner_live_facts does not drop an active SQLite IMMEDIATE lock.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        assert_eq!(probe_posix_lock(&db_path), "held");
        let paths = RuntimePaths::discover().unwrap();
        let journal = rig.read_journal().unwrap();
        legacy_worker::prove_new_owner_live_facts_for_test(&paths, &journal, Some(hook.as_ref()))
            .unwrap();
        assert_eq!(
            probe_posix_lock(&db_path),
            "held",
            "prove_new_owner_live_facts dropped SQLite POSIX lock"
        );
        conn.execute_batch("ROLLBACK;").unwrap();
    }

    // 2. Prove full finalize_bridge_owner_takeover preserves an active WAL read lock.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM meta;")
            .unwrap();
        assert_eq!(probe_posix_lock(&db_path), "held");

        let paths = RuntimePaths::discover().unwrap();
        let takeover = legacy_worker::takeover_bridge_owner_before_business(&paths, &rig.config)
            .unwrap()
            .unwrap();
        let state_store = Arc::new(Mutex::new(
            StateStore::open_existing_bound(
                &rig.config,
                takeover.expected_install_identity(),
                takeover.expected_store_identity(),
            )
            .unwrap(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let health_stop = Arc::new(AtomicBool::new(false));
        let health_stop_bg = Arc::clone(&health_stop);
        let _ = listener.set_nonblocking(true);
        let health_thread = std::thread::spawn(move || {
            while !health_stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Accepted sockets inherit the listener's nonblocking mode on macOS.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let body = br#"{"ok":true}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        legacy_worker::finalize_bridge_owner_takeover(
            &takeover,
            &state_store,
            port,
            &shutdown_rx,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            probe_posix_lock(&db_path),
            "held",
            "finalize_bridge_owner_takeover dropped SQLite POSIX lock"
        );

        health_stop.store(true, Ordering::SeqCst);
        let _ = health_thread.join();
        conn.execute_batch("ROLLBACK;").unwrap();
    }
}

#[test]
fn legacy_owner_shutdown_stops_in_flight_finalize_before_any_success_write() {
    let _env_guard = crate::test_env::lock();
    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("shutdown-in-flight", dead_old_owner);
    rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);
    let shutdown_on_request = Arc::clone(&shutdown_tx);
    // Shutdown arrives while the Edge complete request is in flight; the
    // response still reports success afterwards.
    let edge = FakeEdgeCompleteServer::start_with_request_hook(
        false,
        Some(Arc::new(move || {
            let _ = shutdown_on_request.send(true);
        })),
    );
    let (_hook, _hook_guard, _rx) = rig.hook(
        true,
        Some(std::process::id() as libc::pid_t),
        Some(edge.client()),
        Some(Ok(())),
        None,
    );
    let paths = RuntimePaths::discover().unwrap();
    let takeover = legacy_worker::takeover_bridge_owner_before_business(&paths, &rig.config)
        .unwrap()
        .unwrap();
    let state_store = Arc::new(Mutex::new(
        StateStore::open_existing_bound(
            &rig.config,
            takeover.expected_install_identity(),
            takeover.expected_store_identity(),
        )
        .unwrap(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let health = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let body = br#"{"ok":true}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });

    let error = legacy_worker::finalize_bridge_owner_takeover(
        &takeover,
        &state_store,
        port,
        &shutdown_rx,
        || Ok(()),
    )
    .unwrap_err();
    let _ = health.join();

    assert_eq!(error, "bridge_owner_takeover_stopped:shutdown");
    assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
    let journal = rig.read_journal().expect("journal must not be retired");
    assert_eq!(journal.phase, BridgeTxPhase::OwnerConfirmed);
    assert!(
        !journal.edge_complete_confirmed,
        "no journal write may follow a shutdown observed during the Edge call"
    );
    assert_ne!(rig.read_job().state, "succeeded");
    let status = legacy_worker::bridge_takeover_status_view(&paths).unwrap();
    assert!(
        status
            .get("last_error")
            .is_none_or(serde_json::Value::is_null),
        "a shutdown stop is not a finalize failure: {status}"
    );

    // A shutdown observed before any external call sends nothing to Edge.
    let error = legacy_worker::finalize_bridge_owner_takeover(
        &takeover,
        &state_store,
        port,
        &shutdown_rx,
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(error, "bridge_owner_takeover_stopped:shutdown");
    assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_owner_business_store_open_binds_proven_identity_no_create_no_migrate() {
    let _env_guard = crate::test_env::lock();

    // Case A: state.db deleted between proof and StateStore open -> refuse without creating.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("bound-store-deleted", dead_old_owner);
        let (hook, _guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let db_path = rig.config.join("state.db");
        let db_path_del = db_path.clone();
        *hook.before_state_store_open_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = fs::remove_file(&db_path_del);
        }));

        let err = run_candidate_entry(None).unwrap_err();
        assert!(err.contains("store_identity_mismatch"), "{err}");
        assert!(
            !db_path.exists(),
            "open_existing_bound must never recreate missing state.db"
        );
    }

    // Case B: state.db replaced with an empty file (different inode) -> refuse without migrating.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("bound-store-swapped", dead_old_owner);
        let (hook, _guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let db_path = rig.config.join("state.db");
        let swap_src = rig.root.join("blank-replacement.db");
        let db_path_swap = db_path.clone();
        *hook.before_state_store_open_hook.lock().unwrap() = Some(Box::new(move || {
            fs::write(&swap_src, b"").unwrap();
            fs::rename(&swap_src, &db_path_swap).unwrap();
        }));

        let err = run_candidate_entry(None).unwrap_err();
        assert!(err.contains("store_identity_mismatch"), "{err}");
        assert_eq!(
            fs::metadata(&db_path).unwrap().len(),
            0,
            "open_existing_bound must never migrate a replacement file"
        );
    }

    // Case C: state.db replaced after the business store opened but before the
    // exec registry opens its own connection -> the second writer is bound too.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("bound-exec-store-swapped", dead_old_owner);
        let (hook, _guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let db_path = rig.config.join("state.db");
        let swap_src = rig.root.join("blank-exec-replacement.db");
        let db_path_swap = db_path.clone();
        *hook.before_exec_store_open_hook.lock().unwrap() = Some(Box::new(move || {
            fs::write(&swap_src, b"").unwrap();
            fs::rename(&swap_src, &db_path_swap).unwrap();
        }));

        let err = run_candidate_entry(None).unwrap_err();
        assert!(err.contains("store_identity_mismatch"), "{err}");
        assert!(
            hook.steps
                .lock()
                .unwrap()
                .iter()
                .any(|s| s == "before_exec_store_open"),
            "the exec registry store open must be reached after the business store open"
        );
        assert_eq!(
            fs::metadata(&db_path).unwrap().len(),
            0,
            "the exec registry must never create or migrate a replacement business store"
        );
    }

    // Case D: after takeover, any later by-path open in this process (for
    // example the work compactor's periodic `StateStore::open`) is bound too.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("bound-by-path-open", dead_old_owner);
        let (_hook, _guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let paths = RuntimePaths::discover().unwrap();
        legacy_worker::takeover_bridge_owner_before_business(&paths, &rig.config)
            .unwrap()
            .unwrap();
        let db_path = rig.config.join("state.db");
        StateStore::open(&db_path).expect("the proven store itself opens through the binding");
        StateStore::open_in_dir(&rig.config, "state").expect("by-dir open of the proven store");

        let swap_src = rig.root.join("blank-late-replacement.db");
        fs::write(&swap_src, b"").unwrap();
        fs::rename(&swap_src, &db_path).unwrap();
        let Err(err) = StateStore::open(&db_path) else {
            panic!("substitute must be refused");
        };
        assert!(err.contains("store_identity_mismatch"), "{err}");
        let Err(err) = StateStore::open_in_dir(&rig.config, "state") else {
            panic!("substitute must be refused");
        };
        assert!(err.contains("store_identity_mismatch"), "{err}");
        // Spelling aliases resolve to the same directory identity (APFS is
        // case-insensitive by default) and must not reach the substitute.
        assert!(StateStore::open(rig.config.join("STATE.db")).is_err());
        assert!(StateStore::open_in_dir(&rig.config, "STATE").is_err());
        let dotdot = rig.config.join("..").join(rig.config.file_name().unwrap());
        assert!(StateStore::open_in_dir(&dotdot, "state").is_err());
        assert!(
            StateStore::open_in_dir(&rig.config, "other").is_err(),
            "the bound dir hosts only the business store"
        );
        assert_eq!(
            fs::metadata(&db_path).unwrap().len(),
            0,
            "substitute never migrated"
        );

        fs::remove_file(&db_path).unwrap();
        assert!(StateStore::open(&db_path).is_err());
        assert!(
            !db_path.exists(),
            "a bound store must never be recreated by path"
        );
    }
}

#[test]
fn legacy_owner_split_finalize_requires_fresh_online_link_telemetry() {
    let _env_guard = crate::test_env::lock();

    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("split-link-telemetry", dead_old_owner);
    rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
    let edge = FakeEdgeCompleteServer::start(false);

    // Mark workstation as enrolled so split candidate enforces split Link online health.
    let mut cfg = Config::fresh_install_default_for_instance(&InstanceId::default_instance());
    cfg.runtime_backend = ConfigRuntimeBackend::None;
    cfg.edge_public_origin = Some("https://edge.example.com".to_owned());
    cfg.edge_device_id = Some("dev_01JABCDEFGHJKMNPQRSTVWXYZ1".to_owned());
    fs::write(rig.config.join("config.json"), cfg.render()).unwrap();
    fs::set_permissions(
        rig.config.join("config.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let telemetry_path = rig.config.join(crate::link::telemetry::TELEMETRY_FILE);
    // Direct unit checks on the shared online + freshness predicate:
    // missing, stale, and non-online (reconnecting) telemetry all fail.
    let err_missing = crate::link::telemetry::verify_link_telemetry_online(
        &rig.config,
        super::now_ms_i64(),
        crate::link::telemetry::LINK_ONLINE_FRESHNESS_WINDOW_MS,
    )
    .unwrap_err();
    assert!(err_missing.contains("missing"), "{err_missing}");

    let mut telemetry = crate::link::telemetry::LinkTransportTelemetry::default();
    telemetry.record_disconnected(super::now_ms_i64());
    crate::link::telemetry::publish(&telemetry_path, &telemetry, super::now_ms_i64()).unwrap();
    let err_reconnecting = crate::link::telemetry::verify_link_telemetry_online(
        &rig.config,
        super::now_ms_i64(),
        crate::link::telemetry::LINK_ONLINE_FRESHNESS_WINDOW_MS,
    )
    .unwrap_err();
    assert!(
        err_reconnecting.contains("not online"),
        "{err_reconnecting}"
    );

    // Seed stale online telemetry before starting the split candidate so Attempt 1 deterministically fails as stale.
    let mut stale = crate::link::telemetry::LinkTransportTelemetry::default();
    stale.record_online(1_000);
    crate::link::telemetry::publish(&telemetry_path, &stale, 1_000).unwrap();

    let (tx, rx) = mpsc::channel();
    let split_hook = Arc::new(BridgeOwnerTestHook {
        allow_named_instance: false,
        target_version: Some("1.5.0".to_owned()),
        launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
        match_self_vnode_to_target: true,
        cas_client_override: Some(edge.client()),
        link_health_override: None,
        skip_split_link_reconcile: true,
        split_link_wait_override: Some(Duration::from_millis(10)),
        retry_backoff_override: Some(Duration::from_millis(100)),
        before_state_store_open_hook: Mutex::new(None),
        before_exec_store_open_hook: Mutex::new(None),
        crash_point: Mutex::new(None),
        steps: Arc::new(Mutex::new(Vec::new())),
        finalization_done_tx: Mutex::new(Some(tx)),
    });
    let _split_guard = legacy_worker::install_bridge_owner_test_hook(&rig.config, split_hook);

    let config_dir = rig.config.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let coordinator = std::thread::spawn(move || {
        // Attempt 1: stale online telemetry -> fails, Edge complete not called.
        let r1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(r1.unwrap_err().contains("stale"));

        let paths = RuntimePaths::discover().unwrap();
        let view1 = legacy_worker::bridge_takeover_status_view(&paths).unwrap();
        assert_eq!(view1["finish_pending"], true);
        assert!(
            view1["last_error"]
                .as_str()
                .unwrap()
                .contains("split link health check failed")
        );

        // Write fresh online telemetry while running -> next retry succeeds!
        let mut fresh = crate::link::telemetry::LinkTransportTelemetry::default();
        fresh.record_online(super::now_ms_i64());
        crate::link::telemetry::publish(&telemetry_path, &fresh, super::now_ms_i64()).unwrap();
        let mut succeeded = false;
        for _ in 0..8 {
            let res = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if res.is_ok() {
                succeeded = true;
                break;
            }
        }
        assert!(succeeded, "expected split finalization retry to succeed");
        assert!(!config_dir.join("update/bridge-tx/active.json").exists());
        let _ = done_tx.send(Ok(()));
    });

    run_candidate_entry(Some(done_rx)).unwrap();
    coordinator.join().unwrap();
    assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.read_job().state, "succeeded");
}

#[test]
fn legacy_owner_running_process_retries_finalize_without_restart_and_idempotent_rw_probe() {
    let _env_guard = crate::test_env::lock();

    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("running-retry-idempotent", dead_old_owner);
    rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
    let edge = FakeEdgeCompleteServer::start(true);

    let (tx, rx) = mpsc::channel();
    let hook = Arc::new(BridgeOwnerTestHook {
        allow_named_instance: false,
        target_version: Some("1.5.0".to_owned()),
        launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
        match_self_vnode_to_target: true,
        cas_client_override: Some(edge.client()),
        link_health_override: Some(Ok(())),
        skip_split_link_reconcile: false,
        split_link_wait_override: None,
        retry_backoff_override: Some(Duration::from_millis(25)),
        before_state_store_open_hook: Mutex::new(None),
        before_exec_store_open_hook: Mutex::new(None),
        crash_point: Mutex::new(None),
        steps: Arc::new(Mutex::new(Vec::new())),
        finalization_done_tx: Mutex::new(Some(tx)),
    });
    let _guard = install_bridge_owner_test_hook(&rig.config, Arc::clone(&hook));

    let (done_tx, done_rx) = mpsc::channel();
    let edge_fail_flag = Arc::clone(&edge.fail_complete);
    let coordinator = std::thread::spawn(move || {
        // First attempt hits Edge 500 -> finish_pending with last_error.
        let r1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(r1.unwrap_err().contains("edge_complete_unconfirmed"));

        let paths = RuntimePaths::discover().unwrap();
        let status = legacy_worker::bridge_takeover_status_view(&paths).unwrap();
        assert_eq!(status["finish_pending"], true);
        assert!(status["finalize_attempts"].as_u64().unwrap() >= 1);
        assert!(
            status["last_error"]
                .as_str()
                .unwrap()
                .contains("edge_complete_unconfirmed")
        );

        // Recover Edge WITHOUT restarting the running host process.
        edge_fail_flag.store(false, Ordering::SeqCst);
        let mut succeeded = false;
        for _ in 0..8 {
            let res = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if res.is_ok() {
                succeeded = true;
                break;
            }
        }
        assert!(succeeded, "retry in running process failed");
        assert!(legacy_worker::bridge_takeover_status_view(&paths).is_none());
        let _ = done_tx.send(Ok(()));
    });

    run_host_entry(Some(done_rx)).unwrap();
    coordinator.join().unwrap();

    assert!(edge.calls.load(Ordering::SeqCst) >= 2);
    assert!(rig.read_journal().is_none());
    assert_eq!(rig.read_job().state, "succeeded");

    // Verify idempotent generation_transition event (written once, not per retry) and clean meta probe.
    let conn = rusqlite::Connection::open(rig.config.join("state.db")).unwrap();
    let transition_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM service_events WHERE action = 'generation_transition' AND outcome = 'committed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        transition_count, 1,
        "retries must not append duplicate generation_transition rows"
    );
    let probe_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM meta WHERE key = 'bridge_owner_rw_probe'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(probe_count, 0);
}

#[test]
fn legacy_owner_takeover_accepts_1_5_1_and_enforces_version_and_missing_journal_rule() {
    let _env_guard = crate::test_env::lock();

    // 1. 1.5.1 and 1.6.0 takeover + finalize succeed end-to-end when owner binary matches.
    for bridge_ver in ["1.5.1", "1.6.0"] {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new_for_version(
            &format!("takeover-{}", bridge_ver.replace('.', "")),
            dead_old_owner,
            bridge_ver,
        );
        let (_hook, _hook_guard, rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx))
            .unwrap_or_else(|e| panic!("{bridge_ver} candidate takeover must succeed: {e}"));
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }

    // 2. Non-bridge (1.4.1, 1.7.0) and mismatched 1.5.0 / 1.6.0 fail closed against a 1.5.1 journal.
    // Versions are explicit so the test holds for any compiled crate version.
    for (label, hook_ver) in [
        ("non-bridge-1.4.1", Some("1.4.1".to_owned())),
        ("non-bridge-1.7.0", Some("1.7.0".to_owned())),
        ("mismatch-1.5.0", Some("1.5.0".to_owned())),
        ("mismatch-1.6.0", Some("1.6.0".to_owned())),
    ] {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new_for_version(label, dead_old_owner, "1.5.1");
        let hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: hook_ver,
            launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
            match_self_vnode_to_target: true,
            cas_client_override: None,
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: false,
            split_link_wait_override: None,
            retry_backoff_override: None,
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(None),
        });
        let _hook_guard = install_bridge_owner_test_hook(&rig.config, Arc::clone(&hook));
        let err = run_candidate_entry(None).unwrap_err();
        assert_eq!(
            err, "bridge_owner_takeover_refused:conflicting_journal",
            "case={label}"
        );
        assert!(hook.steps.lock().unwrap().is_empty(), "case={label}");
    }

    // 3. Historical journal missing `target_version` only matches 1.5.0, never 1.5.1.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new_for_version("missing-journal-ver", dead_old_owner, "1.5.0");
        let mut journal = rig.read_journal().unwrap();
        journal.target_version = None;
        write_bridge_journal(&rig.config.join("update/bridge-tx/active.json"), &journal).unwrap();

        // 1.5.1 owner refuses a historical journal lacking target_version.
        let (hook_151, guard_151, _rx_151) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        drop(guard_151);
        let mut hook_151 = Arc::try_unwrap(hook_151).ok().unwrap();
        hook_151.target_version = Some("1.5.1".to_owned());
        let hook_151 = Arc::new(hook_151);
        let guard_151 = install_bridge_owner_test_hook(&rig.config, Arc::clone(&hook_151));
        let err_151 = run_candidate_entry(None).unwrap_err();
        assert_eq!(err_151, "bridge_owner_takeover_refused:conflicting_journal");
        assert!(hook_151.steps.lock().unwrap().is_empty());
        drop(guard_151);

        // 1.5.0 owner admits and finalizes the historical journal with its 1.5.0 job.
        let (_hook_150, _guard_150, rx_150) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        run_candidate_entry(Some(rx_150))
            .expect("1.5.0 owner must admit historical journal without target_version");
        assert!(rig.read_journal().is_none());
        assert_eq!(rig.read_job().state, "succeeded");
    }
}

fn sqlite_rows(db: &Path, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let width = stmt.column_count();
    stmt.query_map([], |row| {
        (0..width)
            .map(|i| row.get::<_, rusqlite::types::Value>(i))
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn sqlite_schema_version(db: &Path) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(
        "SELECT value FROM meta WHERE key = 'schema_version'",
        [],
        |row| row.get::<_, String>(0),
    )
    .unwrap()
    .parse()
    .unwrap()
}

fn dir_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

/// Every store write stock v1.4.1 (tag v1.4.1, commit 6c194d8f) can issue on its own
/// startup, update and install paths, replayed verbatim against the post-bridge config.
/// Stock v1.4.1 has no Edge CAS client and never names `update/bridge-tx`, so those
/// records have no stock writer at all.
fn replay_stock_v141_against_post_bridge_config(rig: &OwnerRig) {
    let update_db = rig.config.join("update/state.db");
    let state_db = rig.config.join("state.db");
    // Both stores open on v1.4.1 without migration or refusal: updater_store.rs
    // UPDATE_STORE_SCHEMA_VERSION = 3 (accepts 1..=3), state_store.rs SCHEMA_VERSION = 16.
    assert!((1..=3).contains(&sqlite_schema_version(&update_db)));
    assert_eq!(sqlite_schema_version(&state_db), 16);
    // `update repair` refuses before any change when the store is not newer than 3.
    assert!(sqlite_schema_version(&update_db) <= 3);

    let update = rusqlite::Connection::open(&update_db).unwrap();
    // `recover_or_reject_active_update` only sees queued/installing jobs.
    let active: Vec<String> = update
        .prepare("SELECT job_id FROM update_jobs WHERE state IN ('queued', 'installing') ORDER BY created_at DESC LIMIT 1")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(active.is_empty(), "stock recovery must find no active job");
    // `fail_active_update_job` is conditioned on an active state.
    let failed = update
        .execute(
            "UPDATE update_jobs
             SET state = 'failed', detail = ?2, updated_at = ?3
             WHERE job_id = ?1 AND state IN ('queued', 'installing')",
            rusqlite::params![
                rig.job_id,
                "previous update worker is no longer running",
                999_999
            ],
        )
        .unwrap();
    assert_eq!(failed, 0);
    // `update worker <job>` refuses a non-queued job before `set_update_worker_pid`.
    let state: String = update
        .query_row(
            "SELECT state FROM update_jobs WHERE job_id = ?1",
            [&rig.job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(state, "queued", "stock worker must refuse before writing");
    drop(update);

    // Stock `service install` of its own program: append-only generation transition plus
    // program selection (runtime/current and split plist) back to the source generation.
    let state = rusqlite::Connection::open(&state_db).unwrap();
    state
        .execute(
            "INSERT INTO service_events (action, outcome, generation_id, at, detail)
             VALUES ('generation_transition', 'committed', ?1, ?2, ?3)",
            rusqlite::params![
                rig.source_gen,
                999_999,
                "{\"trigger\":\"stock-v141-reinstall\"}"
            ],
        )
        .unwrap();
    drop(state);
    let current = rig.config.join("runtime/current");
    fs::remove_file(&current).unwrap();
    symlink(Path::new("generations").join(&rig.source_gen), &current).unwrap();
    fs::write(&rig.plist_path, &rig.source_plist_bytes).unwrap();
}

#[test]
fn legacy_owner_downgrade_to_stock_v141_after_success_keeps_every_new_ack() {
    let _env_guard = crate::test_env::lock();
    let dead_old_owner = exited_true_pid();
    let rig = OwnerRig::new("downgrade-after-success", dead_old_owner);
    rig.write_journal(BridgeTxPhase::Claimed, false, dead_old_owner, true);
    let edge = FakeEdgeCompleteServer::start(false);
    let (_hook, _hook_guard, rx) = rig.hook(
        true,
        Some(std::process::id() as libc::pid_t),
        Some(edge.client()),
        None,
        None,
    );
    run_host_entry(Some(rx)).expect("bridge owner takeover must succeed");
    assert_eq!(edge.calls.load(Ordering::SeqCst), 1);

    // New ACKs written by the successful bridge.
    let update_db = rig.config.join("update/state.db");
    let state_db = rig.config.join("state.db");
    let retired = rig.config.join("update/bridge-tx/retired");
    assert!(rig.read_journal().is_none());
    let job = rig.read_job();
    assert_eq!(job.state, "succeeded");
    let retired_files = dir_files(&retired);
    let retired_journal: BridgeProgramTxJournal = retired_files
        .iter()
        .find(|(path, _)| path.ends_with("active.json"))
        .map(|(_, bytes)| serde_json::from_slice(bytes).unwrap())
        .expect("retired journal");
    assert_eq!(retired_journal.phase, BridgeTxPhase::OwnerConfirmed);
    assert!(retired_journal.edge_complete_confirmed);
    assert!(retired_journal.business_admitted);
    let jobs_before = sqlite_rows(&update_db, "SELECT * FROM update_jobs ORDER BY job_id");
    let update_meta_before = sqlite_rows(&update_db, "SELECT key, value FROM meta ORDER BY key");
    let events_before = sqlite_rows(&state_db, "SELECT * FROM service_events ORDER BY event_id");
    let bridge_transition = StateStore::open_in_dir(&rig.config, "state")
        .unwrap()
        .latest_generation_transition()
        .unwrap()
        .unwrap();
    assert!(bridge_transition.trigger.contains(&rig.job_id));
    let store_meta = fs::metadata(&state_db).unwrap();

    replay_stock_v141_against_post_bridge_config(&rig);

    // Program selection moved back; every new ACK is byte-identical.
    assert_eq!(
        fs::read_link(rig.config.join("runtime/current")).unwrap(),
        Path::new("generations").join(&rig.source_gen)
    );
    assert_eq!(
        sqlite_rows(&update_db, "SELECT * FROM update_jobs ORDER BY job_id"),
        jobs_before
    );
    assert_eq!(
        sqlite_rows(&update_db, "SELECT key, value FROM meta ORDER BY key"),
        update_meta_before
    );
    let events_after = sqlite_rows(&state_db, "SELECT * FROM service_events ORDER BY event_id");
    assert_eq!(events_after.len(), events_before.len() + 1);
    assert_eq!(
        &events_after[..events_before.len()],
        events_before.as_slice()
    );
    assert_eq!(dir_files(&retired), retired_files);
    assert!(rig.read_journal().is_none());
    let store_meta_after = fs::metadata(&state_db).unwrap();
    assert_eq!(
        (store_meta_after.dev(), store_meta_after.ino()),
        (store_meta.dev(), store_meta.ino())
    );
    assert_eq!(edge.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn legacy_owner_takeover_updates_generation_ledger_idempotently_and_preserves_before_admission() {
    let _env_guard = crate::test_env::lock();

    // Subcase A: retry idempotency + pre-existing target generation reactivation + host_migrate preflight passes.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("ledger-retry-idempotent", dead_old_owner);
        rig.write_journal(BridgeTxPhase::Chosen, false, dead_old_owner, true);
        let source_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.source_gen)
            .join("herdr-mcp");
        let target_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.target_gen)
            .join("herdr-mcp");
        {
            let mut store = StateStore::open_in_dir(&rig.config, "state").unwrap();
            store
                .stage_runtime_generation(
                    &rig.source_gen,
                    &source_bin.to_string_lossy(),
                    &rig.source_sha,
                    "service-install",
                    10,
                )
                .unwrap();
            store
                .prepare_service_rollback(&crate::state_store::ServiceRollbackRecord {
                    rollback_id: "rb-source-pre-bridge".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: rig.source_gen.clone(),
                    server_plist_backup: None,
                    watchdog_plist_backup: None,
                    previous_current_target: None,
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 10,
                    state: "prepared".to_owned(),
                })
                .unwrap();
            store
                .activate_runtime_generation_with_rollback(
                    &rig.source_gen,
                    Some("rb-source-pre-bridge"),
                    20,
                )
                .unwrap();
            // Pre-existing target row from an earlier downgrade-then-rebridge (installed_at=5 must be preserved).
            store
                .stage_runtime_generation(
                    &rig.target_gen,
                    &target_bin.to_string_lossy(),
                    &rig.target_sha,
                    "service-install",
                    5,
                )
                .unwrap();
        }
        let conn = rusqlite::Connection::open(rig.config.join("state.db")).unwrap();
        conn.execute(
            "UPDATE runtime_generations SET state = 'previous', deactivated_at = 9 WHERE generation_id = ?1",
            [&rig.target_gen],
        )
        .unwrap();
        drop(conn);

        let edge = FakeEdgeCompleteServer::start(true);
        let (tx, rx) = mpsc::channel();
        let hook = Arc::new(BridgeOwnerTestHook {
            allow_named_instance: false,
            target_version: Some("1.5.0".to_owned()),
            launchd_pid: Arc::new(Mutex::new(Some(std::process::id() as libc::pid_t))),
            match_self_vnode_to_target: true,
            cas_client_override: Some(edge.client()),
            link_health_override: Some(Ok(())),
            skip_split_link_reconcile: false,
            split_link_wait_override: None,
            retry_backoff_override: Some(Duration::from_millis(25)),
            before_state_store_open_hook: Mutex::new(None),
            before_exec_store_open_hook: Mutex::new(None),
            crash_point: Mutex::new(None),
            steps: Arc::new(Mutex::new(Vec::new())),
            finalization_done_tx: Mutex::new(Some(tx)),
        });
        let _guard = install_bridge_owner_test_hook(&rig.config, Arc::clone(&hook));

        let (done_tx, done_rx) = mpsc::channel();
        let edge_fail_flag = Arc::clone(&edge.fail_complete);
        let coordinator = std::thread::spawn(move || {
            let r1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(r1.unwrap_err().contains("edge_complete_unconfirmed"));
            edge_fail_flag.store(false, Ordering::SeqCst);
            let mut succeeded = false;
            for _ in 0..8 {
                if rx.recv_timeout(Duration::from_secs(5)).unwrap().is_ok() {
                    succeeded = true;
                    break;
                }
            }
            assert!(succeeded, "retry in running host failed");
            let _ = done_tx.send(Ok(()));
        });

        run_host_entry(Some(done_rx)).unwrap();
        coordinator.join().unwrap();

        assert!(edge.calls.load(Ordering::SeqCst) >= 2);
        let conn = rusqlite::Connection::open(rig.config.join("state.db")).unwrap();
        let (target_state, target_installed_at, target_deactivated): (String, i64, Option<i64>) =
            conn.query_row(
                "SELECT state, installed_at, deactivated_at FROM runtime_generations WHERE generation_id = ?1",
                [&rig.target_gen],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(target_state, "active");
        assert_eq!(
            target_installed_at, 5,
            "MIN(installed_at) must be preserved"
        );
        assert!(target_deactivated.is_none());

        let (source_state, source_deactivated): (String, Option<i64>) = conn
            .query_row(
                "SELECT state, deactivated_at FROM runtime_generations WHERE generation_id = ?1",
                [&rig.source_gen],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(source_state, "previous");
        assert!(source_deactivated.is_some());

        let rb_state: String = conn
            .query_row(
                "SELECT state FROM service_rollbacks WHERE rollback_id = 'rb-source-pre-bridge'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rb_state, "superseded");

        let transition_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM service_events WHERE action = 'generation_transition' AND outcome = 'committed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(transition_count, 1);

        let probe_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key = 'bridge_owner_rw_probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(probe_count, 0);

        let home = rig.root.join("home");
        let paths = RuntimePaths::discover().unwrap();
        let (cfg, _) = Config::read_only_for_instance(&paths.config_file, &paths.instance).unwrap();
        let probes = crate::single_host::SingleHostLiveProbes {
            mcp_loaded: Some(true),
            mcp_running: Some(true),
            link_loaded: Some(false),
            supervisor_loaded: Some(false),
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
        assert!(
            inventory.preflight_ok,
            "expected preflight_ok=true after bridge takeover, issues={:?}",
            inventory.preflight_issues
        );
    }

    // Subcase B: refused takeover before OwnerConfirmed leaves runtime_generations & service_rollbacks untouched.
    {
        let dead_old_owner = exited_true_pid();
        let rig = OwnerRig::new("ledger-refused-no-mutation", dead_old_owner);
        let source_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.source_gen)
            .join("herdr-mcp");
        {
            let mut store = StateStore::open_in_dir(&rig.config, "state").unwrap();
            store
                .stage_runtime_generation(
                    &rig.source_gen,
                    &source_bin.to_string_lossy(),
                    &rig.source_sha,
                    "service-install",
                    10,
                )
                .unwrap();
            store
                .prepare_service_rollback(&crate::state_store::ServiceRollbackRecord {
                    rollback_id: "rb-source-intact".to_owned(),
                    source_kind: "rust".to_owned(),
                    activated_generation_id: rig.source_gen.clone(),
                    server_plist_backup: None,
                    watchdog_plist_backup: None,
                    previous_current_target: None,
                    server_was_loaded: true,
                    watchdog_was_loaded: false,
                    created_at: 10,
                    state: "prepared".to_owned(),
                })
                .unwrap();
            store
                .activate_runtime_generation_with_rollback(
                    &rig.source_gen,
                    Some("rb-source-intact"),
                    20,
                )
                .unwrap();
        }
        // Corrupt target binary digest so takeover refuses before OwnerConfirmed / business store open.
        let target_bin = rig
            .config
            .join("runtime/generations")
            .join(&rig.target_gen)
            .join("herdr-mcp");
        fs::write(&target_bin, b"tampered-target-binary").unwrap();

        let (_hook, _hook_guard, _rx) = rig.hook(
            true,
            Some(std::process::id() as libc::pid_t),
            None,
            Some(Ok(())),
            None,
        );
        let err = run_host_entry(None).unwrap_err();
        assert!(err.starts_with("bridge_owner_takeover_refused:"), "{err}");

        let store = StateStore::open_in_dir(&rig.config, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            rig.source_gen
        );
        assert_eq!(
            store
                .latest_ready_service_rollback()
                .unwrap()
                .unwrap()
                .rollback_id,
            "rb-source-intact"
        );
    }
}
