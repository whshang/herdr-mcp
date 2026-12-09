#[cfg(any(target_os = "linux", target_os = "windows", test))]
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn load(service: &str, account: &str) -> Result<String, String> {
    validate_key(service, account)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::load(service, account)
    }
    #[cfg(target_os = "linux")]
    {
        linux::load(service, account)
    }
    #[cfg(target_os = "windows")]
    {
        windows::load(service, account)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (service, account);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

pub fn store(service: &str, account: &str, secret: &str) -> Result<(), String> {
    validate_key(service, account)?;
    validate_secret(secret)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::store(service, account, secret)
    }
    #[cfg(target_os = "linux")]
    {
        linux::store(service, account, secret)
    }
    #[cfg(target_os = "windows")]
    {
        windows::store(service, account, secret)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (service, account, secret);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

pub fn delete(service: &str, account: &str) -> Result<(), String> {
    validate_key(service, account)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::delete(service, account)
    }
    #[cfg(target_os = "linux")]
    {
        linux::delete(service, account)
    }
    #[cfg(target_os = "windows")]
    {
        windows::delete(service, account)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (service, account);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

pub fn load_in_config_dir(
    config_dir: &Path,
    service: &str,
    account: &str,
) -> Result<String, String> {
    validate_key(service, account)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::load_in(config_dir, service, account)
    }
    #[cfg(target_os = "linux")]
    {
        linux::load_in(config_dir, service, account)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = config_dir;
        windows::load(service, account)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (config_dir, service, account);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

/// Read a device credential through an already installed macOS helper only.
///
/// Unlike [`load_in_config_dir`] this never installs or updates the helper, so a
/// missing helper, a helper whose bytes are not a shipped helper build, and a
/// locked default Keychain (detected before any spawn) are reported as
/// [`crate::macos_credential_helper::InstalledReadUnavailable`] and nothing on
/// disk is changed.
#[cfg(target_os = "macos")]
#[allow(dead_code)] // exposed for the legacy-bridge wiring, which lands separately
pub fn load_installed_in_config_dir(
    config_dir: &Path,
    service: &str,
    account: &str,
) -> Result<String, crate::macos_credential_helper::InstalledReadUnavailable> {
    validate_key(service, account)
        .map_err(|_| crate::macos_credential_helper::InstalledReadUnavailable::Mismatched)?;
    crate::macos_credential_helper::load_installed_in(config_dir, service, account)
}

pub fn store_in_config_dir(
    config_dir: &Path,
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), String> {
    validate_key(service, account)?;
    validate_secret(secret)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::store_in(config_dir, service, account, secret)
    }
    #[cfg(target_os = "linux")]
    {
        linux::store_in(config_dir, service, account, secret)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = config_dir;
        windows::store(service, account, secret)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (config_dir, service, account, secret);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

pub fn delete_in_config_dir(config_dir: &Path, service: &str, account: &str) -> Result<(), String> {
    validate_key(service, account)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::delete_in(config_dir, service, account)
    }
    #[cfg(target_os = "linux")]
    {
        linux::delete_in(config_dir, service, account)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = config_dir;
        windows::delete(service, account)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (config_dir, service, account);
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

pub fn preflight_in_config_dir(config_dir: &Path, account: &str) -> Result<(), String> {
    validate_key("herdr-edge-link-preflight", account)?;
    #[cfg(target_os = "macos")]
    {
        crate::macos_credential_helper::preflight_in(config_dir, account)
    }
    #[cfg(target_os = "linux")]
    {
        linux::preflight_in(config_dir)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = config_dir;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = config_dir;
        Err("secure device credential storage is unsupported on this platform".to_owned())
    }
}

fn validate_key(service: &str, account: &str) -> Result<(), String> {
    for (label, value) in [("service", service), ("account", account)] {
        if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
            return Err(format!("credential {label} is invalid"));
        }
    }
    Ok(())
}

fn validate_secret(secret: &str) -> Result<(), String> {
    if secret.is_empty() || secret.len() > 4096 || secret.chars().any(char::is_control) {
        return Err("credential secret is invalid".to_owned());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
fn key_id(service: &str, account: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(service.as_bytes());
    hash.update([0]);
    hash.update(account.as_bytes());
    format!("{:x}", hash.finalize())
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{key_id, validate_secret};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    };

    struct CredentialGuard(*mut CREDENTIALW);

    impl Drop for CredentialGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CredFree(self.0.cast()) };
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn target_name(service: &str, account: &str) -> Vec<u16> {
        wide(&format!("Herdr-MCP/{}", key_id(service, account)))
    }

    pub(super) fn load(service: &str, account: &str) -> Result<String, String> {
        let target = target_name(service, account);
        let mut raw = null_mut();
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) };
        if ok == 0 {
            return Err(format!(
                "cannot load Windows device credential: {}",
                std::io::Error::last_os_error()
            ));
        }
        if raw.is_null() {
            return Err(
                "Windows Credential Manager returned an empty credential handle".to_owned(),
            );
        }
        let guard = CredentialGuard(raw);
        let credential = unsafe { &*guard.0 };
        let size = credential.CredentialBlobSize as usize;
        if size == 0 || size > 4096 || credential.CredentialBlob.is_null() {
            return Err("Windows device credential has an invalid size".to_owned());
        }
        let bytes = unsafe { std::slice::from_raw_parts(credential.CredentialBlob, size) };
        let secret = String::from_utf8(bytes.to_vec())
            .map_err(|_| "Windows device credential is not valid UTF-8".to_owned())?;
        validate_secret(&secret)?;
        Ok(secret)
    }

    pub(super) fn store(service: &str, account: &str, secret: &str) -> Result<(), String> {
        validate_secret(secret)?;
        let mut target = target_name(service, account);
        let mut username = wide(account);
        let mut blob = secret.as_bytes().to_vec();
        let blob_size = u32::try_from(blob.len())
            .map_err(|_| "Windows device credential is too large".to_owned())?;
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: blob_size,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: username.as_mut_ptr(),
            ..CREDENTIALW::default()
        };
        let ok = unsafe { CredWriteW(&credential, 0) };
        if ok == 0 {
            return Err(format!(
                "cannot store Windows device credential: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub(super) fn delete(service: &str, account: &str) -> Result<(), String> {
        let target = target_name(service, account);
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return Ok(());
        }
        Err(format!("cannot delete Windows device credential: {error}"))
    }
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn shell_quote_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn linux_preflight_in(config_dir: &Path) -> Result<(), String> {
    use rustix::fs::Access;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = config_dir.join("credentials");
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "Linux credential directory {} must be a real directory",
                    dir.display()
                ));
            }
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o700 {
                return Err(format!(
                    "Linux credential directory {} must have mode 0700 (found {:04o}); fix it with: chmod 700 {}",
                    dir.display(),
                    mode,
                    shell_quote_path(&dir)
                ));
            }
            rustix::fs::access(&dir, Access::WRITE_OK | Access::EXEC_OK).map_err(|errno| {
                let error = std::io::Error::from(errno);
                format!(
                    "Linux credential directory {} is not writable: {error}",
                    dir.display()
                )
            })?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::metadata(config_dir) {
                Ok(meta) if !meta.is_dir() => Err(format!(
                    "Linux credential parent directory {} is not a directory",
                    config_dir.display()
                )),
                Ok(_) => rustix::fs::access(config_dir, Access::WRITE_OK | Access::EXEC_OK)
                    .map_err(|errno| {
                        let error = std::io::Error::from(errno);
                        format!(
                            "Linux credential parent directory {} is not writable: {error}",
                            config_dir.display()
                        )
                    }),
                Err(parent_err) if parent_err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(parent_err) => Err(format!(
                    "cannot inspect Linux credential parent directory {}: {parent_err}",
                    config_dir.display()
                )),
            }
        }
        Err(error) => Err(format!(
            "cannot inspect Linux credential directory {}: {error}",
            dir.display()
        )),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{key_id, validate_secret};
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    fn paths_in(config_dir: &Path, service: &str, account: &str) -> (PathBuf, PathBuf) {
        let dir = config_dir.join("credentials");
        let path = dir.join(format!("{}.cred", key_id(service, account)));
        (dir, path)
    }

    fn paths(service: &str, account: &str) -> Result<(PathBuf, PathBuf), String> {
        let runtime = crate::paths::RuntimePaths::discover()?;
        Ok(paths_in(&runtime.config_dir, service, account))
    }

    fn ensure_dir(dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|error| {
            format!(
                "cannot create Linux credential directory {}: {error}",
                dir.display()
            )
        })?;
        let meta = fs::symlink_metadata(dir).map_err(|error| {
            format!(
                "cannot inspect Linux credential directory {}: {error}",
                dir.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Linux credential directory {} must be a real directory",
                dir.display()
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
                format!(
                    "cannot secure Linux credential directory {}: {error}",
                    dir.display()
                )
            })?;
        }
        Ok(())
    }

    pub(super) fn ensure_private_file_mode(path: &Path, meta: &fs::Metadata) -> Result<(), String> {
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
                format!(
                    "cannot repair Linux device credential permissions on {}: {error}",
                    path.display()
                )
            })?;
        }
        Ok(())
    }

    pub(super) fn preflight_in(config_dir: &Path) -> Result<(), String> {
        super::linux_preflight_in(config_dir)
    }

    pub(super) fn load(service: &str, account: &str) -> Result<String, String> {
        let (dir, path) = paths(service, account)?;
        load_at(&dir, &path)
    }

    pub(super) fn load_in(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<String, String> {
        let (dir, path) = paths_in(config_dir, service, account);
        load_at(&dir, &path)
    }

    fn load_at(dir: &Path, path: &Path) -> Result<String, String> {
        ensure_dir(dir)?;
        let meta = fs::symlink_metadata(path).map_err(|error| {
            format!(
                "cannot inspect Linux device credential {}: {error}",
                path.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Linux device credential must be a regular non-symlink file".to_owned());
        }
        ensure_private_file_mode(path, &meta)?;
        if meta.len() == 0 || meta.len() > 4096 {
            return Err("Linux device credential has an invalid size".to_owned());
        }
        let file = File::open(path).map_err(|error| {
            format!(
                "cannot open Linux device credential {}: {error}",
                path.display()
            )
        })?;
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(4097).read_to_end(&mut bytes).map_err(|error| {
            format!(
                "cannot read Linux device credential {}: {error}",
                path.display()
            )
        })?;
        let secret = String::from_utf8(bytes)
            .map_err(|_| "Linux device credential is not valid UTF-8".to_owned())?;
        validate_secret(&secret)?;
        Ok(secret)
    }

    pub(super) fn store(service: &str, account: &str, secret: &str) -> Result<(), String> {
        validate_secret(secret)?;
        let (dir, path) = paths(service, account)?;
        store_at(&dir, &path, service, account, secret)
    }

    pub(super) fn store_in(
        config_dir: &Path,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), String> {
        validate_secret(secret)?;
        let (dir, path) = paths_in(config_dir, service, account);
        store_at(&dir, &path, service, account, secret)
    }

    fn store_at(
        dir: &Path,
        path: &Path,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), String> {
        ensure_dir(dir)?;
        if let Ok(meta) = fs::symlink_metadata(path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err("refusing to replace a non-regular Linux device credential".to_owned());
        }
        let temp = dir.join(format!(
            ".credential-{}-{}",
            std::process::id(),
            key_id(service, account)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = options.open(&temp).map_err(|error| {
            format!(
                "cannot create temporary Linux device credential {}: {error}",
                temp.display()
            )
        })?;
        let result = file
            .write_all(secret.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("cannot persist Linux device credential: {error}"));
        if let Err(error) = result {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        fs::rename(&temp, path).map_err(|error| {
            let _ = fs::remove_file(&temp);
            format!(
                "cannot activate Linux device credential {}: {error}",
                path.display()
            )
        })?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            format!(
                "cannot secure Linux device credential {}: {error}",
                path.display()
            )
        })?;
        Ok(())
    }

    pub(super) fn delete(service: &str, account: &str) -> Result<(), String> {
        let (dir, path) = paths(service, account)?;
        delete_at(&dir, &path)
    }

    pub(super) fn delete_in(config_dir: &Path, service: &str, account: &str) -> Result<(), String> {
        let (dir, path) = paths_in(config_dir, service, account);
        delete_at(&dir, &path)
    }

    fn delete_at(dir: &Path, path: &Path) -> Result<(), String> {
        ensure_dir(dir)?;
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                Err("refusing to delete a non-regular Linux device credential".to_owned())
            }
            Ok(_) => fs::remove_file(path).map_err(|error| {
                format!(
                    "cannot delete Linux device credential {}: {error}",
                    path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "cannot inspect Linux device credential {}: {error}",
                path.display()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn installed_only_read_rejects_invalid_key_without_touching_the_directory() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-cred-installed-only-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let error = load_installed_in_config_dir(&dir, "herdr-edge-link-test\n", "tester")
            .expect_err("an invalid credential key must not reach the helper");

        assert_eq!(
            error,
            crate::macos_credential_helper::InstalledReadUnavailable::Mismatched
        );
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "a rejected read must not install helper files"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn key_id_is_stable_and_separates_fields() {
        assert_eq!(key_id("service", "account"), key_id("service", "account"));
        assert_ne!(key_id("service-a", "b"), key_id("service", "a-b"));
    }

    #[test]
    fn rejects_control_characters_and_empty_secrets() {
        assert!(validate_key("service", "account").is_ok());
        assert!(validate_key("service\n", "account").is_err());
        assert!(validate_secret("").is_err());
        assert!(validate_secret("secret").is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_credential_permissions_are_repaired_to_private_mode() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-credential-mode-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device.cred");
        std::fs::write(&path, b"secret").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        linux::ensure_private_file_mode(&path, &meta).unwrap();

        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn linux_preflight_accepts_private_dir_without_creating_files() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-cred-preflight-ok-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();

        linux_preflight_in(&root).expect("writable config_dir without credentials dir passes");
        let creds_dir = root.join("credentials");
        assert!(
            !creds_dir.exists(),
            "preflight must not create missing credentials directory"
        );

        std::fs::create_dir(&creds_dir).unwrap();
        std::fs::set_permissions(&creds_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        linux_preflight_in(&root).expect("0700 writable credentials directory passes");
        let mode = std::fs::symlink_metadata(&creds_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        assert!(
            std::fs::read_dir(&creds_dir).unwrap().next().is_none(),
            "preflight must not leave or create files in credentials directory"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn linux_preflight_rejects_wrong_mode_and_unwritable_parent_without_side_effects() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-cred-preflight-fail-{}-{unique}",
            std::process::id()
        ));
        let bad_mode_config = root.join("bad-mode");
        let bad_creds_dir = bad_mode_config.join("credentials");
        std::fs::create_dir_all(&bad_creds_dir).unwrap();
        std::fs::set_permissions(&bad_creds_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = linux_preflight_in(&bad_mode_config)
            .expect_err("non-0700 credentials directory must fail preflight");
        assert!(err.contains("0700"), "got: {err}");
        assert!(err.contains("0755"), "got: {err}");
        assert!(err.contains("chmod 700"), "got: {err}");
        let mode_after = std::fs::symlink_metadata(&bad_creds_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_after, 0o755,
            "preflight must not mutate existing credentials directory permissions"
        );
        assert!(
            std::fs::read_dir(&bad_creds_dir).unwrap().next().is_none(),
            "preflight must not create probe files in credentials directory"
        );

        let ro_config = root.join("ro-parent");
        std::fs::create_dir_all(&ro_config).unwrap();
        std::fs::set_permissions(&ro_config, std::fs::Permissions::from_mode(0o500)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let err = linux_preflight_in(&ro_config)
                .expect_err("unwritable parent config directory must fail preflight");
            assert!(err.contains("not writable"), "got: {err}");
            assert!(
                !ro_config.join("credentials").exists(),
                "preflight must not create credentials directory"
            );
            assert!(
                std::fs::read_dir(&ro_config).unwrap().next().is_none(),
                "preflight must not create probe files in parent config directory"
            );
        }
        let _ = std::fs::set_permissions(&ro_config, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&root);
    }
}
