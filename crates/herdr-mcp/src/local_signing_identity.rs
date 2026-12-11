//! Local self-signed code-signing identity used to keep one macOS TCC owner.
//!
//! The private key is created and imported into the caller-selected keychain,
//! but never returned or persisted. Persisted state contains only the
//! certificate fingerprint, designated requirement, and expiry.

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub(crate) mod app_bundle;

#[cfg(any(target_os = "macos", test))]
use serde::{Deserialize, Serialize};

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignedIdentity {
    pub certificate_fingerprint: String,
    pub designated_requirement: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityContinuity {
    Same,
    Changed,
    Unknown,
}

#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
pub(crate) fn identity_continuity(
    old: Option<&SignedIdentity>,
    new: Option<&SignedIdentity>,
) -> IdentityContinuity {
    compare_requirements(
        old.and_then(SignedIdentity::validated_requirement),
        new.and_then(SignedIdentity::validated_requirement),
    )
}

#[cfg(any(target_os = "macos", test))]
impl SignedIdentity {
    pub(super) fn validated_requirement(&self) -> Option<&str> {
        let (_, fingerprint) = parse_requirement(&self.designated_requirement)?;
        (fingerprint.eq_ignore_ascii_case(&self.certificate_fingerprint)
            && self.expires_at > crate::tcc_auth::unix_now_ms() / 1000)
            .then_some(self.designated_requirement.as_str())
    }
}

pub(crate) fn compare_requirements(old: Option<&str>, new: Option<&str>) -> IdentityContinuity {
    match (
        old.and_then(parse_requirement),
        new.and_then(parse_requirement),
    ) {
        (Some((old_id, old_cert)), Some((new_id, new_cert))) => {
            if old_id == new_id && old_cert.eq_ignore_ascii_case(new_cert) {
                IdentityContinuity::Same
            } else {
                IdentityContinuity::Changed
            }
        }
        _ => IdentityContinuity::Unknown,
    }
}

pub(crate) fn parse_requirement(value: &str) -> Option<(&str, &str)> {
    let (identifier, fingerprint) = value
        .strip_prefix("identifier \"")?
        .strip_suffix('"')?
        .split_once("\" and certificate leaf = H\"")?;
    (!identifier.is_empty()
        && identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
        && fingerprint.len() == 40
        && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some((identifier, fingerprint))
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub(crate) mod macos {
    use super::*;
    use crate::child_process::run_bounded_output;
    use crate::macos_privacy::STABLE_CODE_IDENTIFIER;
    use sha1::{Digest, Sha1};
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;
    use x509_cert::{
        Certificate,
        der::{DecodePem, Encode},
    };

    const OPENSSL: &str = "/usr/bin/openssl";
    const SECURITY: &str = "/usr/bin/security";
    pub(super) const CODESIGN: &str = "/usr/bin/codesign";
    #[cfg(test)]
    pub(super) const MISSING: &str =
        "local signing identity is missing or not trusted for code signing";
    #[cfg(not(test))]
    const MISSING: &str = "local signing identity is missing or not trusted for code signing";

    pub(crate) struct LocalSigner<'a> {
        pub keychain: &'a Path,
        pub identity: &'a SignedIdentity,
    }

    pub(crate) fn load_local_signing_config(
        config_dir: &Path,
    ) -> Result<Option<(PathBuf, SignedIdentity)>, String> {
        let state = config_dir.join("local-signing-identity.json");
        let metadata = match std::fs::symlink_metadata(&state) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(|error| error.to_string())?,
        };
        if !metadata.is_file() || metadata.len() > 16 * 1024 {
            return Err("local signing identity must be a bounded regular file".into());
        }
        let identity =
            serde_json::from_reader(std::fs::File::open(state).map_err(|error| error.to_string())?)
                .map_err(|error| format!("invalid local signing identity: {error}"))?;
        let keychain = if crate::instance::InstanceId::discover()?.is_named() {
            config_dir.join("local-signing.keychain-db")
        } else {
            PathBuf::from(std::env::var_os("HOME").ok_or("cannot determine signing user's home")?)
                .join("Library/Keychains/login.keychain-db")
        };
        Ok(Some((keychain, identity)))
    }

    pub(crate) fn resign_staged_generation(
        config_dir: &Path,
        path: &Path,
        stage: impl FnOnce() -> Result<(), String>,
    ) -> Result<bool, String> {
        let Some((keychain, identity)) = load_local_signing_config(config_dir)? else {
            return Ok(false);
        };
        stage()?;
        LocalSigner {
            keychain: &keychain,
            identity: &identity,
        }
        .sign_generation(path)?;
        Ok(true)
    }

    pub(crate) fn resign_staged_app_bundle(
        config_dir: &Path,
        bundle_dir: &Path,
        stage: impl FnOnce() -> Result<(), String>,
    ) -> Result<Option<app_bundle::VerifiedAppBundle>, String> {
        let Some((keychain, identity)) = load_local_signing_config(config_dir)? else {
            return Ok(None);
        };
        stage()?;
        let verified = LocalSigner {
            keychain: &keychain,
            identity: &identity,
        }
        .sign_app_bundle(bundle_dir)?;
        Ok(Some(verified))
    }

    pub(super) fn codesign_sign_args(
        keychain: &Path,
        identity: &SignedIdentity,
        target: &Path,
    ) -> Vec<OsString> {
        vec![
            OsString::from("--force"),
            OsString::from("--timestamp=none"),
            OsString::from("--keychain"),
            keychain.as_os_str().to_owned(),
            OsString::from("--sign"),
            OsString::from(&identity.certificate_fingerprint),
            OsString::from("--identifier"),
            OsString::from(STABLE_CODE_IDENTIFIER),
            OsString::from(format!(
                "-r=designated => {}",
                identity.designated_requirement
            )),
            target.as_os_str().to_owned(),
        ]
    }

    impl LocalSigner<'_> {
        pub(crate) fn sign_generation(&self, path: &Path) -> Result<SignedIdentity, String> {
            self.find_identity()?;
            let path = path.canonicalize().map_err(|error| error.to_string())?;
            let requirement = &self.identity.designated_requirement;
            run(Command::new(CODESIGN).args(codesign_sign_args(
                self.keychain,
                self.identity,
                &path,
            )))?;
            verify_requirement(&path, requirement)?;
            let displayed = run(Command::new(CODESIGN).args(["-d", "-r-"]).arg(&path))?;
            let embedded = displayed
                .lines()
                .find_map(|line| line.strip_prefix("designated => "));
            if compare_requirements(embedded, Some(requirement)) != IdentityContinuity::Same {
                return Err(
                    "signed generation did not embed the pinned designated requirement".into(),
                );
            }
            Ok(self.identity.clone())
        }

        pub(crate) fn sign_app_bundle(
            &self,
            bundle_dir: &Path,
        ) -> Result<app_bundle::VerifiedAppBundle, String> {
            self.find_identity()?;
            let exec_path = app_bundle::validate_app_bundle_layout(bundle_dir)?;
            let architectures = app_bundle::inspect_macho_architectures(&exec_path)?;
            let host_arch = app_bundle::host_macho_arch();
            if !architectures.iter().any(|arch| arch == host_arch) {
                return Err(format!(
                    "app bundle executable does not include host architecture {host_arch}: {architectures:?}"
                ));
            }
            let canonical_bundle = bundle_dir
                .canonicalize()
                .map_err(|error| format!("cannot canonicalize app bundle: {error}"))?;
            run(Command::new(CODESIGN).args(codesign_sign_args(
                self.keychain,
                self.identity,
                &canonical_bundle,
            )))?;
            app_bundle::verify_app_bundle(&canonical_bundle, self.identity, None, None)
        }

        pub(crate) fn find_identity(&self) -> Result<(), String> {
            self.certificate()?;
            let listed = run(Command::new(SECURITY)
                .args(["find-identity", "-v", "-p", "codesigning"])
                .arg(self.keychain))?;
            if !listed.lines().any(|line| {
                line.split_whitespace().nth(1).is_some_and(|hash| {
                    hash.eq_ignore_ascii_case(&self.identity.certificate_fingerprint)
                })
            }) {
                return Err(MISSING.into());
            }
            Ok(())
        }

        /// Explicit interactive grant step; never call from background work.
        pub(crate) fn trust_for_code_signing(&self) -> Result<(), String> {
            let work = TempMaterial::new()?;
            let cert = work.0.join("certificate.pem");
            std::fs::write(&cert, self.certificate()?).map_err(|error| error.to_string())?;
            run(Command::new(SECURITY)
                .args([
                    "add-trusted-cert",
                    "-r",
                    "trustRoot",
                    "-p",
                    "codeSign",
                    "-k",
                ])
                .arg(self.keychain)
                .arg(cert))?;
            self.find_identity()
        }

        fn certificate(&self) -> Result<String, String> {
            let Some((STABLE_CODE_IDENTIFIER, _)) = self
                .identity
                .validated_requirement()
                .and_then(parse_requirement)
            else {
                return Err("local signing identity metadata is invalid or expired".into());
            };
            let output = run(Command::new(SECURITY)
                .args(["find-certificate", "-a", "-p"])
                .arg(self.keychain))?;
            for body in output.split("-----BEGIN CERTIFICATE-----").skip(1) {
                let Some((body, _)) = body.split_once("-----END CERTIFICATE-----") else {
                    continue;
                };
                let pem = format!("-----BEGIN CERTIFICATE-----{body}-----END CERTIFICATE-----\n");
                let observed = metadata(&pem)?;
                if observed == *self.identity {
                    return Ok(pem);
                }
            }
            Err("pinned local signing certificate is missing".into())
        }
    }

    pub(crate) fn create_identity(
        keychain: &Path,
        state_file: &Path,
    ) -> Result<SignedIdentity, String> {
        if state_file.symlink_metadata().is_ok() {
            return Err("local signing identity state already exists".into());
        }
        let work = TempMaterial::new()?;
        let key = work.0.join("key.pem");
        let cert = work.0.join("certificate.pem");
        let package = work.0.join("identity.p12");
        run(Command::new(OPENSSL)
            .env_remove("OPENSSL_CONF")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "3650",
                "-subj",
                "/CN=Herdr MCP Local Signing",
                "-addext",
                "keyUsage=critical,digitalSignature",
                "-addext",
                "extendedKeyUsage=codeSigning",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-keyout",
            ])
            .arg(&key)
            .arg("-out")
            .arg(&cert))?;
        let identity =
            metadata(&std::fs::read_to_string(&cert).map_err(|error| error.to_string())?)?;
        let mut random = [0_u8; 24];
        getrandom::fill(&mut random).map_err(|error| error.to_string())?;
        let passphrase: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        run(Command::new(OPENSSL)
            .args(["pkcs12", "-export", "-inkey"])
            .arg(&key)
            .arg("-in")
            .arg(cert)
            .arg("-out")
            .arg(&package)
            .arg("-passout")
            .arg(format!("pass:{passphrase}")))?;
        run(Command::new(SECURITY)
            .arg("import")
            .arg(package)
            .arg("-k")
            .arg(keychain)
            .args(["-f", "pkcs12", "-P", &passphrase, "-x", "-T", CODESIGN]))?;
        drop(work);
        let bytes = serde_json::to_vec_pretty(&identity).map_err(|error| error.to_string())?;
        crate::mutation::atomic_write(state_file, &bytes).map_err(|error| error.message)?;
        Ok(identity)
    }

    pub(crate) fn verify_requirement(path: &Path, requirement: &str) -> Result<(), String> {
        run(Command::new(CODESIGN)
            .args(["--verify", "--strict", "--all-architectures"])
            .arg(format!("-R={requirement}"))
            .arg(path))
        .map(|_| ())
    }

    fn metadata(pem: &str) -> Result<SignedIdentity, String> {
        let cert = Certificate::from_pem(pem).map_err(|error| error.to_string())?;
        let der = cert.to_der().map_err(|error| error.to_string())?;
        let fingerprint = format!("{:X}", Sha1::digest(der));
        Ok(SignedIdentity {
            designated_requirement: format!(
                "identifier \"{STABLE_CODE_IDENTIFIER}\" and certificate leaf = H\"{fingerprint}\""
            ),
            certificate_fingerprint: fingerprint,
            expires_at: cert
                .tbs_certificate
                .validity
                .not_after
                .to_unix_duration()
                .as_secs(),
        })
    }

    pub(super) fn run(command: &mut Command) -> Result<String, String> {
        let tool = command.get_program().to_string_lossy().into_owned();
        let output = run_bounded_output(command, Duration::from_secs(15), 512 * 1024)
            .map_err(|error| format!("{tool}: {error}"))?
            .ok_or_else(|| {
                format!("{tool} timed out; signing may require interactive authorization")
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() || output.truncated {
            return Err(format!("{tool}: {}: {}", output.status, stderr.trim()));
        }
        Ok(format!(
            "{}\n{stderr}",
            String::from_utf8_lossy(&output.stdout)
        ))
    }

    #[cfg(test)]
    pub(super) struct TempMaterial(pub(super) PathBuf);
    #[cfg(not(test))]
    struct TempMaterial(PathBuf);

    impl TempMaterial {
        pub(super) fn new() -> Result<Self, String> {
            let template = std::env::temp_dir().join("herdr-sign.XXXXXX");
            let mut bytes = CString::new(template.as_os_str().as_bytes())
                .map_err(|error| error.to_string())?
                .into_bytes_with_nul();
            let path = unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) };
            if path.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let path = unsafe { CStr::from_ptr(path) };
            Ok(Self(PathBuf::from(OsStr::from_bytes(path.to_bytes()))))
        }
    }

    impl Drop for TempMaterial {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Keychain(PathBuf);

        impl Drop for Keychain {
            fn drop(&mut self) {
                let _ = run(Command::new(SECURITY).arg("delete-keychain").arg(&self.0));
            }
        }

        #[test]
        fn user_keeps_identity_across_distinct_signed_generations() {
            let work = TempMaterial::new().unwrap();
            let keychain = Keychain(work.0.join("test.keychain-db"));
            run(Command::new(SECURITY)
                .args(["create-keychain", "-p", ""])
                .arg(&keychain.0))
            .unwrap();
            run(Command::new(SECURITY)
                .args(["unlock-keychain", "-p", ""])
                .arg(&keychain.0))
            .unwrap();
            let state = work.0.join("identity.json");
            let identity = create_identity(&keychain.0, &state).unwrap();
            let restored: SignedIdentity =
                serde_json::from_slice(&std::fs::read(state).unwrap()).unwrap();
            assert_eq!(restored, identity);
            let signer = LocalSigner {
                keychain: &keychain.0,
                identity: &restored,
            };
            let lookup = signer.find_identity();
            if lookup.as_ref().err().map(String::as_str) == Some(MISSING) {
                let listed = run(Command::new(SECURITY)
                    .args(["find-identity", "-p", "codesigning"])
                    .arg(&keychain.0))
                .unwrap();
                assert!(
                    listed
                        .lines()
                        .any(|line| line.contains(&identity.certificate_fingerprint)
                            && line.contains("CSSMERR_TP_NOT_TRUSTED")),
                    "the imported private key must exist and only lack code-signing trust"
                );
                let probe = work.0.join("probe");
                std::fs::copy("/usr/bin/true", &probe).unwrap();
                let before = std::fs::read(&probe).unwrap();
                assert_eq!(
                    signer
                        .sign_generation(&probe)
                        .as_ref()
                        .err()
                        .map(String::as_str),
                    Some(MISSING)
                );
                assert_eq!(std::fs::read(probe).unwrap(), before);
                eprintln!(
                    "SKIP signing generations: the throwaway certificate needs user code-signing trust; no GUI request was made"
                );
                return;
            }
            lookup.unwrap();
            let first = work.0.join("first");
            let second = work.0.join("second");
            std::fs::copy("/usr/bin/true", &first).unwrap();
            std::fs::copy("/usr/bin/false", &second).unwrap();
            let first_identity = signer.sign_generation(&first).unwrap();
            let second_identity = signer.sign_generation(&second).unwrap();
            assert_eq!(
                identity_continuity(Some(&first_identity), Some(&second_identity)),
                IdentityContinuity::Same
            );
            let first = crate::tcc_auth::inspect_runtime_code_identity(&first);
            let second = crate::tcc_auth::inspect_runtime_code_identity(&second);
            assert!(first.cdhash.is_some() && second.cdhash.is_some());
            assert_ne!(first.cdhash, second.cdhash);
            assert_eq!(
                crate::tcc_auth::compare_identities(&first, &second),
                crate::tcc_auth::IdentityTransition::Preserved
            );
        }
    }
}

#[cfg(test)]
#[test]
fn user_cannot_reuse_authorization_with_changed_or_missing_identity() {
    let identity = |byte: &str| SignedIdentity {
        certificate_fingerprint: byte.repeat(20),
        designated_requirement: format!(
            "identifier \"dev.herdr.mcp\" and certificate leaf = H\"{}\"",
            byte.repeat(20)
        ),
        expires_at: u64::MAX,
    };
    let first = identity("AA");
    let second = identity("BB");
    assert_eq!(
        identity_continuity(Some(&first), Some(&second)),
        IdentityContinuity::Changed
    );
    assert_eq!(
        identity_continuity(Some(&first), None),
        IdentityContinuity::Unknown
    );
    let runtime = |signed: &SignedIdentity| crate::tcc_auth::RuntimeCodeIdentity {
        mode: "local-self-signed".into(),
        identifier: Some("dev.herdr.mcp".into()),
        team: None,
        cdhash: Some("same-hash".into()),
        designated_requirement: Some(signed.designated_requirement.clone()),
    };
    let first = runtime(&first);
    let mut second = runtime(&second);
    assert_eq!(
        crate::tcc_auth::compare_identities(&first, &second),
        crate::tcc_auth::IdentityTransition::AuthorizationLost
    );
    second.designated_requirement = None;
    assert_eq!(
        crate::tcc_auth::compare_identities(&first, &second),
        crate::tcc_auth::IdentityTransition::Unknown
    );
}
