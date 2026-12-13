//! Stable, narrow macOS Keychain credential helper.
//!
//! The helper is a copied executable at a stable path, so rotating ad-hoc
//! runtime generations never become new Keychain clients. Secrets cross the
//! boundary only as bounded JSON on stdin/stdout, never in argv.

#[cfg(any(target_os = "macos", test))]
use crate::macos_keychain;
use serde_json::{Value, json};
#[cfg(any(target_os = "macos", test))]
use std::collections::BTreeMap;
use std::io::{Read, Write};
#[cfg(any(target_os = "macos", test))]
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "macos", test))]
use crate::config::Config;
#[cfg(any(target_os = "macos", test))]
use std::process::Command;
use std::process::ExitCode;
#[cfg(target_os = "macos")]
use std::process::Stdio;

pub const PROTOCOL_VERSION: u32 = 1;
#[cfg(any(target_os = "macos", test))]
pub const COMPAT_REVISION: u32 = 1;
pub const MAX_REQUEST_BYTES: usize = 16 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;
#[cfg(any(target_os = "macos", test))]
const METADATA_SCHEMA: u32 = 1;
#[cfg(any(target_os = "macos", test))]
const HELPER_NAME: &str = "herdr-mcp-credential-helper";

#[cfg(any(target_os = "macos", test))]
pub fn helper_path(config_dir: &Path) -> PathBuf {
    config_dir.join(HELPER_NAME)
}
#[cfg(any(target_os = "macos", test))]
pub fn metadata_path(config_dir: &Path) -> PathBuf {
    config_dir.join(format!("{HELPER_NAME}.json"))
}

#[cfg(target_os = "macos")]
fn candidate_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("HERDR_MCP_CREDENTIAL_HELPER_CANDIDATE") {
        let path = PathBuf::from(path);
        let m = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect helper candidate {}: {e}", path.display()))?;
        if m.file_type().is_symlink() || !m.is_file() {
            return Err(format!(
                "helper candidate {} is not a regular file",
                path.display()
            ));
        }
        return Ok(path);
    }
    std::env::current_exe().map_err(|e| format!("cannot resolve current executable: {e}"))
}

#[cfg(any(target_os = "macos", test))]
fn valid_regular(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", test))]
fn metadata_bytes() -> Vec<u8> {
    serde_json::to_vec(
        &json!({"schema_version": METADATA_SCHEMA, "compat_revision": COMPAT_REVISION}),
    )
    .expect("static metadata")
}

#[cfg(any(target_os = "macos", test))]
pub fn installed_revision(config_dir: &Path) -> Option<u32> {
    if !valid_regular(&helper_path(config_dir)) || !valid_regular(&metadata_path(config_dir)) {
        return None;
    }
    let bytes = std::fs::read(metadata_path(config_dir)).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    if v.get("schema_version")?.as_u64()? != METADATA_SCHEMA as u64 {
        return None;
    }
    u32::try_from(v.get("compat_revision")?.as_u64()?).ok()
}

#[cfg(target_os = "macos")]
pub fn preflight_in(config_dir: &Path, account: &str) -> Result<(), String> {
    if current_account().as_deref() != Some(account) {
        return Err(
            "macOS credential helper cannot authorize the resolved local account".to_owned(),
        );
    }
    let target = helper_path(config_dir);
    match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_file() {
                return Err(format!(
                    "credential helper {} must be a regular file and not a symlink",
                    target.display()
                ));
            }
            if installed_revision(config_dir) != Some(COMPAT_REVISION) {
                return Err(format!(
                    "credential helper {} has missing or invalid compatibility metadata",
                    target.display()
                ));
            }
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect credential helper {}: {error}",
                target.display()
            ));
        }
    }
    let source = candidate_path()?;
    let source_metadata = std::fs::symlink_metadata(&source).map_err(|e| {
        format!(
            "cannot inspect credential helper candidate {}: {e}",
            source.display()
        )
    })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return Err(format!(
            "credential helper candidate {} is not a regular file",
            source.display()
        ));
    }
    let meta_path = metadata_path(config_dir);
    match std::fs::symlink_metadata(&meta_path) {
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            return Err(format!(
                "credential helper metadata {} must be a regular file and not a symlink",
                meta_path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect credential helper metadata {}: {error}",
                meta_path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn preserve_or_install(config_dir: &Path) -> Result<(), String> {
    let source = candidate_path()?;
    preserve_or_install_from(config_dir, &source)
}

#[cfg(any(target_os = "macos", test))]
fn preserve_or_install_from(config_dir: &Path, source: &Path) -> Result<(), String> {
    let target = helper_path(config_dir);
    if let Ok(m) = std::fs::symlink_metadata(&target) {
        if m.file_type().is_symlink() || !m.is_file() {
            return Err(format!(
                "credential helper {} must be a regular file and not a symlink",
                target.display()
            ));
        }
        if installed_revision(config_dir) == Some(COMPAT_REVISION) {
            return Ok(());
        }
        return Err(format!(
            "credential helper {} has missing or invalid compatibility metadata",
            target.display()
        ));
    }
    let source_metadata = std::fs::symlink_metadata(source).map_err(|e| {
        format!(
            "cannot inspect credential helper candidate {}: {e}",
            source.display()
        )
    })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return Err(format!(
            "credential helper candidate {} is not a regular file",
            source.display()
        ));
    }
    let bytes = std::fs::read(source).map_err(|e| {
        format!(
            "cannot read credential helper candidate {}: {e}",
            source.display()
        )
    })?;
    std::fs::create_dir_all(config_dir)
        .map_err(|e| format!("cannot create {}: {e}", config_dir.display()))?;
    atomic_write(&target, &bytes, 0o700)?;
    if let Err(error) = atomic_write(&metadata_path(config_dir), &metadata_bytes(), 0o600) {
        let cleanup = std::fs::remove_file(&target).err();
        return Err(match cleanup {
            Some(cleanup) => format!(
                "credential helper metadata install failed: {error}; fresh helper cleanup also failed: {cleanup}"
            ),
            None => format!("credential helper metadata install failed: {error}"),
        });
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "credential helper path has no parent".to_owned())?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("helper");
    let temp = parent.join(format!(".{name}.tmp-{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(not(unix))]
    let _ = mode;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    let mut f = opts
        .open(&temp)
        .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("cannot install {}: {e}", path.display())
    })
}

pub fn run_once() -> ExitCode {
    let mut input = Vec::new();
    let stdin = std::io::stdin();
    if stdin
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut input)
        .is_err()
        || input.len() > MAX_REQUEST_BYTES
    {
        return write_response(
            &json!({"ok":false,"code":"request_invalid","message":"request exceeds limit"}),
        );
    }
    let response = match handle_request(&input) {
        Ok(v) => v,
        Err(e) => json!({"ok":false,"code":"request_invalid","message":e}),
    };
    write_response(&response)
}

fn write_response(value: &Value) -> ExitCode {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return ExitCode::from(3);
    };
    if bytes.len() > MAX_RESPONSE_BYTES {
        return ExitCode::from(3);
    }
    let mut out = std::io::stdout();
    if out.write_all(&bytes).and_then(|_| out.flush()).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    }
}

#[cfg(any(target_os = "macos", test))]
fn valid_label(value: &str, allow_empty: bool) -> bool {
    (allow_empty || !value.is_empty()) && value.len() <= 255 && !value.chars().any(char::is_control)
}

#[cfg(any(target_os = "macos", test))]
fn owned_service(value: &str) -> bool {
    valid_label(value, false)
        && (value == "herdr-edge-prod-link-secret"
            || value.starts_with("herdr-edge-link-")
            || value.starts_with("herdr-edge-"))
}

#[cfg(any(target_os = "macos", test))]
fn account_from_user_or_id(user: Option<&str>, id_output: Option<&[u8]>) -> Option<String> {
    if let Some(value) = user.filter(|value| valid_label(value, false)) {
        return Some(value.to_owned());
    }
    let value = std::str::from_utf8(id_output?).ok()?.trim();
    valid_label(value, false).then_some(value.to_owned())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn current_account() -> Option<String> {
    let user = std::env::var("USER").ok();
    if let Some(account) = account_from_user_or_id(user.as_deref(), None) {
        return Some(account);
    }
    let mut command = Command::new("/usr/bin/id");
    command.arg("-un");
    let output = crate::child_process::run_bounded_output(
        &mut command,
        std::time::Duration::from_secs(2),
        256,
    )
    .ok()??;
    output
        .status
        .success()
        .then(|| account_from_user_or_id(None, Some(&output.stdout)))
        .flatten()
}

pub fn handle_request(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err("request exceeds limit".to_owned());
    }
    let v: Value = serde_json::from_slice(bytes).map_err(|_| "invalid request JSON".to_owned())?;
    let o = v
        .as_object()
        .ok_or_else(|| "request must be an object".to_owned())?;
    let required = ["protocol", "version", "op", "service", "account"];
    if !required.iter().all(|k| o.contains_key(*k)) {
        return Err("request has invalid fields".to_owned());
    }
    if o.get("protocol").and_then(Value::as_str) != Some("herdr-keychain-helper")
        || o.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION as u64)
    {
        return Err("unsupported helper protocol".to_owned());
    }
    let op = o
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "operation is invalid".to_owned())?;
    let service = o
        .get("service")
        .and_then(Value::as_str)
        .ok_or_else(|| "service is invalid".to_owned())?;
    let account = o
        .get("account")
        .and_then(Value::as_str)
        .ok_or_else(|| "account is invalid".to_owned())?;
    let is_store = op == "store";
    let expected_fields = if is_store { 6 } else { 5 };
    if o.len() != expected_fields
        || (!is_store && o.contains_key("secret"))
        || (is_store && !o.contains_key("secret"))
    {
        return Err("request has invalid fields".to_owned());
    }
    #[cfg(any(target_os = "macos", test))]
    {
        if !owned_service(service) || current_account().as_deref() != Some(account) {
            return Err("credential request is not authorized".to_owned());
        }
        match op {
            "load" => macos_keychain::load_generic_secret(service, account)
                .map(|secret| json!({"ok":true,"secret":secret})),
            "store" => {
                let secret = o
                    .get("secret")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control)
                    })
                    .ok_or_else(|| "secret is invalid".to_owned())?;
                macos_keychain::store_generic_secret(service, account, secret)
                    .map(|_| json!({"ok":true}))
            }
            "delete" => {
                macos_keychain::delete_generic_secret(service, account).map(|_| json!({"ok":true}))
            }
            _ => Err("operation is not allowed".to_owned()),
        }
    }
    #[cfg(all(not(target_os = "macos"), not(test)))]
    {
        let _ = (op, service, account);
        Err("this credential helper is the macOS Keychain backend; Linux uses the private per-user credential store".to_owned())
    }
}

#[cfg(target_os = "macos")]
fn owned_production_link_environment(
    home: &Path,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let path = home.join("Library/LaunchAgents/dev.herdr-mcp.link-prod.plist");
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect production Link plist: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("production Link plist must be a regular file".to_owned());
    }
    let root = plist::Value::from_file(&path)
        .map_err(|_| "cannot read production Link plist".to_owned())?;
    owned_production_link_environment_from_plist(home, &root)
}

#[cfg(any(target_os = "macos", test))]
fn owned_production_link_environment_from_plist(
    home: &Path,
    root: &plist::Value,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let dict = root
        .as_dictionary()
        .ok_or_else(|| "production Link plist root is not a dictionary".to_owned())?;
    if dict.get("Label").and_then(plist::Value::as_string)
        != Some(crate::link::ownership::LINK_PROD_LABEL)
    {
        return Ok(None);
    }
    let program = dict
        .get("ProgramArguments")
        .and_then(plist::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(plist::Value::as_string)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if program.len() != 3
        || !crate::link::ownership::program_points_at_managed_runtime(&program, home)
        || program[1] != "link"
        || program[2] != "run"
    {
        return Ok(None);
    }
    let env = dict
        .get("EnvironmentVariables")
        .and_then(plist::Value::as_dictionary)
        .ok_or_else(|| "production Link plist has no environment".to_owned())?;
    let values = env
        .iter()
        .filter_map(|(key, value)| value.as_string().map(|v| (key.clone(), v.to_owned())))
        .collect::<BTreeMap<_, _>>();
    let workstation = values
        .get("HERDR_WORKSTATION_ID")
        .filter(|v| valid_label(v, false));
    let service = values
        .get("HERDR_LINK_KEYCHAIN_SERVICE")
        .filter(|v| owned_service(v));
    if workstation.is_some() && service.is_some() {
        Ok(Some(values))
    } else {
        Ok(None)
    }
}

#[cfg(any(target_os = "macos", test))]
fn prewarm_service(
    config: &Config,
    production_env: Option<&BTreeMap<String, String>>,
) -> Option<String> {
    if let Some(service) = production_env
        .and_then(|env| env.get("HERDR_LINK_KEYCHAIN_SERVICE"))
        .filter(|v| owned_service(v))
    {
        return Some(service.clone());
    }
    if config.edge_device_id.is_some() {
        return config
            .edge_link_keychain_service()
            .filter(|v| owned_service(v));
    }
    None
}

#[cfg(target_os = "macos")]
pub fn prewarm_existing_default(_config_dir: &Path) -> Result<(), String> {
    let paths = crate::paths::RuntimePaths::discover()?;
    if paths.instance.is_named() {
        return Ok(());
    }
    let config = crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is required to inspect production Link".to_owned())?;
    let production_env = owned_production_link_environment(&home)?;
    let Some(service) = prewarm_service(&config, production_env.as_ref()) else {
        return Ok(());
    };
    let account = current_account().ok_or_else(|| {
        "cannot determine current local account for credential helper prewarm".to_owned()
    })?;
    // Exactly one bounded load. Discard the returned secret immediately.
    let _ = load(&service, &account).map_err(|_| {
        "approve the stable Herdr credential helper in the one-time macOS Keychain prompt, then retry this command from an interactive Mac Terminal; this authorization is separate from Full Disk Access and is reused across runtime updates".to_owned()
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_capped<R: Read>(reader: &mut R, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "credential helper response read failed".to_owned())?;
    if bytes.len() > max {
        return Err("credential helper response exceeds limit".to_owned());
    }
    Ok(bytes)
}

#[cfg(target_os = "macos")]
fn call(
    op: &str,
    service: &str,
    account: &str,
    secret: Option<&str>,
) -> Result<Option<String>, String> {
    let config = crate::paths::RuntimePaths::discover()?.config_dir;
    call_in(&config, op, service, account, secret)
}

#[cfg(target_os = "macos")]
fn call_in(
    config: &Path,
    op: &str,
    service: &str,
    account: &str,
    secret: Option<&str>,
) -> Result<Option<String>, String> {
    preserve_or_install(config)?;
    let mut request = json!({"protocol":"herdr-keychain-helper","version":PROTOCOL_VERSION,"op":op,"service":service,"account":account});
    if let Some(secret) = secret {
        request["secret"] = json!(secret);
    }
    let helper = helper_path(config);
    let metadata = std::fs::symlink_metadata(&helper)
        .map_err(|e| format!("cannot inspect credential helper: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("credential helper is not a regular file".to_owned());
    }
    run_helper(&helper, &request)
}

/// SHA-256 of every shipped macOS build whose executable may legitimately stand
/// at the stable helper path.
///
/// The helper is installed by copying the running runtime executable, so an
/// installed helper is byte-identical to a shipped release executable. Starting
/// with v0.4.3 a release installs the helper once and then preserves it across
/// later upgrades (`COMPAT_REVISION` never changed), so a helper first installed
/// by an older release survives to the current version and must stay allowlisted
/// here for an unattended update to be able to read credentials.
///
/// The v0.4.3–v1.2.0 entries are the release assets recorded by this repository's
/// Sigstore attestations (subject `herdr-mcp-<version>-aarch64-apple-darwin` bound
/// to `refs/tags/<version>` and its commit); the newer entries keep their existing
/// release-manifest provenance.
///
/// v0.4.4–v0.4.7 are deliberately absent: their GitHub releases were deleted and
/// no verifiable full digest remains in the repository. A helper built by a
/// checkout or development build is absent as well: it is not a shipped helper
/// build and this mode must then refuse instead of spawning.
#[cfg(target_os = "macos")]
const SHIPPED_HELPER_SHA256: [&str; 19] = [
    // v0.4.3
    "9d973285cc08504027f112fac1dfab5ba102fbbc7343e965f8e5b4a306a0924e",
    // v0.4.8
    "c4674b730b8fd0fde25ffb2b30947673ffecfb012c90d6ab8372376b83de9777",
    // v0.4.9
    "5eefe0662768a22a9486a385dbe2a9002bc03d52ea8c1c6842c1fe998fd8f12a",
    // v1.0.0
    "5cafe48e50dac56408acc2b9d9535273d68b905609209321b936a36cae3a01ab",
    // v1.0.1
    "da357e252c605ccd6632bf1c5cb3823b26344354462c1e5288867bfe9c5690c8",
    // v1.0.2
    "cef094becbdbe2d51106379533ff075a170363d7bf57cad030f862c5081a0453",
    // v1.0.3
    "4d0e372033f047587203fde64f2f236bc6c183c1d9ed8f7b38a3f1a360480f6d",
    // v1.0.4
    "60c1ef7e9f6c7f6a10de680bc7efcd8f0f9096375e090fbf1cecd5e22d7c477f",
    // v1.0.5
    "4aec2f56e015fcae960ba811db9d21e9271e1b958152186964b20f956e1ce45c",
    // v1.1.0
    "71a403e1fba888c20253c6a877f80c874f4e42d1a4d822b184d82c9bb626ffef",
    // v1.1.1
    "402904fc2c50caf43af4aa234ddc2cf9598e231ee0cf65f0c22b5eedaf9ab59c",
    // v1.2.0
    "f9df5bf01db733d46b7103c01f272f1905c736348253f01b98d32bcc2da8d028",
    // v1.2.1
    "d1e852c867c6f6b15ea2d99bd969b883db0192fc75b1e1f2c77ae487ce68a14f",
    // v1.3.0
    "40f80d44ce7550ea3812a23d9d1dcd1c8909cd7351b91bc3955f045a5b9cfd0f",
    // v1.4.0
    "b1e58c0aee566b9f4b5f86fb2fdd0fbe3ac2a2187f5a890cb9e10c18776d2b6b",
    // v1.4.1-rc.1
    "5d6ee9605261768efd37905d851eee34d23ea7e9a5c8ef871f92ad6c35a020bb",
    // v1.4.1
    "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c",
    // v1.5.0
    "d8212a0bd0b2b7c552f8fa1cac7ab4a6c4a1cbf4798c3aaae0900dc2ab9b6c9f",
    // v1.5.1, herdr-mcp-1.5.1-aarch64-apple-darwin
    "7479c3fcac2bfe3b754b7587ad5dd35c4297a2a5ab67e5ee2ff25898841964d7",
];

/// Why the installed-only read mode could not return a secret.
///
/// Every variant means nothing was changed: this mode never installs or updates
/// the helper, never writes its executable or metadata, and never unlocks or
/// authorizes anything.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstalledReadUnavailable {
    /// No helper executable at the stable path.
    Missing,
    /// The requested credential key, or the installed helper's build identity
    /// (its exact bytes, as a shipped helper build, plus compatible metadata),
    /// does not verify.
    Mismatched,
    /// The default Keychain is locked, or the verified helper did not return a
    /// secret (Keychain error, timeout, exit failure).
    Locked,
}

/// Object identity of the helper executable as observed through one descriptor.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct HelperIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

#[cfg(target_os = "macos")]
fn helper_identity(metadata: &std::fs::Metadata) -> HelperIdentity {
    use std::os::unix::fs::MetadataExt;
    HelperIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.size(),
        mtime: (metadata.mtime(), metadata.mtime_nsec()),
    }
}

/// Upper bound for hashing a helper executable; shipped builds are ~22 MB.
#[cfg(target_os = "macos")]
const MAX_HELPER_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(target_os = "macos")]
fn helper_digest(file: &std::fs::File) -> Result<String, InstalledReadUnavailable> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut reader = file;
    let mut total = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| InstalledReadUnavailable::Mismatched)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_HELPER_BYTES {
            return Err(InstalledReadUnavailable::Mismatched);
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The already installed helper, verified without installing or updating anything.
///
/// The helper is opened once, its bytes are hashed from that descriptor, and the
/// digest must equal one of `allowlist` (shipped helper builds) before anything is
/// spawned.
#[cfg(target_os = "macos")]
fn verified_installed_helper(
    config: &Path,
    allowlist: &[&str],
) -> Result<(PathBuf, HelperIdentity), InstalledReadUnavailable> {
    use std::os::unix::fs::OpenOptionsExt;

    let helper = helper_path(config);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&helper)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => InstalledReadUnavailable::Missing,
            _ => InstalledReadUnavailable::Mismatched,
        })?;
    let before = file
        .metadata()
        .map_err(|_| InstalledReadUnavailable::Mismatched)?;
    if !before.is_file() {
        return Err(InstalledReadUnavailable::Mismatched);
    }
    let identity = helper_identity(&before);
    let digest = helper_digest(&file)?;
    let after = file
        .metadata()
        .map_err(|_| InstalledReadUnavailable::Mismatched)?;
    if helper_identity(&after) != identity {
        return Err(InstalledReadUnavailable::Mismatched);
    }
    if !allowlist
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&digest))
    {
        return Err(InstalledReadUnavailable::Mismatched);
    }
    if installed_revision(config) != Some(COMPAT_REVISION) {
        return Err(InstalledReadUnavailable::Mismatched);
    }
    Ok((helper, identity))
}

/// Re-check the helper object identity immediately before the spawn.
#[cfg(target_os = "macos")]
fn recheck_helper_identity(
    helper: &Path,
    expected: HelperIdentity,
) -> Result<(), InstalledReadUnavailable> {
    let metadata =
        std::fs::symlink_metadata(helper).map_err(|_| InstalledReadUnavailable::Mismatched)?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || helper_identity(&metadata) != expected
    {
        return Err(InstalledReadUnavailable::Mismatched);
    }
    Ok(())
}

/// Read a secret through the already installed helper only.
///
/// Unlike [`load_in`] this never calls `preserve_or_install`: no helper
/// executable or metadata is written, no runtime update is applied, and nothing
/// is unlocked or newly authorized. A caller that cannot tolerate side effects
/// must treat every [`InstalledReadUnavailable`] as "keep the current layout
/// unchanged".
///
/// The verified identity is the helper's exact bytes against
/// [`SHIPPED_HELPER_SHA256`]: only a shipped helper build is spawned, everything
/// else is refused without spawning. A locked default Keychain is detected through
/// a read-only status query before the spawn, so this mode never triggers an
/// unlock prompt itself. Two prompt cases remain impossible to suppress with an
/// already installed old helper, because the Keychain query runs inside it: an
/// item whose ACL does not already include the helper identity can still raise the
/// one-time Keychain access prompt, and a Keychain that becomes locked between the
/// status query and the spawn can still raise the unlock prompt. Callers must use
/// this mode only for items the helper already created and treat any prompt as a
/// boundary violation, not as progress.
///
/// Residual same-user race: the object is verified through one descriptor and then
/// spawned by path, so a same-user process that swaps the helper between the final
/// re-check and the exec is not covered by this check.
#[cfg(target_os = "macos")]
pub fn load_installed_in(
    config: &Path,
    service: &str,
    account: &str,
) -> Result<String, InstalledReadUnavailable> {
    load_installed_in_with(
        config,
        service,
        account,
        &SHIPPED_HELPER_SHA256,
        crate::macos_keychain::default_keychain_locked,
    )
}

#[cfg(target_os = "macos")]
fn load_installed_in_with(
    config: &Path,
    service: &str,
    account: &str,
    allowlist: &[&str],
    keychain_locked: impl Fn() -> Option<bool>,
) -> Result<String, InstalledReadUnavailable> {
    let (helper, identity) = verified_installed_helper(config, allowlist)?;
    if keychain_locked() != Some(false) {
        return Err(InstalledReadUnavailable::Locked);
    }
    recheck_helper_identity(&helper, identity)?;
    let request = json!({"protocol":"herdr-keychain-helper","version":PROTOCOL_VERSION,"op":"load","service":service,"account":account});
    run_helper(&helper, &request)
        .map_err(|_| InstalledReadUnavailable::Locked)?
        .ok_or(InstalledReadUnavailable::Locked)
}

#[cfg(target_os = "macos")]
fn run_helper(helper: &Path, request: &Value) -> Result<Option<String>, String> {
    let mut child = Command::new(helper)
        .arg("__credential-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot spawn credential helper: {e}"))?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| "credential helper stdin unavailable".to_owned())?;
    input
        .write_all(
            &serde_json::to_vec(request)
                .map_err(|e| format!("cannot encode credential request: {e}"))?,
        )
        .map_err(|e| format!("cannot send credential request: {e}"))?;
    drop(input);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "credential helper stdout unavailable".to_owned())?;
    let reader = std::thread::spawn(move || {
        let mut reader = stdout;
        read_capped(&mut reader, MAX_RESPONSE_BYTES)
    });
    let status = crate::child_process::wait_bounded(&mut child, std::time::Duration::from_secs(60))
        .map_err(|e| format!("credential helper wait failed: {e}"))?;
    let output = reader
        .join()
        .map_err(|_| "credential helper reader failed".to_owned())??;
    let Some(status) = status else {
        return Err(
            "credential helper request timed out; authorize the stable helper once and retry"
                .to_owned(),
        );
    };
    if !status.success() {
        return Err("credential helper returned an error".to_owned());
    }
    let v: Value = serde_json::from_slice(&output)
        .map_err(|_| "credential helper returned invalid response".to_owned())?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("credential helper operation failed".to_owned());
    }
    Ok(v.get("secret").and_then(Value::as_str).map(str::to_owned))
}

#[cfg(target_os = "macos")]
pub fn load(service: &str, account: &str) -> Result<String, String> {
    call("load", service, account, None)?
        .ok_or_else(|| "credential helper returned no secret".to_owned())
}
#[cfg(target_os = "macos")]
pub fn store(service: &str, account: &str, secret: &str) -> Result<(), String> {
    call("store", service, account, Some(secret)).map(|_| ())
}
#[cfg(target_os = "macos")]
pub fn delete(service: &str, account: &str) -> Result<(), String> {
    call("delete", service, account, None).map(|_| ())
}

#[cfg(target_os = "macos")]
pub fn load_in(config_dir: &Path, service: &str, account: &str) -> Result<String, String> {
    call_in(config_dir, "load", service, account, None)?
        .ok_or_else(|| "credential helper returned no secret".to_owned())
}
#[cfg(target_os = "macos")]
pub fn store_in(
    config_dir: &Path,
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), String> {
    call_in(config_dir, "store", service, account, Some(secret)).map(|_| ())
}
#[cfg(target_os = "macos")]
pub fn delete_in(config_dir: &Path, service: &str, account: &str) -> Result<(), String> {
    call_in(config_dir, "delete", service, account, None).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "herdr-mcp-credential-helper-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn path_is_stable_and_outside_generations() {
        let p = helper_path(Path::new("/tmp/config"));
        assert_eq!(p, Path::new("/tmp/config/herdr-mcp-credential-helper"));
        assert!(!p.to_string_lossy().contains("generations"));
    }
    #[test]
    fn account_resolution_falls_back_to_id_output() {
        assert_eq!(
            account_from_user_or_id(None, Some(b"launchuser\n")),
            Some("launchuser".to_owned())
        );
        assert_eq!(
            account_from_user_or_id(Some("bad\nuser"), Some(b"launchuser\n")),
            Some("launchuser".to_owned())
        );
        assert_eq!(account_from_user_or_id(None, Some(b"")), None);
    }
    #[test]
    fn prewarm_plist_requires_exact_owned_managed_link_prod() {
        let home = Path::new("/Users/tester");
        let managed = home.join(".config/herdr-mcp/runtime/current/herdr-mcp");
        let make = |label: &str, program0: &Path| {
            let mut root = plist::Dictionary::new();
            root.insert("Label".to_owned(), plist::Value::String(label.to_owned()));
            root.insert(
                "ProgramArguments".to_owned(),
                plist::Value::Array(vec![
                    plist::Value::String(program0.to_string_lossy().into_owned()),
                    plist::Value::String("link".to_owned()),
                    plist::Value::String("run".to_owned()),
                ]),
            );
            let mut env = plist::Dictionary::new();
            env.insert(
                "HERDR_WORKSTATION_ID".to_owned(),
                plist::Value::String("prod-real-runtime".to_owned()),
            );
            env.insert(
                "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
                plist::Value::String("herdr-edge-prod-link-secret".to_owned()),
            );
            root.insert(
                "EnvironmentVariables".to_owned(),
                plist::Value::Dictionary(env),
            );
            plist::Value::Dictionary(root)
        };
        assert!(
            owned_production_link_environment_from_plist(
                home,
                &make(crate::link::ownership::LINK_PROD_LABEL, &managed)
            )
            .unwrap()
            .is_some()
        );
        assert!(
            owned_production_link_environment_from_plist(home, &make("foreign.link", &managed))
                .unwrap()
                .is_none()
        );
        assert!(
            owned_production_link_environment_from_plist(
                home,
                &make(
                    crate::link::ownership::LINK_PROD_LABEL,
                    Path::new("/tmp/foreign")
                )
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn legacy_production_link_service_is_selected_without_config_device_id() {
        let config = crate::config::Config::default();
        let mut env = BTreeMap::new();
        env.insert(
            "HERDR_WORKSTATION_ID".to_owned(),
            "prod-real-runtime".to_owned(),
        );
        env.insert(
            "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
            "herdr-edge-prod-link-secret".to_owned(),
        );
        assert_eq!(
            prewarm_service(&config, Some(&env)).as_deref(),
            Some("herdr-edge-prod-link-secret")
        );
        assert_eq!(prewarm_service(&config, None), None);
    }

    #[test]
    fn protocol_rejects_unknown_ops_and_extra_fields() {
        let base = json!({"protocol":"herdr-keychain-helper","version":1,"op":"exec","service":"s","account":"a"});
        assert!(handle_request(&serde_json::to_vec(&base).unwrap()).is_err());
        let mut extra = base;
        extra["extra"] = json!(1);
        assert!(handle_request(&serde_json::to_vec(&extra).unwrap()).is_err());
    }

    #[test]
    fn protocol_rejects_oversized_input_before_json_parsing() {
        let oversized = vec![b' '; MAX_REQUEST_BYTES + 1];
        assert_eq!(
            handle_request(&oversized).unwrap_err(),
            "request exceeds limit"
        );
    }

    #[test]
    fn same_revision_preserves_installed_helper_bytes() {
        let dir = test_dir();
        let source = dir.join("candidate");
        std::fs::write(&source, b"first-helper-bytes").unwrap();
        preserve_or_install_from(&dir, &source).unwrap();
        assert_eq!(
            std::fs::read(helper_path(&dir)).unwrap(),
            b"first-helper-bytes"
        );

        std::fs::write(&source, b"new-runtime-bytes").unwrap();
        preserve_or_install_from(&dir, &source).unwrap();
        assert_eq!(
            std::fs::read(helper_path(&dir)).unwrap(),
            b"first-helper-bytes"
        );
        assert_eq!(installed_revision(&dir), Some(COMPAT_REVISION));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_helper_is_refused() {
        use std::os::unix::fs::symlink;

        let dir = test_dir();
        let source = dir.join("candidate");
        let target = dir.join("target");
        std::fs::write(&source, b"candidate").unwrap();
        std::fs::write(&target, b"target").unwrap();
        symlink(&target, helper_path(&dir)).unwrap();
        assert!(preserve_or_install_from(&dir, &source).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    fn install_fake_installed_helper(config: &Path, launch_marker: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let helper = helper_path(config);
        let script = format!(
            "#!/bin/sh\ncat >/dev/null\n: > '{}'\nprintf '%s' '{{\"ok\":true,\"secret\":\"s3cret\"}}'\n",
            launch_marker.display()
        );
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(metadata_path(config), metadata_bytes()).unwrap();
        let _ = std::fs::set_permissions(
            metadata_path(config),
            std::fs::Permissions::from_mode(0o600),
        );
        helper
    }

    #[cfg(target_os = "macos")]
    fn snapshot(dir: &Path) -> Vec<(String, u64)> {
        let mut entries = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.metadata().unwrap().len(),
                )
            })
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    #[cfg(target_os = "macos")]
    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn allowlisted_helper_digest_reads_without_installing_or_writing() {
        let config = test_dir();
        let marker_dir = test_dir();
        let marker = marker_dir.join("launched");
        let helper = install_fake_installed_helper(&config, &marker);
        let helper_bytes = std::fs::read(&helper).unwrap();
        let before = snapshot(&config);
        assert!(
            SHIPPED_HELPER_SHA256
                .iter()
                .all(|digest| digest.len() == 64),
            "the compiled-in shipped-helper allowlist must hold raw SHA-256 hex digests"
        );

        let secret = load_installed_in_with(
            &config,
            "herdr-edge-link-test",
            "tester",
            &[sha256_hex(&helper_bytes).as_str()],
            || Some(false),
        )
        .expect("an allowlisted helper digest must serve the read-only load");

        assert_eq!(secret, "s3cret");
        assert!(marker.exists(), "the installed helper process must be used");
        assert_eq!(
            snapshot(&config),
            before,
            "read mode must not create, replace or resize helper files"
        );
        assert_eq!(std::fs::read(&helper).unwrap(), helper_bytes);
        let _ = std::fs::remove_dir_all(config);
        let _ = std::fs::remove_dir_all(marker_dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_allowlisted_helper_and_locked_keychain_are_refused_without_spawning() {
        let config = test_dir();
        let marker_dir = test_dir();
        let marker = marker_dir.join("launched");
        let helper = install_fake_installed_helper(&config, &marker);
        let allowlisted = sha256_hex(&std::fs::read(&helper).unwrap());
        let before = snapshot(&config);

        // Matching regular file, matching compatibility metadata, but bytes that no
        // shipped release produced: the helper must not be executed.
        assert_eq!(
            load_installed_in_with(
                &config,
                "herdr-edge-link-test",
                "tester",
                &["0".repeat(64).as_str()],
                || Some(false),
            )
            .err(),
            Some(InstalledReadUnavailable::Mismatched)
        );
        assert!(
            !marker.exists(),
            "a helper body that is not a shipped build must never be launched"
        );
        assert_eq!(snapshot(&config), before);

        // A locked (or undeterminable) Keychain is refused before the spawn.
        for locked in [Some(true), None] {
            assert_eq!(
                load_installed_in_with(
                    &config,
                    "herdr-edge-link-test",
                    "tester",
                    &[allowlisted.as_str()],
                    || locked,
                )
                .err(),
                Some(InstalledReadUnavailable::Locked)
            );
            assert!(
                !marker.exists(),
                "a locked Keychain must be refused without spawning the helper"
            );
        }
        assert_eq!(snapshot(&config), before);
        let _ = std::fs::remove_dir_all(config);
        let _ = std::fs::remove_dir_all(marker_dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn absent_or_mismatched_helper_is_unavailable_without_side_effects() {
        let config = test_dir();
        let empty = snapshot(&config);
        assert_eq!(
            load_installed_in_with(
                &config,
                "herdr-edge-link-test",
                "tester",
                &SHIPPED_HELPER_SHA256,
                || Some(false),
            )
            .err(),
            Some(InstalledReadUnavailable::Missing)
        );
        assert_eq!(snapshot(&config), empty, "a missed read must not write");
        assert!(
            !helper_path(&config).exists() && !metadata_path(&config).exists(),
            "read mode must never install a helper"
        );

        let marker_dir = test_dir();
        let marker = marker_dir.join("launched");
        let helper = install_fake_installed_helper(&config, &marker);
        let digest = sha256_hex(&std::fs::read(&helper).unwrap());
        std::fs::write(
            metadata_path(&config),
            b"{\"schema_version\":1,\"compat_revision\":999}",
        )
        .unwrap();
        let before = snapshot(&config);
        assert_eq!(
            load_installed_in_with(
                &config,
                "herdr-edge-link-test",
                "tester",
                &[digest.as_str()],
                || Some(false),
            )
            .err(),
            Some(InstalledReadUnavailable::Mismatched)
        );
        assert!(
            !marker.exists(),
            "a helper whose identity does not verify must not be launched"
        );
        assert_eq!(snapshot(&config), before);
        let _ = std::fs::remove_dir_all(config);
        let _ = std::fs::remove_dir_all(marker_dir);
    }

    #[test]
    fn failed_metadata_install_removes_fresh_helper() {
        let dir = test_dir();
        let source = dir.join("candidate");
        std::fs::write(&source, b"candidate").unwrap();
        std::fs::create_dir(metadata_path(&dir)).unwrap();
        assert!(preserve_or_install_from(&dir, &source).is_err());
        assert!(!helper_path(&dir).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shipped_helper_allowlist_holds_only_attested_release_assets() {
        // Each entry is the macOS release asset of a tagged release whose
        // `COMPAT_REVISION = 1` helper is preserved across later upgrades, and
        // whose digest the repository's Sigstore attestation binds to that tag.
        let mut expected = vec![
            "9d973285cc08504027f112fac1dfab5ba102fbbc7343e965f8e5b4a306a0924e", // v0.4.3
            "c4674b730b8fd0fde25ffb2b30947673ffecfb012c90d6ab8372376b83de9777", // v0.4.8
            "5eefe0662768a22a9486a385dbe2a9002bc03d52ea8c1c6842c1fe998fd8f12a", // v0.4.9
            "5cafe48e50dac56408acc2b9d9535273d68b905609209321b936a36cae3a01ab", // v1.0.0
            "da357e252c605ccd6632bf1c5cb3823b26344354462c1e5288867bfe9c5690c8", // v1.0.1
            "cef094becbdbe2d51106379533ff075a170363d7bf57cad030f862c5081a0453", // v1.0.2
            "4d0e372033f047587203fde64f2f236bc6c183c1d9ed8f7b38a3f1a360480f6d", // v1.0.3
            "60c1ef7e9f6c7f6a10de680bc7efcd8f0f9096375e090fbf1cecd5e22d7c477f", // v1.0.4
            "4aec2f56e015fcae960ba811db9d21e9271e1b958152186964b20f956e1ce45c", // v1.0.5
            "71a403e1fba888c20253c6a877f80c874f4e42d1a4d822b184d82c9bb626ffef", // v1.1.0
            "402904fc2c50caf43af4aa234ddc2cf9598e231ee0cf65f0c22b5eedaf9ab59c", // v1.1.1
            "f9df5bf01db733d46b7103c01f272f1905c736348253f01b98d32bcc2da8d028", // v1.2.0
            "d1e852c867c6f6b15ea2d99bd969b883db0192fc75b1e1f2c77ae487ce68a14f", // v1.2.1
            "40f80d44ce7550ea3812a23d9d1dcd1c8909cd7351b91bc3955f045a5b9cfd0f", // v1.3.0
            "b1e58c0aee566b9f4b5f86fb2fdd0fbe3ac2a2187f5a890cb9e10c18776d2b6b", // v1.4.0
            "5d6ee9605261768efd37905d851eee34d23ea7e9a5c8ef871f92ad6c35a020bb", // v1.4.1-rc.1
            "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c", // v1.4.1
            "d8212a0bd0b2b7c552f8fa1cac7ab4a6c4a1cbf4798c3aaae0900dc2ab9b6c9f", // v1.5.0
            "7479c3fcac2bfe3b754b7587ad5dd35c4297a2a5ab67e5ee2ff25898841964d7", // v1.5.1
        ];
        expected.sort_unstable();
        let mut actual = SHIPPED_HELPER_SHA256.to_vec();
        actual.sort_unstable();
        for digest in &actual {
            assert_eq!(digest.len(), 64, "not a raw SHA-256 hex digest: {digest}");
            assert!(
                digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "not a lowercase-hex digest: {digest}"
            );
        }
        assert_eq!(
            actual, expected,
            "the allowlist must hold exactly the attested shipped release helpers: \
             a development-build digest or an unverified digest must never be added"
        );
    }
}
