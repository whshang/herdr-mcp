// Isolation receipt for the public command produced by v1.4.1's detached and GUI spawners.
// This is NOT signed-release qualification. Never enter an actual platform installation.
const WORKER_ROUTE_HELPER: &str =
    "service_manager::macos::app_tx::tests::stock_worker_route_helper";

#[test]
#[ignore = "stop-only subprocess for the stock staged-worker contract"]
fn stock_worker_route_helper() {
    let root = fs::canonicalize(std::env::var_os("HERDR_TEST_WORKER_ROOT").unwrap()).unwrap();
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("herdr-tcc3-worker-route-")
    );
    let paths = crate::paths::RuntimePaths::discover().unwrap();
    assert_eq!(paths.config_dir, root.join("config"));
    assert_eq!(
        PathBuf::from(std::env::var_os("HOME").unwrap()),
        root.join("home")
    );
    let job = std::env::var("HERDR_TEST_WORKER_JOB").unwrap();
    crate::updater::stop_before_worker_install_for_test();
    let error = crate::run_public_argv(
        ["update", "worker", "--job", &job].map(str::to_owned),
        |_| Ok(()),
    )
    .unwrap_err();
    // Export only the selected branch, not environment/plist secrets.
    fs::write(root.join("worker-route-receipt"), error.as_bytes()).unwrap();
}

#[test]
#[ignore = "known red: unauthenticated v1.4.1-shaped worker must not fall into generic install"]
fn stock_worker_public_entry_unqualified_split_must_not_enter_generic_install() {
    use crate::updater_store::{UpdateJobRecord, UpdateStore};
    let root = isolated_root("worker-route");
    fs::create_dir_all(&root).unwrap();
    let root = fs::canonicalize(root).unwrap();
    let _cleanup = RootCleanup(root.clone());
    let home = root.join("home");
    let config = root.join("config");
    fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
    fs::create_dir_all(&config).unwrap();
    let old_image = PathBuf::from("/usr/bin/true");
    let p = &ServicePaths::for_values(
        InstanceId::parse("worker-route").unwrap(),
        home,
        config.clone(),
        old_image.clone(),
        old_image,
        root.join("herdr.sock"),
    );
    let stock_shape = prepare_generation(p).unwrap();
    switch_current(p, &stock_shape).unwrap();
    let old_generation = stock_shape.generation_id;
    assert!(!app_layout_marker_path(p).exists());
    assert!(fs::symlink_metadata(&stock_shape.binary).unwrap().is_file());
    let (_bound, _, plist) = write_mixed_legacy_plist(p, &old_generation, true);
    drop(StateStore::open_in_dir(&config, "state").unwrap());
    let installed =
        crate::service_manager::inspect_service_artifacts(&p.home, &p.config_dir, &p.instance);
    assert_eq!(
        installed.service_layout,
        Some(ServiceLayout::SplitCandidateV1)
    );
    assert_eq!(
        installed.plist_generation.as_deref(),
        Some(old_generation.as_str())
    );
    assert_eq!(
        installed.current_generation.as_deref(),
        Some(old_generation.as_str())
    );

    let paths = crate::paths::RuntimePaths {
        config_dir: p.config_dir.clone(),
        config_file: p.config_dir.join("config.json"),
        instance: p.instance.clone(),
        herdr_socket: Some(p.herdr_socket.clone()),
        dev_state_dir: root.join("dev"),
    };
    let c = crate::contract::identity().unwrap();
    let version = "1.5.0";
    let schema = crate::state_store::SCHEMA_VERSION;
    // Only simulates conventional version output for a candidate (same fixture contract as
    // updater/scheduled_tests.rs). It does not establish any stock release or protocol trust.
    let payload = format!(
        "#!/bin/sh\n[ \"$1\" = version ] || exit 41\nprintf '%s\\n' 'herdr-mcp {version}' 'contract epoch {} / {} tools' 'contract hash {}' 'state schema {schema}'\n",
        c.epoch, c.tool_count, c.hash
    );
    let digest = sha256_bytes(payload.as_bytes());
    let id = format!("upd-1000-100-{}", &digest[..8]);
    let binary = p
        .config_dir
        .join("update/jobs")
        .join(&id)
        .join("herdr-mcp-candidate");
    atomic_write_fsynced(&binary, payload.as_bytes(), 0o700).unwrap();
    let target = "aarch64-apple-darwin";
    let job = UpdateJobRecord {
        job_id: id.clone(),
        version: version.into(),
        target: target.into(),
        asset_name: format!("herdr-mcp-{version}-{target}"),
        sha256: digest.clone(),
        binary_path: binary.to_str().unwrap().into(),
        state_schema_source: schema,
        state_schema_target: schema,
        state: "queued".into(),
        detail: Some("verified candidate staged".into()),
        worker_pid: None,
        created_at: 1000,
        updated_at: 1000,
    };
    UpdateStore::open(&paths)
        .unwrap()
        .create_update_job(&job)
        .unwrap();
    let sidecars = [
        crate::tcc_broker::broker_path(&p.config_dir),
        p.config_dir.join("tcc-runtime-auth.json"),
        p.config_dir.join("config.json"),
    ];
    for name in &sidecars {
        atomic_write_fsynced(name, b"isolated fixture; not credentials", 0o600).unwrap();
    }
    let db = snapshot_ledger_bytes(&p.config_dir);
    let pointer = current_target(p).unwrap().unwrap();
    let source_hash = file_sha256(&fs::canonicalize(&p.current_binary).unwrap()).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            WORKER_ROUTE_HELPER,
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &p.home)
        .env("HERDR_MCP_INSTANCE", p.instance.name().unwrap())
        .env("HERDR_MCP_CONFIG_DIR", &p.config_dir)
        .env("HERDR_TEST_WORKER_ROOT", &root)
        .env("HERDR_TEST_WORKER_JOB", &id)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let actual = fs::read_to_string(root.join("worker-route-receipt")).unwrap();
    assert_eq!(fs::read(&p.plist).unwrap(), plist);
    assert_eq!(current_target(p).unwrap().unwrap(), pointer);
    assert_eq!(
        file_sha256(&fs::canonicalize(&p.current_binary).unwrap()).unwrap(),
        source_hash
    );
    assert!(db == snapshot_ledger_bytes(&p.config_dir));
    for name in &sidecars {
        assert_eq!(
            fs::read(name).unwrap(),
            b"isolated fixture; not credentials"
        );
    }
    assert_eq!(file_sha256(&binary).unwrap(), digest);
    let final_job = UpdateStore::open(&paths)
        .unwrap()
        .update_job(&id)
        .unwrap()
        .unwrap();
    eprintln!(
        "WORKER_ROUTE probe=version_ok staged_bytes_sha256={digest} source_generation={} current_exe_sha256={source_hash} old_and_new_schema={schema} job_state={} select={actual}",
        old_generation, final_job.state
    );
    assert_eq!(
        actual, "legacy_worker_unqualified_before_activation",
        "split worker did not report a verified special route or a pre-activation refusal; stock job carries no authenticated source/compatibility/writer contract; actual service actions were stopped"
    );
}
