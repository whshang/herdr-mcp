#[cfg(target_os = "macos")]
use security_framework::passwords::{
    PasswordOptions, delete_generic_password, generic_password, set_generic_password,
};

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn store_generic_secret(service: &str, account: &str, secret: &str) -> Result<(), String> {
    validate_label(service, "service")?;
    validate_label(account, "account")?;
    if secret.is_empty() || secret.len() > 4096 {
        return Err("Keychain secret length is invalid".to_owned());
    }

    #[cfg(target_os = "macos")]
    {
        set_generic_password(service, account, secret.as_bytes()).map_err(|error| {
            format!("cannot store workstation credential in macOS Keychain: {error}")
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account, secret);
        Err("the macOS Keychain credential backend is unavailable on this platform; Linux uses the private per-user credential store".to_owned())
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn load_generic_secret(service: &str, account: &str) -> Result<String, String> {
    validate_label(service, "service")?;
    validate_label(account, "account")?;

    #[cfg(target_os = "macos")]
    {
        let bytes = generic_password(PasswordOptions::new_generic_password(service, account))
            .map_err(|error| {
                format!("cannot load workstation credential from macOS Keychain: {error}")
            })?;
        let secret = String::from_utf8(bytes)
            .map_err(|_| "workstation credential in macOS Keychain is not UTF-8".to_owned())?;
        if secret.is_empty() || secret.len() > 4096 {
            return Err("workstation credential in macOS Keychain has invalid length".to_owned());
        }
        Ok(secret)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err("the macOS Keychain credential backend is unavailable on this platform; Linux uses the private per-user credential store".to_owned())
    }
}

/// Whether the user's default Keychain is currently locked.
///
/// `Some(true)` means locked and `Some(false)` means unlocked; `None` means the
/// status could not be established, which callers must treat as "not provably
/// unlocked". This is a read-only status query: it never prompts, unlocks or
/// changes anything.
#[cfg(target_os = "macos")]
pub fn default_keychain_locked() -> Option<bool> {
    keychain_status::default_locked()
}

#[cfg(target_os = "macos")]
mod keychain_status {
    use std::ffi::c_void;
    use std::ptr;

    const ERR_SEC_SUCCESS: i32 = 0;
    const K_SEC_UNLOCK_STATE_STATUS: u32 = 1;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainCopyDefault(keychain: *mut *const c_void) -> i32;
        fn SecKeychainGetStatus(keychain: *const c_void, status: *mut u32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
    }

    pub(super) fn default_locked() -> Option<bool> {
        let mut keychain: *const c_void = ptr::null();
        let mut status: u32 = 0;
        // SAFETY: both platform calls only read Keychain state, and the returned
        // SecKeychainRef is released exactly once.
        unsafe {
            if SecKeychainCopyDefault(&mut keychain) != ERR_SEC_SUCCESS || keychain.is_null() {
                return None;
            }
            let result = SecKeychainGetStatus(keychain, &mut status);
            CFRelease(keychain);
            if result != ERR_SEC_SUCCESS {
                return None;
            }
        }
        Some(status & K_SEC_UNLOCK_STATE_STATUS == 0)
    }
}

#[cfg(any(target_os = "macos", test))]
fn validate_label(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 255 || value.chars().any(char::is_control) {
        return Err(format!("Keychain {label} is invalid"));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub fn delete_generic_secret(service: &str, account: &str) -> Result<(), String> {
    validate_label(service, "service")?;
    validate_label(account, "account")?;
    #[cfg(target_os = "macos")]
    {
        delete_generic_password(service, account).map_err(|error| {
            format!("cannot delete workstation credential from macOS Keychain: {error}")
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err("the macOS Keychain credential backend is unavailable on this platform; Linux uses the private per-user credential store".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_labels_before_platform_access() {
        assert!(store_generic_secret("", "user", "secret").is_err());
        assert!(load_generic_secret("service", "bad\naccount").is_err());
    }
}
