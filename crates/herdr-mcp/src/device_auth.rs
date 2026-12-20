//! Unified device authentication and credential storage boundary.

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::Path;

pub(crate) const WORKSTATION_HEADER: &str = "x-herdr-workstation";
pub(crate) const DEVICE_SECRET_PREFIX: &str = "devsec_";
pub(crate) const WS_AUTH_PROTOCOL_PREFIX: &str = "herdr-auth.";
pub(crate) const DEVICE_CREDENTIAL_SERVICE_PREFIX: &str = "herdr-edge-link-";
pub(crate) const LEGACY_LINK_CREDENTIAL_SERVICE: &str = "herdr-edge-prod-link-secret";

pub(crate) fn device_credential_service(device_id: &str) -> String {
    format!("{DEVICE_CREDENTIAL_SERVICE_PREFIX}{device_id}")
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn recovery_credential_service(device_id: &str) -> String {
    format!("herdr-edge-link-recovery-{device_id}")
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum DeviceAuthMaterial {
    BearerSecret(String),
}

impl fmt::Debug for DeviceAuthMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BearerSecret(_) => f.write_str("DeviceAuthMaterial::BearerSecret([REDACTED])"),
        }
    }
}

impl fmt::Display for DeviceAuthMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl DeviceAuthMaterial {
    pub(crate) fn from_bearer_secret(secret: impl Into<String>) -> Result<Self, String> {
        let secret = secret.into();
        validate_transport_secret_str(&secret)?;
        Ok(Self::BearerSecret(secret))
    }

    pub(crate) fn from_raw_bearer_unchecked(secret: impl Into<String>) -> Self {
        Self::BearerSecret(secret.into())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub(crate) fn generate_canonical_bearer() -> Result<Self, String> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("cannot generate credential-repair secret: {error}"))?;
        let mut out = String::with_capacity(64 + DEVICE_SECRET_PREFIX.len());
        out.push_str(DEVICE_SECRET_PREFIX);
        for byte in bytes {
            use std::fmt::Write as _;
            write!(&mut out, "{byte:02x}")
                .map_err(|_| "cannot encode credential-repair secret".to_owned())?;
        }
        Ok(Self::BearerSecret(out))
    }

    pub(crate) fn validate_transport_secret(&self) -> Result<(), String> {
        match self {
            Self::BearerSecret(secret) => validate_transport_secret_str(secret),
        }
    }

    pub(crate) fn validate_canonical_device_secret(&self) -> Result<(), String> {
        match self {
            Self::BearerSecret(secret) => validate_canonical_device_secret_str(secret),
        }
    }

    pub(crate) fn is_empty_or_whitespace(&self) -> bool {
        match self {
            Self::BearerSecret(secret) => secret.trim().is_empty(),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub(crate) fn verifier_sha256(&self) -> String {
        match self {
            Self::BearerSecret(secret) => {
                let digest = Sha256::digest(secret.as_bytes());
                digest.iter().map(|byte| format!("{byte:02x}")).collect()
            }
        }
    }

    pub(crate) fn expose_bearer_for_store(&self) -> &str {
        match self {
            Self::BearerSecret(secret) => secret,
        }
    }
}

pub(crate) fn validate_transport_secret_str(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return Err("workstation credential is invalid".to_owned());
    }
    Ok(())
}

pub(crate) fn validate_canonical_device_secret_str(value: &str) -> Result<(), String> {
    let suffix = value
        .strip_prefix(DEVICE_SECRET_PREFIX)
        .ok_or_else(|| "Worker returned an invalid device credential".to_owned())?;
    if suffix.len() != 64 || !suffix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("Worker returned an invalid device credential".to_owned());
    }
    Ok(())
}

fn redact_prefixed_with(
    text: &str,
    prefix: &str,
    replacement: &str,
    pred: impl Fn(u8) -> bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(prefix) {
        let (head, tail) = rest.split_at(idx);
        out.push_str(head);
        out.push_str(replacement);
        let after = &tail[prefix.len()..];
        let token_len = after.bytes().take_while(|byte| pred(*byte)).count();
        rest = &after[token_len..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn redact_device_secrets(text: &str) -> String {
    let scrubbed_devsec = redact_prefixed_with(
        text,
        DEVICE_SECRET_PREFIX,
        "[REDACTED_DEVICE_SECRET]",
        |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'#'),
    );
    redact_prefixed_with(
        &scrubbed_devsec,
        WS_AUTH_PROTOCOL_PREFIX,
        "[REDACTED_WS_AUTH]",
        |byte| byte.is_ascii_hexdigit(),
    )
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DeviceHttpAuthRequest<'a> {
    pub(crate) workstation_id: Option<&'a str>,
    pub(crate) json_content_type: bool,
}

pub(crate) fn http_auth_headers(
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<HeaderMap, String> {
    auth.validate_transport_secret()?;
    let secret = auth.expose_bearer_for_store();
    let mut headers = HeaderMap::new();
    let mut value = HeaderValue::from_str(&format!("Bearer {secret}"))
        .map_err(|_| "workstation credential cannot be encoded as an HTTP header".to_owned())?;
    value.set_sensitive(true);
    headers.insert(AUTHORIZATION, value);
    if req.json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    if let Some(workstation_id) = req.workstation_id {
        let ws = HeaderValue::from_str(workstation_id)
            .map_err(|_| "current workstation identity is not a valid HTTP header".to_owned())?;
        headers.insert(HeaderName::from_static(WORKSTATION_HEADER), ws);
    }
    Ok(headers)
}

pub(crate) fn apply_blocking_device_auth(
    builder: reqwest::blocking::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<reqwest::blocking::RequestBuilder, String> {
    Ok(builder.headers(http_auth_headers(auth, req)?))
}

pub(crate) fn apply_async_device_auth(
    builder: reqwest::RequestBuilder,
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<reqwest::RequestBuilder, String> {
    Ok(builder.headers(http_auth_headers(auth, req)?))
}

pub(crate) fn http_auth_header_pairs(
    auth: &DeviceAuthMaterial,
    req: DeviceHttpAuthRequest<'_>,
) -> Result<Vec<(String, String)>, String> {
    let headers = http_auth_headers(auth, req)?;
    let mut pairs = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        let val = value
            .to_str()
            .map_err(|_| "workstation credential cannot be encoded as an HTTP header".to_owned())?;
        pairs.push((name.as_str().to_owned(), val.to_owned()));
    }
    Ok(pairs)
}

pub(crate) fn encode_ws_bearer_subprotocol(auth: &DeviceAuthMaterial) -> String {
    let token = auth.expose_bearer_for_store();
    let mut out = String::with_capacity(WS_AUTH_PROTOCOL_PREFIX.len() + token.len() * 2);
    out.push_str(WS_AUTH_PROTOCOL_PREFIX);
    for byte in token.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn ws_auth_subprotocols(
    application_protocol: &str,
    auth: &DeviceAuthMaterial,
) -> Vec<String> {
    if auth.expose_bearer_for_store().is_empty() {
        vec![application_protocol.to_owned()]
    } else {
        vec![
            application_protocol.to_owned(),
            encode_ws_bearer_subprotocol(auth),
        ]
    }
}

pub(crate) fn ws_auth_protocol_header(
    application_protocol: &str,
    auth: &DeviceAuthMaterial,
) -> Result<HeaderValue, String> {
    let protocols = ws_auth_subprotocols(application_protocol, auth);
    let mut value = HeaderValue::from_str(&protocols.join(", "))
        .map_err(|_| "invalid Link credential header".to_owned())?;
    value.set_sensitive(true);
    Ok(value)
}

pub(crate) struct DeviceCredentialStore;

impl DeviceCredentialStore {
    pub(crate) fn load_default(service: &str, account: &str) -> Result<DeviceAuthMaterial, String> {
        let raw = crate::credential_store::load(service, account)?;
        DeviceAuthMaterial::from_bearer_secret(raw)
    }

    pub(crate) fn store_default(
        service: &str,
        account: &str,
        auth: &DeviceAuthMaterial,
    ) -> Result<(), String> {
        crate::credential_store::store(service, account, auth.expose_bearer_for_store())
    }

    pub(crate) fn delete_default(service: &str, account: &str) -> Result<(), String> {
        crate::credential_store::delete(service, account)
    }

    pub(crate) fn load_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<DeviceAuthMaterial, String> {
        let raw = crate::credential_store::load_in_config_dir(config_dir, service, account)?;
        DeviceAuthMaterial::from_bearer_secret(raw)
    }

    pub(crate) fn store_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
        auth: &DeviceAuthMaterial,
    ) -> Result<(), String> {
        crate::credential_store::store_in_config_dir(
            config_dir,
            service,
            account,
            auth.expose_bearer_for_store(),
        )
    }

    pub(crate) fn delete_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<(), String> {
        crate::credential_store::delete_in_config_dir(config_dir, service, account)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn load_installed_in_config_dir(
        config_dir: &Path,
        service: &str,
        account: &str,
    ) -> Result<DeviceAuthMaterial, crate::macos_credential_helper::InstalledReadUnavailable> {
        let raw =
            crate::credential_store::load_installed_in_config_dir(config_dir, service, account)?;
        DeviceAuthMaterial::from_bearer_secret(raw)
            .map_err(|_| crate::macos_credential_helper::InstalledReadUnavailable::Mismatched)
    }

    pub(crate) fn preflight_in_config_dir(config_dir: &Path, account: &str) -> Result<(), String> {
        crate::credential_store::preflight_in_config_dir(config_dir, account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    #[test]
    fn device_auth_material_debug_and_display_redact_secrets() {
        let secret = format!("devsec_{}", "a".repeat(64));
        let mat = DeviceAuthMaterial::from_bearer_secret(secret.clone()).unwrap();
        let dbg = format!("{mat:?}");
        let disp = format!("{mat}");
        assert!(!dbg.contains(&secret));
        assert!(!dbg.contains("devsec_"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(disp, "[REDACTED]");
    }

    #[test]
    fn validate_canonical_device_secret_enforces_exact_devsec_64_hex() {
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(64))).is_ok()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "F".repeat(64))).is_ok()
        );
        assert!(validate_canonical_device_secret_str("").is_err());
        assert!(validate_canonical_device_secret_str("devsec_short").is_err());
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(63))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "a".repeat(65))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("devsec_{}", "g".repeat(64))).is_err()
        );
        assert!(
            validate_canonical_device_secret_str(&format!("other_{}", "a".repeat(64))).is_err()
        );
    }

    #[test]
    fn validate_transport_secret_rejects_empty_oversized_and_control_chars() {
        assert!(validate_transport_secret_str("tok-123").is_ok());
        assert!(validate_transport_secret_str("").is_err());
        assert!(validate_transport_secret_str(&"x".repeat(4097)).is_err());
        assert!(validate_transport_secret_str("bad\nsecret").is_err());
        assert!(validate_transport_secret_str("bad\rsecret").is_err());
        assert!(validate_transport_secret_str("bad\0secret").is_err());
    }

    #[test]
    fn http_auth_headers_sets_sensitive_bearer_optional_json_and_workstation() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_test_123").unwrap();
        let headers = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: true,
            },
        )
        .unwrap();
        let auth_val = headers.get(AUTHORIZATION).expect("authorization header");
        assert_eq!(auth_val.to_str().unwrap(), "Bearer sec_test_123");
        assert!(
            auth_val.is_sensitive(),
            "AUTHORIZATION must be marked sensitive"
        );
        assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
        assert_eq!(
            headers.get(WORKSTATION_HEADER).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );

        let no_json = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: None,
                json_content_type: false,
            },
        )
        .unwrap();
        assert!(no_json.get(CONTENT_TYPE).is_none());
        assert!(no_json.get(WORKSTATION_HEADER).is_none());
    }

    #[test]
    fn http_auth_header_pairs_matches_mcp_stdio_shim_wire_contract() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_shim_1").unwrap();
        let pairs = http_auth_header_pairs(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: false,
            },
        )
        .unwrap();
        assert!(pairs.contains(&("authorization".to_owned(), "Bearer sec_shim_1".to_owned())));
        assert!(pairs.contains(&(
            "x-herdr-workstation".to_owned(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()
        )));
        assert!(!pairs.iter().any(|(k, _)| k == "content-type"));
    }

    #[test]
    fn ws_auth_subprotocols_and_header_match_legacy_herdr_auth_hex_and_sensitive() {
        let empty = DeviceAuthMaterial::from_raw_bearer_unchecked("");
        assert_eq!(
            ws_auth_subprotocols("herdr-link.v1", &empty),
            vec!["herdr-link.v1".to_owned()]
        );

        let auth = DeviceAuthMaterial::from_bearer_secret("tok-123").unwrap();
        assert_eq!(
            encode_ws_bearer_subprotocol(&auth),
            "herdr-auth.746f6b2d313233"
        );
        assert_eq!(
            ws_auth_subprotocols("herdr-link.v1", &auth),
            vec![
                "herdr-link.v1".to_owned(),
                "herdr-auth.746f6b2d313233".to_owned()
            ]
        );
        let hdr = ws_auth_protocol_header("herdr-link.v1", &auth).unwrap();
        assert_eq!(
            hdr.to_str().unwrap(),
            "herdr-link.v1, herdr-auth.746f6b2d313233"
        );
        assert!(
            hdr.is_sensitive(),
            "Sec-WebSocket-Protocol must be marked sensitive"
        );
    }

    #[test]
    fn redact_device_secrets_scrubs_devsec_and_herdr_auth_tokens() {
        let raw = "failed with devsec_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa and herdr-auth.746f6b2d313233 on host";
        let scrubbed = redact_device_secrets(raw);
        assert!(!scrubbed.contains("devsec_"));
        assert!(!scrubbed.contains("herdr-auth.746f6b2d313233"));
        assert!(scrubbed.contains("[REDACTED_DEVICE_SECRET]"));
        assert!(scrubbed.contains("[REDACTED_WS_AUTH]"));
        assert!(scrubbed.contains("on host"));
    }

    #[test]
    fn credential_service_key_helpers_preserve_exact_legacy_and_device_names() {
        assert_eq!(
            device_credential_service("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            recovery_credential_service("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "herdr-edge-link-recovery-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(
            LEGACY_LINK_CREDENTIAL_SERVICE,
            "herdr-edge-prod-link-secret"
        );
    }

    #[test]
    fn generate_and_verify_canonical_bearer_produces_distinct_valid_devsec_and_sha256() {
        let first = DeviceAuthMaterial::generate_canonical_bearer().unwrap();
        let second = DeviceAuthMaterial::generate_canonical_bearer().unwrap();
        assert_ne!(
            first.expose_bearer_for_store(),
            second.expose_bearer_for_store()
        );
        first.validate_canonical_device_secret().unwrap();
        second.validate_canonical_device_secret().unwrap();

        let known =
            DeviceAuthMaterial::from_bearer_secret(format!("devsec_{}", "a".repeat(64))).unwrap();
        let verifier = known.verifier_sha256();
        assert_eq!(verifier.len(), 64);
        assert!(
            verifier
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert!(!verifier.contains("devsec_"));
    }

    #[test]
    fn enrolled_credential_and_link_daemon_config_debug_never_leak_secrets() {
        let enrolled = crate::worker::EnrolledCredential {
            device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            auth: DeviceAuthMaterial::from_raw_bearer_unchecked(
                "devsec_secret_never_leak_enrolled",
            ),
            recovered_existing: false,
            credential_persisted: false,
            pairing_transport: None,
            link_upstream_origin: None,
        };
        let enrolled_dbg = format!("{enrolled:?}");
        assert!(
            !enrolled_dbg.contains("devsec_secret_never_leak_enrolled"),
            "EnrolledCredential Debug leaked secret: {enrolled_dbg}"
        );

        let daemon_cfg = crate::link::daemon::LinkDaemonConfig {
            edge_url: "wss://edge.example/ws".to_owned(),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            device_name: None,
            device_auth: DeviceAuthMaterial::from_raw_bearer_unchecked(
                "link_secret_never_leak_daemon",
            ),
            runtime_token: "runtime_secret_never_leak_daemon".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: "rust-gen".to_owned(),
            runtime_version: None,
            contract_epoch: crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
            contract_hash: crate::link::daemon::PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: PathBuf::from("/tmp/rc.json"),
            runtime_status_path: PathBuf::from("/tmp/rs.json"),
            runtime_control_poll_ms: 100,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };
        let daemon_dbg = format!("{daemon_cfg:?}");
        assert!(
            !daemon_dbg.contains("link_secret_never_leak_daemon"),
            "LinkDaemonConfig Debug leaked device_auth: {daemon_dbg}"
        );
        assert!(
            !daemon_dbg.contains("runtime_secret_never_leak_daemon"),
            "LinkDaemonConfig Debug leaked runtime_token: {daemon_dbg}"
        );
    }

    #[test]
    fn structural_no_scattered_bearer_headers_or_direct_device_credential_loads() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let bearer_hits =
            crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, "bearer_headers(");
        assert!(
            bearer_hits.is_empty(),
            "production code must not call scattered bearer_headers(: {bearer_hits:?}"
        );

        let raw_store_allowed: BTreeSet<&str> =
            BTreeSet::from(["device_auth.rs", "windows_service_manager.rs"]);
        for marker in [
            "credential_store::load",
            "credential_store::store",
            "credential_store::delete",
            "credential_store::preflight_in_config_dir",
        ] {
            let found = crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, marker);
            let unexpected: Vec<&String> = found
                .keys()
                .filter(|rel| !raw_store_allowed.contains(rel.as_str()))
                .collect();
            assert!(
                unexpected.is_empty(),
                "production code outside device_auth.rs/windows_service_manager.rs must not call {marker}: {unexpected:?}"
            );
        }

        let unified_allowed: BTreeSet<&str> = BTreeSet::from([
            "link/run.rs",
            "linux_service_manager.rs",
            "updater/edge_cas.rs",
            "windows_service_manager.rs",
            "worker.rs",
        ]);
        let unified_found = crate::test_source_scan::scan_rs_tree(
            &src_dir,
            &src_dir,
            "DeviceCredentialStore::load",
        );
        let unexpected_unified: Vec<&String> = unified_found
            .keys()
            .filter(|rel| !unified_allowed.contains(rel.as_str()))
            .collect();
        assert!(
            unexpected_unified.is_empty(),
            "unexpected DeviceCredentialStore::load callers: {unexpected_unified:?}"
        );
    }

    #[test]
    fn per_request_headers_and_existing_behavior_parity_regression() {
        let auth = DeviceAuthMaterial::from_bearer_secret("sec_parity_1").unwrap();
        let req1 = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
                json_content_type: true,
            },
        )
        .unwrap();
        let req2 = http_auth_headers(
            &auth,
            DeviceHttpAuthRequest {
                workstation_id: None,
                json_content_type: true,
            },
        )
        .unwrap();
        assert_eq!(req1.get(AUTHORIZATION).unwrap(), "Bearer sec_parity_1");
        assert!(req1.get(WORKSTATION_HEADER).is_some());
        assert_eq!(req2.get(AUTHORIZATION).unwrap(), "Bearer sec_parity_1");
        assert!(req2.get(WORKSTATION_HEADER).is_none());
    }
}
