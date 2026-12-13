//! Owner-present FDA verification before replacing a split or bare host.
use super::*;
use std::io::IsTerminal;

const FILE: &str = "first-app-grant.json";
use crate::tcc_auth::FIRST_APP_GRANT_REQUIRED as REQUIRED;

#[derive(Serialize, Deserialize)]
struct FirstGrant {
    source: String,
    tx: String,
    manifest: String,
    payload_sha256: String,
    version: String,
    requirement: String,
    verified: bool,
}

impl FirstGrant {
    fn bundle(&self, applications: &Path) -> PathBuf {
        applications.join(format!("Herdr MCP Staging {}.app", self.tx))
    }

    fn save(&self, config: &Path) -> Result<(), String> {
        atomic_write_fsynced(
            &config.join(FILE),
            &serde_json::to_vec(self).map_err(|e| e.to_string())?,
            0o600,
        )
    }
}

fn load(config: &Path) -> Result<Option<FirstGrant>, String> {
    let Some(bytes) = read_optional_bounded(&config.join(FILE), MAX_APP_JSON_BYTES)? else {
        return Ok(None);
    };
    let record: FirstGrant = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if !valid_app_tx_id(&record.tx)
        || !crate::single_host::is_valid_managed_generation(&record.source)
    {
        return Err("invalid first App grant record".into());
    }
    Ok(Some(record))
}

pub(crate) struct FirstAppStatus {
    pub(crate) bundle: PathBuf,
    pub(crate) verified: bool,
}

pub(in crate::service_manager::macos) fn has_pending_first_app_record(
    config: &Path,
) -> Result<bool, String> {
    let Some(record) = load(config)? else {
        return Ok(false);
    };
    let target = fs::read_link(config.join("runtime/current")).map_err(|e| e.to_string())?;
    Ok(generation_id_from_target(&target) == Some(&record.source))
}

pub(crate) fn pending_first_app_bundle(
    config: &Path,
    home: &Path,
) -> Result<Option<FirstAppStatus>, String> {
    let Some(record) = load(config)? else {
        return Ok(
            crate::updater::is_confirmed_bridge_generation(config)?.then(|| FirstAppStatus {
                bundle: crate::tcc_auth::managed_host_bundle_path(home),
                verified: false,
            }),
        );
    };
    let target = fs::read_link(config.join("runtime/current")).map_err(|e| e.to_string())?;
    Ok(
        (generation_id_from_target(&target) == Some(&record.source)).then(|| FirstAppStatus {
            bundle: record.bundle(&home.join("Applications")),
            verified: record.verified,
        }),
    )
}

fn verify_grant(
    paths: &ServicePaths,
    record: &FirstGrant,
    ops: &dyn AppTransactionOps,
) -> Result<(), String> {
    let identity = ops.expected_identity(&paths.config_dir)?;
    if identity.designated_requirement != record.requirement {
        return Err("staged App signer changed".into());
    }
    let verified = ops.verify_bundle(
        &record.bundle(&paths.applications_dir),
        &identity,
        Some(&record.manifest),
        None,
    )?;
    if !ops.first_app_fda(&verified.executable_path) {
        return Err(REQUIRED.into());
    }
    Ok(())
}

// Signing the same payload again can change its signed bytes. Resume using the
// exact bundle selected in System Settings, after checking the requested inputs.
pub(super) fn reuse(
    paths: &ServicePaths,
    destination: &Path,
    payload: &str,
    version: &str,
    identity: &SignedIdentity,
    ops: &dyn AppTransactionOps,
) -> Result<Option<VerifiedAppBundle>, String> {
    let Some(record) = load(&paths.config_dir)? else {
        return Ok(None);
    };
    if record.requirement != identity.designated_requirement {
        return Err("local signing identity does not match pending first App grant record".into());
    }
    if record.payload_sha256 != payload
        || record.version != version
        || current_target(paths)?
            .as_deref()
            .and_then(generation_id_from_target)
            != Some(&record.source)
    {
        return Ok(None);
    }
    fs::remove_dir_all(destination).map_err(|e| e.to_string())?;
    copy_app_bundle_dir(&record.bundle(&paths.applications_dir), destination)?;
    ops.verify_bundle(destination, identity, Some(&record.manifest), None)
        .map(Some)
}

pub(in crate::service_manager::macos) fn require(
    paths: &ServicePaths,
    source: &str,
    staged: &StagedHostAppUpdate,
    ops: &dyn AppTransactionOps,
) -> Result<(), String> {
    if let Some(mut record) = load(&paths.config_dir)? {
        if record.requirement != staged.verified.identity.designated_requirement {
            return Err(
                "staged App signer does not match pending first App grant record; refusing to discard staged candidate"
                    .into(),
            );
        }
        if record.source == source && record.manifest == staged.verified.manifest_sha256 {
            if !record.verified {
                return Err(REQUIRED.into());
            }
            if let Err(error) = verify_grant(paths, &record, ops) {
                record.verified = false;
                record.save(&paths.config_dir)?;
                return Err(error);
            }
            discard(paths, &record)?;
            return Ok(());
        }
        discard(paths, &record)?;
    }
    prepare(paths, source, staged)?;
    Err(REQUIRED.into())
}

fn prepare(paths: &ServicePaths, source: &str, staged: &StagedHostAppUpdate) -> Result<(), String> {
    let record = FirstGrant {
        source: source.into(),
        version: staged.version.clone(),
        payload_sha256: staged.payload_sha256.clone(),
        tx: staged.tx_id.clone(),
        manifest: staged.verified.manifest_sha256.clone(),
        requirement: staged.verified.identity.designated_requirement.clone(),
        verified: false,
    };
    let bundle = record.bundle(&paths.applications_dir);
    copy_app_bundle_dir(&staged.staging_bundle_path, &bundle)?;
    if let Err(error) = record.save(&paths.config_dir) {
        let _ = fs::remove_dir_all(bundle);
        return Err(error);
    }
    Ok(())
}

fn discard(paths: &ServicePaths, record: &FirstGrant) -> Result<(), String> {
    let bundle = record.bundle(&paths.applications_dir);
    if bundle.exists() {
        if bundle_manifest_sha256(&bundle)? != record.manifest {
            return Err("staged authorization bundle changed; inspect before retry".into());
        }
        fs::remove_dir_all(bundle).map_err(|e| e.to_string())?;
    }
    remove_regular_file(&paths.config_dir.join(FILE))
}

pub(crate) fn should_pause_auto_update_for_pending_first_app(
    config: &Path,
    candidate_payload_sha256: &str,
    candidate_version: &str,
) -> Result<bool, String> {
    let Some(record) = load(config)? else {
        return crate::updater::is_confirmed_bridge_generation(config);
    };
    let target = fs::read_link(config.join("runtime/current")).map_err(|e| e.to_string())?;
    if generation_id_from_target(&target) != Some(&record.source) {
        return Ok(false);
    }
    Ok(!record.verified
        || !record
            .payload_sha256
            .eq_ignore_ascii_case(candidate_payload_sha256)
        || record.version != candidate_version)
}

pub(in crate::service_manager::macos) fn require_local_interactive_owner_with(
    console_uid: Result<u32, String>,
    effective_uid: u32,
    stdin_is_terminal: bool,
    ssh_connection: bool,
    permissions_dry_run: bool,
    managed_exec: bool,
) -> Result<(), String> {
    let console_uid = console_uid?;
    if console_uid != effective_uid
        || !stdin_is_terminal
        || ssh_connection
        || permissions_dry_run
        || managed_exec
    {
        return Err(REQUIRED.into());
    }
    Ok(())
}

pub(in crate::service_manager::macos) fn require_local_interactive_owner() -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let console_uid = fs::metadata("/dev/console")
        .map(|meta| meta.uid())
        .map_err(|e| e.to_string());
    require_local_interactive_owner_with(
        console_uid,
        unsafe { libc::geteuid() },
        std::io::stdin().is_terminal(),
        env::var_os("SSH_CONNECTION").is_some(),
        env::var_os("HERDR_MCP_PERMISSIONS_DRY_RUN").is_some(),
        env::var_os("HERDR_MCP_EXEC_ID").is_some(),
    )
}

fn path_exists_or_fail_closed(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect {label} {}: {error}",
            path.display()
        )),
    }
}

fn find_existing_app_identity_artifact(paths: &ServicePaths) -> Result<Option<String>, String> {
    if path_exists_or_fail_closed(&paths.config_dir.join(FILE), "first App grant record")? {
        return Ok(Some(
            "pending first-App grant record (first-app-grant.json)".into(),
        ));
    }
    if path_exists_or_fail_closed(&app_layout_marker_path(paths), "app layout marker")? {
        return Ok(Some("recorded App layout marker (app-layout.json)".into()));
    }
    if path_exists_or_fail_closed(&paths.stable_app_bundle, "Herdr MCP.app bundle")? {
        return Ok(Some("existing Herdr MCP.app bundle".into()));
    }

    match fs::symlink_metadata(&paths.applications_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!(
                "applications directory {} must be a real non-symlink directory",
                paths.applications_dir.display()
            ));
        }
        Ok(_) => {
            for entry in fs::read_dir(&paths.applications_dir).map_err(|e| {
                format!(
                    "cannot inspect applications directory {}: {e}",
                    paths.applications_dir.display()
                )
            })? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("Herdr MCP Staging ") || name.starts_with(".Herdr MCP.app.") {
                    return Ok(Some(format!("staged App candidate ({name})")));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect applications directory {}: {error}",
                paths.applications_dir.display()
            ));
        }
    }

    match fs::symlink_metadata(&paths.generations_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!(
                "runtime generations root {} must be a real non-symlink directory",
                paths.generations_dir.display()
            ));
        }
        Ok(_) => {
            for entry in fs::read_dir(&paths.generations_dir).map_err(|e| {
                format!(
                    "cannot inspect runtime generations root {}: {e}",
                    paths.generations_dir.display()
                )
            })? {
                let entry = entry.map_err(|e| e.to_string())?;
                let entry_path = entry.path();
                let entry_meta = fs::symlink_metadata(&entry_path).map_err(|e| e.to_string())?;
                if entry_meta.is_dir()
                    && path_exists_or_fail_closed(
                        &entry_path.join(APP_BUNDLE_META_FILE),
                        APP_BUNDLE_META_FILE,
                    )?
                {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    return Ok(Some(format!(
                        "recorded App generation metadata ({name}/{APP_BUNDLE_META_FILE})"
                    )));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect runtime generations root {}: {error}",
                paths.generations_dir.display()
            ));
        }
    }

    let tx_dir = app_transactions_dir(paths);
    match fs::symlink_metadata(&tx_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!(
                "app transactions directory {} must be a real non-symlink directory",
                tx_dir.display()
            ));
        }
        Ok(_) => {
            if let Some(entry) = fs::read_dir(&tx_dir)
                .map_err(|e| {
                    format!(
                        "cannot inspect app transactions directory {}: {e}",
                        tx_dir.display()
                    )
                })?
                .next()
            {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                return Ok(Some(format!("prior App transaction record ({name})")));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect app transactions directory {}: {error}",
                tx_dir.display()
            ));
        }
    }

    let resume = crate::migration_journal::inspect_resume_state(&paths.config_dir);
    if resume
        .journal
        .as_ref()
        .is_some_and(|persisted| persisted.app_bundle.is_some())
    {
        return Ok(Some(
            "migration journal with prior App signing metadata".into(),
        ));
    }

    Ok(None)
}

pub(in crate::service_manager::macos) fn ensure_local_signing_identity_with(
    paths: &ServicePaths,
    default_slot_error: &str,
    load_config: impl FnOnce(&Path) -> Result<Option<(PathBuf, SignedIdentity)>, String>,
    create_new: impl FnOnce(&Path, &Path) -> Result<SignedIdentity, String>,
    ensure_trusted: impl FnOnce(&Path, &SignedIdentity) -> Result<(), String>,
) -> Result<(PathBuf, SignedIdentity), String> {
    let (keychain, identity) = match load_config(&paths.config_dir)? {
        Some((keychain, identity)) => {
            if let Some(record) = load(&paths.config_dir)?
                && record.requirement != identity.designated_requirement
            {
                return Err(
                    "local signing identity does not match pending first-App grant record; refusing to replace identity or discard staged candidate"
                        .into(),
                );
            }
            if let Some(marker) = read_app_layout_marker(paths)?
                && (marker.designated_requirement != identity.designated_requirement
                    || !marker
                        .certificate_fingerprint
                        .eq_ignore_ascii_case(&identity.certificate_fingerprint))
            {
                return Err(
                    "local signing identity does not match recorded app-layout.json identity"
                        .into(),
                );
            }
            (keychain, identity)
        }
        None => {
            if let Some(artifact) = find_existing_app_identity_artifact(paths)? {
                return Err(format!(
                    "local signing identity is missing while {artifact} exists; refusing to create a new certificate or discard existing state"
                ));
            }
            if paths.instance.is_named() {
                return Err(default_slot_error.to_owned());
            }
            let keychain = paths.home.join("Library/Keychains/login.keychain-db");
            let identity = create_new(
                &keychain,
                &paths.config_dir.join("local-signing-identity.json"),
            )?;
            (keychain, identity)
        }
    };
    ensure_trusted(&keychain, &identity)?;
    Ok((keychain, identity))
}

fn ensure_trusted_local_signer(keychain: &Path, identity: &SignedIdentity) -> Result<(), String> {
    let signer = crate::local_signing_identity::macos::LocalSigner { keychain, identity };
    if signer.find_identity().is_err() {
        signer.trust_for_code_signing()?;
    }
    Ok(())
}

pub(in crate::service_manager::macos) fn ensure_local_signing_identity(
    paths: &ServicePaths,
) -> Result<(PathBuf, SignedIdentity), String> {
    require_local_interactive_owner()?;
    use crate::local_signing_identity::macos::{create_identity, load_local_signing_config};
    ensure_local_signing_identity_with(
        paths,
        "local signing identity bootstrap requires the default slot",
        load_local_signing_config,
        create_identity,
        ensure_trusted_local_signer,
    )
}

pub(crate) fn grant_first_app() -> Result<ExitCode, String> {
    require_local_interactive_owner()?;
    let paths = ServicePaths::discover()?;
    let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    if load(&paths.config_dir)?.is_none()
        && crate::updater::is_confirmed_bridge_generation(&paths.config_dir)?
    {
        use crate::local_signing_identity::macos::{create_identity, load_local_signing_config};
        ensure_local_signing_identity_with(
            &paths,
            "bridge signing bootstrap requires the default slot",
            load_local_signing_config,
            create_identity,
            ensure_trusted_local_signer,
        )?;
        let source = current_target(&paths)?.ok_or("missing active bridge generation")?;
        let generation = generation_id_from_target(&source).ok_or("invalid bridge generation")?;
        let staged = stage_app_bundle_update(
            &paths,
            &paths.current_binary,
            env!("CARGO_PKG_VERSION"),
            &RealAppTransactionOps,
        )?;
        let result = prepare(&paths, generation, &staged);
        staged.cleanup();
        result?;
    }
    let record = load(&paths.config_dir)?.ok_or("no first App grant is pending")?;
    if current_target(&paths)?
        .as_deref()
        .and_then(generation_id_from_target)
        != Some(&record.source)
    {
        return Err("first App grant source generation changed".into());
    }
    let bundle = record.bundle(&paths.applications_dir);
    let identity = RealAppTransactionOps.expected_identity(&paths.config_dir)?;
    RealAppTransactionOps.verify_bundle(&bundle, &identity, Some(&record.manifest), None)?;
    crate::tcc_auth::validate_launchservices_bundle_location(&bundle, &paths.home)?;
    println!(
        "Add {} to Full Disk Access and enable it. Waiting up to 120 seconds.",
        bundle.display()
    );
    crate::macos_permissions::open_full_disk_access_settings()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        match confirm(&paths, &RealAppTransactionOps) {
            Ok(()) => break,
            Err(error) if error == REQUIRED && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_secs(1))
            }
            Err(error) => return Err(error),
        }
    }
    println!("Staged App access verified. Retry the migration or update.");
    Ok(ExitCode::SUCCESS)
}

pub(super) fn confirm(paths: &ServicePaths, ops: &dyn AppTransactionOps) -> Result<(), String> {
    let mut record = load(&paths.config_dir)?.ok_or("missing staged App")?;
    verify_grant(paths, &record, ops)?;
    record.verified = true;
    record.save(&paths.config_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn require_local_interactive_owner_rejects_non_interactive_or_remote_callers() {
        assert!(
            require_local_interactive_owner_with(Ok(501), 501, true, false, false, false).is_ok()
        );
        assert_eq!(
            require_local_interactive_owner_with(Ok(502), 501, true, false, false, false)
                .unwrap_err(),
            REQUIRED
        );
        assert_eq!(
            require_local_interactive_owner_with(Ok(501), 501, false, false, false, false)
                .unwrap_err(),
            REQUIRED
        );
        assert_eq!(
            require_local_interactive_owner_with(Ok(501), 501, true, true, false, false)
                .unwrap_err(),
            REQUIRED
        );
        assert_eq!(
            require_local_interactive_owner_with(Ok(501), 501, true, false, true, false)
                .unwrap_err(),
            REQUIRED
        );
        assert_eq!(
            require_local_interactive_owner_with(Ok(501), 501, true, false, false, true)
                .unwrap_err(),
            REQUIRED
        );
        assert!(
            require_local_interactive_owner_with(
                Err("no console".to_owned()),
                501,
                true,
                false,
                false,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn should_pause_auto_update_respects_pending_and_matching_first_app_candidate() {
        let root =
            std::env::temp_dir().join(format!("herdr-first-grant-pause-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let config_dir = root.join("config");
        let runtime_dir = config_dir.join("runtime");
        fs::create_dir_all(runtime_dir.join("generations/rust-aaaa111122223333")).unwrap();
        symlink(
            "generations/rust-aaaa111122223333",
            runtime_dir.join("current"),
        )
        .unwrap();

        // Non-bridge bare host without pending candidate -> do not pause.
        assert!(
            !should_pause_auto_update_for_pending_first_app(&config_dir, "payload-a", "1.5.1")
                .unwrap()
        );

        // Unverified pending App candidate -> pause auto-update for any version/payload.
        let mut record = FirstGrant {
            source: "rust-aaaa111122223333".to_owned(),
            tx: "aptx-1700000000000-1234".to_owned(),
            manifest: "manifest-a".to_owned(),
            payload_sha256: "payload-a".to_owned(),
            version: "1.5.1".to_owned(),
            requirement: "identifier \"dev.herdr.mcp\"".to_owned(),
            verified: false,
        };
        record.save(&config_dir).unwrap();
        assert!(
            should_pause_auto_update_for_pending_first_app(&config_dir, "payload-a", "1.5.1")
                .unwrap()
        );
        assert!(
            should_pause_auto_update_for_pending_first_app(&config_dir, "payload-b", "1.5.2")
                .unwrap()
        );

        // Verified candidate pauses if incoming version or payload differs, proceeds if exact match.
        record.verified = true;
        record.save(&config_dir).unwrap();
        assert!(
            should_pause_auto_update_for_pending_first_app(&config_dir, "payload-b", "1.5.2")
                .unwrap()
        );
        assert!(
            !should_pause_auto_update_for_pending_first_app(&config_dir, "payload-a", "1.5.1")
                .unwrap()
        );

        // Record targeting a different source generation is stale -> do not pause.
        record.source = "rust-bbbb111122223333".to_owned();
        record.verified = false;
        record.save(&config_dir).unwrap();
        assert!(
            !should_pause_auto_update_for_pending_first_app(&config_dir, "payload-b", "1.5.2")
                .unwrap()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
