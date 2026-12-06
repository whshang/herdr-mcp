//! Scheduled-update acceptance tests. Only release networking is substituted:
//! parsing, auto dispatch, byte verification, probing, job persistence and
//! detached candidate execution use the real updater. Platform activation is
//! represented by the service manager's real durable generation transaction;
//! no installed runtime or platform service is touched.

use super::*;
use crate::contract::ContractIdentity;
use crate::state_store::{ServiceRollbackRecord, StateStore};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    static RELEASE: RefCell<Option<ReleaseFixture>> = const { RefCell::new(None) };
}

struct ReleaseFixture {
    manifest: Vec<u8>,
    identity: ReleaseIdentity,
    local: ContractIdentity,
    asset_url: Url,
    asset_name: String,
    asset_sha256: String,
    attestations: Vec<String>,
}

pub(super) fn local_contract() -> Option<ContractIdentity> {
    RELEASE.with(|slot| slot.borrow().as_ref().map(|release| release.local.clone()))
}

pub(super) fn metadata(url: &Url, label: &str) -> Option<Vec<u8>> {
    RELEASE.with(|slot| {
        let slot = slot.borrow();
        let release = slot.as_ref()?;
        assert_eq!(label, "release manifest");
        assert!(url.as_str().ends_with("/runtime-manifest.json"));
        Some(release.manifest.clone())
    })
}

pub(super) fn asset_url(original: &Url) -> Url {
    RELEASE.with(|slot| {
        slot.borrow().as_ref().map_or_else(
            || original.clone(),
            |release| {
                assert!(original.as_str().ends_with(&release.asset_name));
                release.asset_url.clone()
            },
        )
    })
}

// External signature-verifier boundary. The real protocol/signature contract
// is covered by release_trust's signed GitHub attestation fixtures.
pub(super) fn attestation(
    name: &str,
    digest: &str,
    identity: &ReleaseIdentity,
) -> Option<Result<(), String>> {
    RELEASE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let release = slot.as_mut()?;
        assert_eq!(identity, &release.identity);
        let expected = if name == "runtime-manifest.json" {
            sha256_bytes(&release.manifest)
        } else {
            assert_eq!(name, release.asset_name);
            release.asset_sha256.clone()
        };
        assert_eq!(digest, expected);
        release.attestations.push(name.to_owned());
        Some(Ok(()))
    })
}

struct Scenario {
    root: PathBuf,
    previous_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
    bytes: Vec<u8>,
}

/// Contract identity and state schema of a fixture release plus the identity the
/// installed runtime reports. The default shape is the adjacent forward
/// migration (local epoch 5 / schema 16 → target epoch 6).
struct FixtureShape {
    local: ContractIdentity,
    manifest_contract: ContractIdentity,
    manifest_state_schema: i64,
    contract_migration: bool,
}

impl FixtureShape {
    fn forward_migration() -> Self {
        let local = crate::contract::previous_identity().unwrap();
        let target = crate::contract::identity().unwrap();
        assert_eq!(local.epoch, 5);
        assert_eq!(target.epoch, 6);
        Self {
            local,
            manifest_contract: target,
            manifest_state_schema: SCHEMA_VERSION,
            contract_migration: true,
        }
    }

    fn older_stable() -> Self {
        let local = crate::contract::identity().unwrap();
        let stable = crate::contract::previous_identity().unwrap();
        assert_eq!(local.epoch, 6);
        assert_eq!(stable.epoch, 5);
        Self {
            local,
            manifest_contract: stable,
            manifest_state_schema: SCHEMA_VERSION - 1,
            contract_migration: false,
        }
    }
}

impl Scenario {
    fn new(edit: impl FnOnce(&mut Value), bad_probe: bool) -> Self {
        Self::with_version("9.9.9", edit, bad_probe)
    }

    /// Same real updater path with a caller-chosen release version, so a
    /// release older than the installed runtime (the scheduled-downgrade case)
    /// can be represented with a consistent tag, identity and asset URL.
    fn with_version(version: &str, edit: impl FnOnce(&mut Value), bad_probe: bool) -> Self {
        Self::with_shape(version, FixtureShape::forward_migration(), edit, bad_probe)
    }

    /// Real Stable shape (#829): the installed runtime is epoch 5 / schema 16
    /// while the discovered release is epoch 4 / schema 15, exactly like a
    /// v1.1.0 rc install seeing Stable v1.0.5.
    fn older_stable(version: &str, edit: impl FnOnce(&mut Value), bad_probe: bool) -> Self {
        Self::with_shape(version, FixtureShape::older_stable(), edit, bad_probe)
    }

    fn with_shape(
        version: &str,
        shape: FixtureShape,
        edit: impl FnOnce(&mut Value),
        bad_probe: bool,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tag = format!("v{version}");
        let root = env::temp_dir().join(format!(
            "herdr-auto-{}-{}-{}",
            std::process::id(),
            now_ms_i64(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&root).unwrap();
        let local = shape.local;
        let target = shape.manifest_contract;
        let manifest_state_schema = shape.manifest_state_schema;
        let reported_hash = if bad_probe { &local.hash } else { &target.hash };
        let bytes = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = version ]; then\n\
             printf '%s\\n' 'herdr-mcp {version}' 'contract epoch {} / {} tools' \
             'state schema {SCHEMA_VERSION}' 'contract hash {reported_hash}'\n\
             else\n\
             printf '%s\\n' \"$@\" > \"$HERDR_MCP_CONFIG_DIR/worker-argv\"\n\
             fi\n",
            target.epoch, target.tool_count,
        )
        .into_bytes();
        let name = format!("herdr-mcp-{version}-{}", current_target().unwrap());
        let mut manifest = json!({
            "schema_version": release_trust::MANIFEST_SCHEMA_VERSION,
            "product": "herdr-mcp",
            "state_schema": manifest_state_schema,
            "version": version,
            "tag": tag,
            "release_identity": {
                "tag": tag, "source_commit": "b".repeat(40),
                "source_ref": format!("refs/tags/{tag}"),
            },
            "repository_identity": {
                "repository": release_trust::RELEASE_REPOSITORY,
                "repository_id": release_trust::RELEASE_REPOSITORY_ID,
            },
            "provenance": {
                "predicate_type": release_trust::SLSA_PROVENANCE_V1,
                "attestation": release_trust::GITHUB_ARTIFACT_ATTESTATION,
                "bundle_media_type": release_trust::SIGSTORE_BUNDLE_V03,
                "workflow": release_trust::RELEASE_WORKFLOW,
                "workflow_name": release_trust::RELEASE_WORKFLOW_NAME,
                "issuer": release_trust::RELEASE_ISSUER,
                "runner_environment": release_trust::RELEASE_RUNNER_ENVIRONMENT,
            },
            "contract": {"epoch": target.epoch, "hash": target.hash, "tool_count": target.tool_count},
            "assets": [{
                "target": current_target().unwrap(), "name": name,
                "size": bytes.len(), "sha256": sha256_bytes(&bytes),
                "url": format!("https://github.com/whshang/herdr-mcp/releases/download/{tag}/{name}"),
            }],
        });
        if shape.contract_migration {
            manifest["contract_migration"] = json!({
                "from": {"epoch": local.epoch, "hash": local.hash, "tool_count": local.tool_count},
                "state_schema_from": SCHEMA_VERSION,
            });
        }
        edit(&mut manifest);
        RELEASE.with(|slot| {
            *slot.borrow_mut() = Some(ReleaseFixture {
                identity: release_trust::parse_manifest_identity(&manifest, &tag).unwrap(),
                manifest: serde_json::to_vec(&manifest).unwrap(),
                local,
                asset_url: Url::parse("http://127.0.0.1:1/unused").unwrap(),
                asset_name: name,
                asset_sha256: sha256_bytes(&bytes),
                attestations: Vec::new(),
            });
        });
        let manifest_url = format!(
            "https://github.com/whshang/herdr-mcp/releases/download/{tag}/runtime-manifest.json"
        );
        let values = [
            ("HERDR_MCP_CONFIG_DIR", Some(root.as_os_str())),
            ("HERDR_MCP_INSTANCE", None),
            (
                "HERDR_MCP_UPDATE_MANIFEST_URL",
                Some(std::ffi::OsStr::new(manifest_url.as_str())),
            ),
        ];
        let previous_env = values
            .into_iter()
            .map(|(name, value)| {
                let previous = env::var_os(name);
                unsafe {
                    match value {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
                (name, previous)
            })
            .collect();
        fs::write(
            root.join("config.json"),
            br#"{"update":{"check":true,"channel":"stable"}}"#,
        )
        .unwrap();
        Self {
            root,
            previous_env,
            bytes,
        }
    }

    fn run_auto(&self) -> Result<ExitCode, String> {
        // A real local HTTP response exercises declared size and digest checks.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        RELEASE.with(|slot| {
            slot.borrow_mut().as_mut().unwrap().asset_url = Url::parse(&format!(
                "http://{}/candidate",
                listener.local_addr().unwrap()
            ))
            .unwrap();
        });
        let bytes = self.bytes.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 8192];
            if stream.read(&mut request).unwrap() == 0 {
                return;
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let result = auto();
        // Wake the fixture server even if admission fails before downloading.
        let _ = std::net::TcpStream::connect(address);
        server.join().unwrap();
        result
    }

    fn queued_job(&self) -> UpdateJobRecord {
        UpdateStore::open(&RuntimePaths::discover().unwrap())
            .unwrap()
            .active_update_job()
            .unwrap()
            .unwrap()
    }

    fn wait_worker(&self, job: &UpdateJobRecord) {
        let pid = job.worker_pid.unwrap() as libc::pid_t;
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(status, 0);
        assert_eq!(
            fs::read_to_string(self.root.join("worker-argv")).unwrap(),
            format!("update\nworker\n--job\n{}\n", job.job_id),
        );
    }
}

impl Drop for Scenario {
    fn drop(&mut self) {
        RELEASE.with(|slot| *slot.borrow_mut() = None);
        for (name, value) in &self.previous_env {
            unsafe {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn auto_adjacent_stable_release_queues_only_an_attested_verified_candidate() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::new(|_| {}, false);
    assert_eq!(scenario.run_auto().unwrap(), ExitCode::SUCCESS);
    let job = scenario.queued_job();
    assert_eq!(job.state, "queued");
    assert_eq!(job.version, "9.9.9");
    verify_staged_file(Path::new(&job.binary_path), &job.sha256).unwrap();
    scenario.wait_worker(&job);
    RELEASE.with(|slot| {
        assert_eq!(
            slot.borrow().as_ref().unwrap().attestations,
            ["runtime-manifest.json", &job.asset_name]
        );
    });
    drop(scenario);

    let bad_probe = Scenario::new(|_| {}, true);
    assert!(bad_probe.run_auto().unwrap_err().contains("identity"));
    assert!(
        UpdateStore::open(&RuntimePaths::discover().unwrap())
            .unwrap()
            .active_update_job()
            .unwrap()
            .is_none()
    );
    assert!(!bad_probe.root.join("worker-argv").exists());
}

#[test]
fn auto_refuses_skipped_epoch_missing_declaration_and_predecessor_mismatch_without_jobs() {
    let _guard = crate::test_env::lock();
    for case in ["skip", "missing", "from"] {
        let scenario = Scenario::new(
            |manifest| match case {
                "skip" => manifest["contract"]["epoch"] = json!(7),
                "missing" => {
                    manifest
                        .as_object_mut()
                        .unwrap()
                        .remove("contract_migration");
                }
                "from" => {
                    manifest["contract_migration"]["from"]["hash"] =
                        json!(format!("sha256:{}", "d".repeat(64)))
                }
                _ => unreachable!(),
            },
            false,
        );
        let error = auto().unwrap_err();
        assert!(error.contains("local epoch 5"), "{case}: {error}");
        assert!(!scenario.root.join("update").exists());
        assert!(!scenario.root.join("worker-argv").exists());
        let paths = RuntimePaths::discover().unwrap();
        let store = UpdateStore::open(&paths).unwrap();
        assert!(store.active_update_job().unwrap().is_none());
        assert!(store.latest_update_job().unwrap().is_none());
    }
}

#[test]
fn auto_refuses_state_schema_migration_and_points_to_explicit_update() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::new(
        |manifest| {
            manifest["state_schema"] = json!(SCHEMA_VERSION + 1);
            manifest["state_schema_migration"] = json!({
                "from": SCHEMA_VERSION,
                "to": SCHEMA_VERSION + 1,
                "reversible": false,
            });
        },
        false,
    );
    let error = auto().unwrap_err();
    assert!(
        error.contains("scheduled/automatic updates refuse state-schema migrations"),
        "{error}"
    );
    assert!(error.contains("herdr-mcp update apply"), "{error}");
    assert!(!scenario.root.join("update").exists());
}

#[test]
fn auto_cross_epoch_install_preserves_epoch_four_generation_for_single_use_rollback() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::new(|_| {}, false);
    let mut state = StateStore::open_in_dir(&scenario.root, "state").unwrap();
    let previous_bytes = b"epoch-four-installed-generation";
    let previous_sha = sha256_bytes(previous_bytes);
    let previous_id = format!("rust-{}", &previous_sha[..16]);
    let previous_dir = scenario.root.join("runtime/generations").join(&previous_id);
    fs::create_dir_all(&previous_dir).unwrap();
    let previous_binary = previous_dir.join("herdr-mcp");
    fs::write(&previous_binary, previous_bytes).unwrap();
    state
        .stage_runtime_generation(
            &previous_id,
            previous_binary.to_str().unwrap(),
            &previous_sha,
            "service-install",
            10,
        )
        .unwrap();
    state.activate_runtime_generation(&previous_id, 11).unwrap();
    assert_eq!(scenario.run_auto().unwrap(), ExitCode::SUCCESS);
    let job = scenario.queued_job();
    scenario.wait_worker(&job);

    // Platform-service boundary: use the same durable transaction as install
    // and rollback, without launchd/systemd or installed-runtime mutations.
    let target_id = format!("rust-{}", &job.sha256[..16]);
    let target_dir = scenario.root.join("runtime/generations").join(&target_id);
    fs::create_dir_all(&target_dir).unwrap();
    let target_binary = target_dir.join("herdr-mcp");
    fs::copy(&job.binary_path, &target_binary).unwrap();
    verify_staged_file(&target_binary, &job.sha256).unwrap();
    state
        .stage_runtime_generation(
            &target_id,
            target_binary.to_str().unwrap(),
            &job.sha256,
            "service-install",
            20,
        )
        .unwrap();
    state
        .prepare_service_rollback(&ServiceRollbackRecord {
            rollback_id: "rb-auto-cross-epoch".to_owned(),
            source_kind: "rust".to_owned(),
            activated_generation_id: target_id.clone(),
            server_plist_backup: Some(
                scenario
                    .root
                    .join("server-backup.plist")
                    .to_string_lossy()
                    .into_owned(),
            ),
            watchdog_plist_backup: None,
            previous_current_target: Some(format!("generations/{previous_id}")),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at: 21,
            state: "prepared".to_owned(),
        })
        .unwrap();
    state
        .activate_runtime_generation_with_rollback(&target_id, Some("rb-auto-cross-epoch"), 22)
        .unwrap();
    let updates = UpdateStore::open(&RuntimePaths::discover().unwrap()).unwrap();
    updates
        .update_update_job(
            &job.job_id,
            "succeeded",
            Some("service install committed and health gate passed"),
            None,
            23,
        )
        .unwrap();
    assert_eq!(
        updates.latest_update_job().unwrap().unwrap().state,
        "succeeded"
    );
    drop(state);
    let mut state = StateStore::open_in_dir(&scenario.root, "state").unwrap();
    let rollback = state.latest_ready_service_rollback().unwrap().unwrap();
    assert_eq!(
        rollback.previous_current_target,
        Some(format!("generations/{previous_id}"))
    );
    assert_eq!(rollback.activated_generation_id, target_id);
    assert_eq!(
        state
            .active_runtime_generation()
            .unwrap()
            .unwrap()
            .generation_id,
        target_id
    );
    let claimed = state.begin_latest_service_rollback().unwrap().unwrap();
    state
        .complete_service_rollback(&claimed.rollback_id, &target_id, Some(&previous_id), 30)
        .unwrap();
    assert_eq!(
        state
            .active_runtime_generation()
            .unwrap()
            .unwrap()
            .generation_id,
        previous_id
    );
    assert_eq!(fs::read(previous_binary).unwrap(), previous_bytes);
    assert!(state.latest_ready_service_rollback().unwrap().is_none());
}

/// Scheduled path: a Stable release behind the installed runtime (the rc
/// install case in #824) is a successful no-op, never a refused downgrade.
#[test]
fn auto_skips_stable_release_older_than_installed_runtime() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::with_version("1.0.5", |_| {}, false);
    assert!(
        current_version().unwrap() > Version::parse("1.0.5").unwrap(),
        "the installable fixture release must be older than this runtime"
    );

    assert_eq!(scenario.run_auto().unwrap(), ExitCode::SUCCESS);

    // No mutation: no staged candidate, no durable job, no detached worker.
    assert!(!scenario.root.join("update").exists());
    assert!(!scenario.root.join("worker-argv").exists());
    let paths = RuntimePaths::discover().unwrap();
    let store = UpdateStore::open(&paths).unwrap();
    assert!(store.active_update_job().unwrap().is_none());
    assert!(store.latest_update_job().unwrap().is_none());
}

/// The scheduled branch prints exactly this record (exit 0, no downgrade).
#[test]
fn scheduled_downgrade_records_a_skip_with_stable_older_than_current() {
    let current = Version::parse("1.1.0-rc.10").unwrap();
    let release = Version::parse("1.0.5").unwrap();
    let record = auto_downgrade_skip_record(UpdateChannel::Stable, &current, &release, "v1.0.5");
    assert_eq!(record["ok"], json!(true));
    assert_eq!(record["code"], "auto_update_skipped");
    assert_eq!(record["reason"], "stable_older_than_current");
    assert_eq!(record["network_checked"], json!(true));
    assert_eq!(record["update_queued"], json!(false));
    assert_eq!(record["update_channel"], "stable");
    assert_eq!(record["current_version"], "1.1.0-rc.10");
    assert_eq!(record["release_version"], "1.0.5");
    assert_eq!(record["tag"], "v1.0.5");
}

/// Manual `update apply` keeps refusing the downgrade with an error.
#[test]
fn manual_apply_still_refuses_downgrade_to_older_stable_release() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::with_version("1.0.5", |_| {}, false);

    let error = apply_inner(None, false, None, false, false, false).unwrap_err();
    assert!(error.contains("refusing downgrade"), "{error}");
    assert!(error.contains("1.0.5"), "{error}");
    assert!(!scenario.root.join("update").exists());
    assert!(!scenario.root.join("worker-argv").exists());
}

/// #829: the real Stable v1.0.5 identity (epoch 4 / schema 15) against an
/// installed epoch 5 / schema 16 runtime must be a scheduled no-op, not the
/// contract-identity failure that used to escape before the older-Stable skip.
#[test]
fn auto_skips_older_stable_contract_identity_before_admission() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::older_stable("1.0.5", |_| {}, false);

    assert_eq!(scenario.run_auto().unwrap(), ExitCode::SUCCESS);

    // No mutation: no staged candidate, no durable job, no detached worker.
    assert!(!scenario.root.join("update").exists());
    assert!(!scenario.root.join("worker-argv").exists());
    let paths = RuntimePaths::discover().unwrap();
    let store = UpdateStore::open(&paths).unwrap();
    assert!(store.active_update_job().unwrap().is_none());
    assert!(store.latest_update_job().unwrap().is_none());
    // Nothing was installable, so no artifact attestation was consulted.
    RELEASE.with(|slot| {
        assert!(
            slot.borrow().as_ref().unwrap().attestations.is_empty(),
            "an uninstallable older release must not verify artifacts"
        );
    });
}

/// The scheduled older-identity skip says exactly what happened, and never
/// claims a verified artifact it did not download.
#[test]
fn scheduled_older_identity_skip_record_is_a_no_op_without_provenance() {
    let current = Version::parse("1.1.0-rc.11").unwrap();
    let older = OlderRelease {
        version: Version::parse("1.0.5").unwrap(),
        tag: "v1.0.5".to_owned(),
        detail: "older_contract_epoch_and_state_schema",
        contract_epoch: 4,
        state_schema: 15,
    };
    let record = auto_older_release_skip_record(UpdateChannel::Stable, &current, &older);
    assert_eq!(record["ok"], json!(true));
    assert_eq!(record["code"], "auto_update_skipped");
    assert_eq!(record["reason"], "stable_older_than_current");
    assert_eq!(
        record["reason_detail"],
        "older_contract_epoch_and_state_schema"
    );
    assert_eq!(record["release_contract_epoch"], json!(4));
    assert_eq!(record["release_state_schema"], json!(15));
    assert_eq!(record["provenance_verified"], json!(false));
    assert_eq!(record["network_checked"], json!(true));
    assert_eq!(record["update_queued"], json!(false));
    assert_eq!(record["update_channel"], "stable");
    assert_eq!(record["current_version"], "1.1.0-rc.11");
    assert_eq!(record["release_version"], "1.0.5");
    assert_eq!(record["tag"], "v1.0.5");
}

/// A forward mismatch is never masked by the older-release skip (#829): a
/// target this build cannot admit still fails closed in the scheduled path.
#[test]
fn auto_still_fails_closed_on_forward_contract_mismatch() {
    let _guard = crate::test_env::lock();
    let current = crate::contract::identity().unwrap();
    for case in ["epoch", "schema"] {
        let scenario = Scenario::older_stable(
            "9.9.9",
            |manifest| match case {
                "epoch" => {
                    manifest["contract"]["epoch"] = json!(current.epoch + 1);
                    manifest["contract"]["hash"] = json!(current.hash);
                    manifest["contract"]["tool_count"] = json!(current.tool_count);
                    manifest["state_schema"] = json!(SCHEMA_VERSION);
                }
                "schema" => {
                    manifest["contract"]["epoch"] = json!(current.epoch);
                    manifest["contract"]["hash"] = json!(current.hash);
                    manifest["contract"]["tool_count"] = json!(current.tool_count);
                    manifest["state_schema"] = json!(SCHEMA_VERSION + 2);
                }
                _ => unreachable!(),
            },
            false,
        );
        let error = auto().unwrap_err();
        assert!(
            error.contains("contract identity mismatch"),
            "{case}: {error}"
        );
        assert!(!scenario.root.join("update").exists());
        assert!(!scenario.root.join("worker-argv").exists());
        let paths = RuntimePaths::discover().unwrap();
        let store = UpdateStore::open(&paths).unwrap();
        assert!(store.active_update_job().unwrap().is_none());
        assert!(store.latest_update_job().unwrap().is_none());
    }
}

/// Manual `update apply` / `update check` keep the contract-identity downgrade
/// refusal: the #829 skip exists only on the scheduled path.
#[test]
fn manual_apply_and_check_still_refuse_older_stable_contract_identity() {
    let _guard = crate::test_env::lock();
    let scenario = Scenario::older_stable("1.0.5", |_| {}, false);

    let apply_error = apply_inner(None, false, None, false, false, false).unwrap_err();
    assert!(
        apply_error.contains("contract identity mismatch"),
        "{apply_error}"
    );
    assert!(apply_error.contains("refusing downgrade"), "{apply_error}");

    let check_error = check(None).unwrap_err();
    assert!(
        check_error.contains("could not determine whether an update is available"),
        "{check_error}"
    );
    assert!(check_error.contains("refusing downgrade"), "{check_error}");

    assert!(!scenario.root.join("update").exists());
    assert!(!scenario.root.join("worker-argv").exists());
}
