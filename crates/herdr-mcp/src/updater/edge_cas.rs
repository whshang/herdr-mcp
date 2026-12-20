//! Production Edge external CAS client for one-shot compatibility-bridge consumption.

use super::valid_sha256;
use crate::config::{Config, normalize_device_id};
use crate::paths::RuntimePaths;
use reqwest::blocking::Client;
use reqwest::header::ACCEPT;
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;
use url::Url;

pub(super) const EDGE_UPGRADE_BRIDGE_CONSUME_PATH: &str = "/devices/upgrade-bridge/consume";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EdgeCasRequest {
    pub(super) attempt_id: String,
    pub(super) instance: String,
    pub(super) epoch: u64,
    pub(super) pair_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EdgeCasOutcome {
    Granted {
        serial: u64,
        idempotent_replay: bool,
    },
    Spent {
        serial: Option<u64>,
    },
    Stale {
        current_epoch: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EdgeCasInitError {
    CredentialUnavailable(crate::macos_credential_helper::InstalledReadUnavailable),
    Config(String),
}

impl EdgeCasInitError {
    pub(super) fn code(&self) -> String {
        match self {
            Self::CredentialUnavailable(
                crate::macos_credential_helper::InstalledReadUnavailable::Missing,
            ) => "credential_unavailable:missing".to_owned(),
            Self::CredentialUnavailable(
                crate::macos_credential_helper::InstalledReadUnavailable::Mismatched,
            ) => "credential_unavailable:mismatched".to_owned(),
            Self::CredentialUnavailable(
                crate::macos_credential_helper::InstalledReadUnavailable::Locked,
            ) => "credential_unavailable:locked".to_owned(),
            Self::Config(msg) => format!("edge_config:{msg}"),
        }
    }
}

/// Authenticated HTTPS client for the Edge Worker's `POST /devices/upgrade-bridge/consume` CAS.
#[derive(Clone)]
pub(super) struct EdgeCasClient {
    origin: Url,
    workstation_id: String,
    device_auth: crate::device_auth::DeviceAuthMaterial,
    client: Client,
}

impl std::fmt::Debug for EdgeCasClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeCasClient")
            .field("origin", &self.origin)
            .field("workstation_id", &self.workstation_id)
            .field("device_auth", &self.device_auth)
            .finish()
    }
}

impl EdgeCasClient {
    #[cfg(test)]
    pub(super) fn new(
        origin: Url,
        workstation_id: String,
        device_secret: String,
    ) -> Result<Self, String> {
        let device_auth = crate::device_auth::DeviceAuthMaterial::from_bearer_secret(device_secret)
            .map_err(|_| "edge CAS device credential is invalid".to_owned())?;
        Self::with_auth(origin, workstation_id, device_auth)
    }

    pub(super) fn with_auth(
        origin: Url,
        workstation_id: String,
        device_auth: crate::device_auth::DeviceAuthMaterial,
    ) -> Result<Self, String> {
        let loopback = validate_origin(&origin)?;
        if workstation_id.is_empty()
            || workstation_id.len() > 128
            || workstation_id.chars().any(char::is_control)
        {
            return Err("edge CAS workstation id is invalid".to_owned());
        }
        device_auth
            .validate_transport_secret()
            .map_err(|_| "edge CAS device credential is invalid".to_owned())?;
        let mut builder = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if loopback {
            builder = builder.no_proxy();
        } else {
            builder = crate::link::proxy::apply_blocking_outbound_proxy(builder);
        }
        let client = builder
            .build()
            .map_err(|_| "cannot construct edge CAS HTTP client".to_owned())?;
        Ok(Self {
            origin,
            workstation_id,
            device_auth,
            client,
        })
    }

    /// Build an `EdgeCasClient` from `config.json` and the already-installed macOS
    /// credential helper without installing/updating the helper, unlocking Keychain,
    /// mutating or migrating config files, or printing secrets.
    pub(super) fn from_paths(paths: &RuntimePaths) -> Result<Self, EdgeCasInitError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&paths.config_file)
            .map_err(|_| {
                EdgeCasInitError::Config("edge config.json unavailable for CAS".to_owned())
            })?;
        let meta = file.metadata().map_err(|_| {
            EdgeCasInitError::Config("edge config.json unavailable for CAS".to_owned())
        })?;
        if !meta.is_file() {
            return Err(EdgeCasInitError::Config(
                "edge config.json is not a regular file".to_owned(),
            ));
        }
        if meta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(EdgeCasInitError::Config(
                "edge config.json exceeded size limit".to_owned(),
            ));
        }
        let mut raw = String::new();
        file.take(MAX_CONFIG_BYTES as u64 + 1)
            .read_to_string(&mut raw)
            .map_err(|_| {
                EdgeCasInitError::Config("cannot read edge config.json for CAS".to_owned())
            })?;
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(EdgeCasInitError::Config(
                "edge config.json exceeded size limit".to_owned(),
            ));
        }
        let config = Config::parse_json_for_instance(&raw, &paths.instance)
            .map_err(EdgeCasInitError::Config)?;
        let raw_origin = config.link_upstream_origin().ok_or_else(|| {
            EdgeCasInitError::Config("edge upstream origin is not configured".to_owned())
        })?;
        let origin = crate::tailnet_sync::derive_edge_http_origin(
            raw_origin,
            config.edge_link_upstream_origin.as_deref(),
        )
        .map_err(EdgeCasInitError::Config)?;
        // Reject a non-production scheme before any credential lookup is attempted.
        validate_origin(&origin).map_err(EdgeCasInitError::Config)?;
        let raw_device_id = config.edge_device_id.as_deref().ok_or_else(|| {
            EdgeCasInitError::Config("edge device_id is not configured".to_owned())
        })?;
        let device_id = normalize_device_id(raw_device_id).map_err(EdgeCasInitError::Config)?;
        let service = config.edge_link_keychain_service().ok_or_else(|| {
            EdgeCasInitError::Config("edge device credential service is not configured".to_owned())
        })?;
        let account = crate::macos_credential_helper::current_account().ok_or_else(|| {
            EdgeCasInitError::Config(
                "cannot resolve user account for edge credential lookup".to_owned(),
            )
        })?;
        let auth = crate::device_auth::DeviceCredentialStore::load_installed_in_config_dir(
            &paths.config_dir,
            &service,
            &account,
        )
        .map_err(EdgeCasInitError::CredentialUnavailable)?;
        Self::with_auth(origin, device_id, auth).map_err(EdgeCasInitError::Config)
    }

    pub(super) fn consume(&self, req: &EdgeCasRequest) -> Result<EdgeCasOutcome, String> {
        let (status, value) = self.post_phase(req, "consume")?;
        if status == 200 {
            if value.get("ok").and_then(Value::as_bool) != Some(true)
                || value.get("outcome").and_then(Value::as_str) != Some("granted")
            {
                return Err("edge CAS returned unexpected 200 payload".to_owned());
            }
            let serial = value
                .get("serial")
                .and_then(Value::as_u64)
                .filter(|s| *s >= 1)
                .ok_or_else(|| "edge CAS response missing valid serial".to_owned())?;
            let idempotent_replay = value
                .get("idempotent_replay")
                .and_then(Value::as_bool)
                .ok_or_else(|| "edge CAS response missing idempotent_replay".to_owned())?;
            validate_echoed_identity(&value, req)?;
            return Ok(EdgeCasOutcome::Granted {
                serial,
                idempotent_replay,
            });
        }
        if status == 409 {
            return match value.get("outcome").and_then(Value::as_str) {
                Some("spent") => Ok(EdgeCasOutcome::Spent {
                    serial: value.get("serial").and_then(Value::as_u64),
                }),
                Some("stale") => Ok(EdgeCasOutcome::Stale {
                    current_epoch: value.get("current_epoch").and_then(Value::as_u64),
                }),
                _ => {
                    let code = extract_code(&value).unwrap_or("conflict");
                    Err(format!("edge_cas_http_409_{code}"))
                }
            };
        }
        let code = extract_code(&value).unwrap_or("unexpected");
        Err(format!("edge_cas_http_{status}_{code}"))
    }

    pub(super) fn complete(
        &self,
        req: &EdgeCasRequest,
        expected_serial: u64,
    ) -> Result<(), String> {
        if expected_serial == 0 {
            return Err("invalid edge CAS expected_serial".to_owned());
        }
        let (status, value) = self.post_phase(req, "complete")?;
        if status == 200
            && value.get("ok").and_then(Value::as_bool) == Some(true)
            && value.get("outcome").and_then(Value::as_str) == Some("spent")
        {
            validate_echoed_identity(&value, req)?;
            if value.get("serial").and_then(Value::as_u64) != Some(expected_serial) {
                return Err("edge CAS complete payload mismatched serial".to_owned());
            }
            return Ok(());
        }
        let code = extract_code(&value).unwrap_or("unexpected");
        Err(format!("edge_cas_complete_http_{status}_{code}"))
    }

    fn post_phase(&self, req: &EdgeCasRequest, phase: &str) -> Result<(u16, Value), String> {
        validate_request(req)?;
        let url = self
            .origin
            .join(EDGE_UPGRADE_BRIDGE_CONSUME_PATH)
            .map_err(|_| "cannot construct edge CAS URL".to_owned())?;
        let payload = serde_json::to_vec(&json!({
            "attempt_id": req.attempt_id,
            "instance": req.instance,
            "epoch": req.epoch,
            "pair_digest": req.pair_digest,
            "phase": phase,
        }))
        .map_err(|_| "cannot encode edge CAS request".to_owned())?;

        let response = crate::device_auth::apply_blocking_device_auth(
            self.client.post(url),
            &self.device_auth,
            crate::device_auth::DeviceHttpAuthRequest {
                workstation_id: Some(&self.workstation_id),
                json_content_type: true,
            },
        )
        .map_err(|_| "invalid edge CAS credential or workstation header".to_owned())?
        .header(ACCEPT, "application/json")
        .body(payload)
        .send()
        .map_err(|error| format!("edge CAS request failed: {}", super::error_kind(&error)))?;
        let status = response.status().as_u16();
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err("edge CAS response exceeded size limit".to_owned());
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read edge CAS response: {error}"))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err("edge CAS response exceeded size limit".to_owned());
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| format!("edge CAS returned malformed JSON (HTTP {status})"))?;
        Ok((status, value))
    }
}

fn validate_echoed_identity(value: &Value, req: &EdgeCasRequest) -> Result<(), String> {
    if value.get("attempt_id").and_then(Value::as_str) != Some(req.attempt_id.as_str())
        || value.get("instance").and_then(Value::as_str) != Some(req.instance.as_str())
        || value.get("epoch").and_then(Value::as_u64) != Some(req.epoch)
        || value.get("pair_digest").and_then(Value::as_str) != Some(req.pair_digest.as_str())
    {
        return Err("edge CAS payload mismatched request key".to_owned());
    }
    Ok(())
}

/// HTTPS only. The loopback HTTP allowance exists so tests can use a local fixture.
fn validate_origin(origin: &Url) -> Result<bool, String> {
    if !origin.username().is_empty() || origin.password().is_some() {
        return Err("edge origin must not contain credentials".to_owned());
    }
    let host = origin
        .host_str()
        .ok_or_else(|| "edge origin is missing a host".to_owned())?;
    let loopback = is_loopback_host(host);
    match origin.scheme() {
        "https" => {}
        #[cfg(test)]
        "http" if loopback => {}
        other => {
            return Err(format!("unsupported edge CAS origin scheme '{other}'"));
        }
    }
    Ok(loopback)
}

fn validate_request(req: &EdgeCasRequest) -> Result<(), String> {
    if !is_controlled_identifier(&req.attempt_id) {
        return Err("invalid edge CAS attempt_id".to_owned());
    }
    if !is_controlled_identifier(&req.instance) {
        return Err("invalid edge CAS instance".to_owned());
    }
    if req.epoch == 0 {
        return Err("invalid edge CAS epoch".to_owned());
    }
    if !valid_sha256(&req.pair_digest) {
        return Err("invalid edge CAS pair_digest".to_owned());
    }
    Ok(())
}

fn is_controlled_identifier(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn extract_code(value: &Value) -> Option<&str> {
    value.get("code").and_then(Value::as_str).filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    struct CasState {
        records: HashMap<String, (String, u64, String, bool, u64)>,
        auth_token: String,
        workstation: String,
    }

    fn spawn_fake_edge(state: Arc<Mutex<CasState>>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                let mut auth_header = String::new();
                let mut ws_header = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("content-length:") {
                        content_len = rest.trim().parse().unwrap_or(0);
                    } else if let Some((_, v)) = line.split_once(':') {
                        if lower.starts_with("authorization:") {
                            auth_header = v.trim().to_owned();
                        } else if lower.starts_with("x-herdr-workstation:") {
                            ws_header = v.trim().to_owned();
                        }
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    std::io::Read::read_exact(&mut reader, &mut body_buf).unwrap();
                }
                let req: Value = serde_json::from_slice(&body_buf).unwrap();
                let (status, payload) = {
                    let mut guard = state.lock().unwrap();
                    if auth_header != format!("Bearer {}", guard.auth_token)
                        || ws_header != guard.workstation
                    {
                        (401, json!({"ok": false, "code": "link_auth_failed"}))
                    } else if !request_line.starts_with("POST /devices/upgrade-bridge/consume ") {
                        (404, json!({"ok": false, "code": "not_found"}))
                    } else {
                        let attempt_id = req["attempt_id"].as_str().unwrap().to_owned();
                        let instance = req["instance"].as_str().unwrap().to_owned();
                        let epoch = req["epoch"].as_u64().unwrap();
                        let pair_digest = req["pair_digest"].as_str().unwrap().to_owned();
                        let phase = req["phase"].as_str().unwrap_or("consume");
                        if phase == "consume" {
                            if let Some(existing) = guard.records.get(&instance).cloned() {
                                if epoch > existing.1 {
                                    let serial = existing.4 + 1;
                                    guard.records.insert(
                                        instance.clone(),
                                        (
                                            attempt_id.clone(),
                                            epoch,
                                            pair_digest.clone(),
                                            false,
                                            serial,
                                        ),
                                    );
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "outcome": "granted",
                                            "idempotent_replay": false,
                                            "serial": serial,
                                            "attempt_id": attempt_id,
                                            "instance": instance,
                                            "epoch": epoch,
                                            "pair_digest": pair_digest,
                                        }),
                                    )
                                } else if epoch < existing.1 {
                                    (
                                        409,
                                        json!({
                                            "ok": false,
                                            "outcome": "stale",
                                            "code": "upgrade_bridge_stale",
                                            "current_epoch": existing.1,
                                            "instance": instance,
                                        }),
                                    )
                                } else if !existing.3
                                    && existing.0 == attempt_id
                                    && existing.2 == pair_digest
                                {
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "outcome": "granted",
                                            "idempotent_replay": true,
                                            "serial": existing.4,
                                            "attempt_id": attempt_id,
                                            "instance": instance,
                                            "epoch": epoch,
                                            "pair_digest": pair_digest,
                                        }),
                                    )
                                } else {
                                    (
                                        409,
                                        json!({
                                            "ok": false,
                                            "outcome": "spent",
                                            "code": "upgrade_bridge_spent",
                                            "serial": existing.4,
                                            "attempt_id": existing.0,
                                            "instance": instance,
                                            "epoch": existing.1,
                                        }),
                                    )
                                }
                            } else {
                                guard.records.insert(
                                    instance.clone(),
                                    (attempt_id.clone(), epoch, pair_digest.clone(), false, 1),
                                );
                                (
                                    200,
                                    json!({
                                        "ok": true,
                                        "outcome": "granted",
                                        "idempotent_replay": false,
                                        "serial": 1,
                                        "attempt_id": attempt_id,
                                        "instance": instance,
                                        "epoch": epoch,
                                        "pair_digest": pair_digest,
                                    }),
                                )
                            }
                        } else {
                            // complete
                            let existing = guard.records.get(&instance).cloned().unwrap();
                            guard.records.insert(
                                instance.clone(),
                                (existing.0, existing.1, existing.2, true, existing.4),
                            );
                            (
                                200,
                                json!({
                                    "ok": true,
                                    "outcome": "spent",
                                    "idempotent_replay": false,
                                    "serial": existing.4,
                                    "attempt_id": attempt_id,
                                    "instance": instance,
                                    "epoch": epoch,
                                    "pair_digest": pair_digest,
                                }),
                            )
                        }
                    }
                };
                let body = serde_json::to_vec(&payload).unwrap();
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
                if payload.get("stop").and_then(Value::as_bool) == Some(true) {
                    break;
                }
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn edge_cas_client_enforces_consume_idempotent_reentry_complete_spent_and_stale() {
        let state = Arc::new(Mutex::new(CasState {
            records: HashMap::new(),
            auth_token: "sec_test_device".to_owned(),
            workstation: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
        }));
        let (origin, _handle) = spawn_fake_edge(state);
        let client = EdgeCasClient::new(
            Url::parse(&origin).unwrap(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            "sec_test_device".to_owned(),
        )
        .unwrap();
        let req = EdgeCasRequest {
            attempt_id: "upd-job-1".to_owned(),
            instance: "default".to_owned(),
            epoch: 12,
            pair_digest: "a".repeat(64),
        };
        assert_eq!(
            client.consume(&req).unwrap(),
            EdgeCasOutcome::Granted {
                serial: 1,
                idempotent_replay: false
            }
        );
        // Crash re-entry before completion returns same serial idempotently.
        assert_eq!(
            client.consume(&req).unwrap(),
            EdgeCasOutcome::Granted {
                serial: 1,
                idempotent_replay: true
            }
        );
        // Complete rejects wrong expected_serial and accepts matching serial.
        assert_eq!(
            client.complete(&req, 99).unwrap_err(),
            "edge CAS complete payload mismatched serial"
        );
        client.complete(&req, 1).unwrap();
        assert!(matches!(
            client.consume(&req).unwrap(),
            EdgeCasOutcome::Spent {
                serial: Some(1),
                ..
            }
        ));
        // Lower epoch returns Stale.
        let stale_req = EdgeCasRequest {
            epoch: 11,
            ..req.clone()
        };
        assert_eq!(
            client.consume(&stale_req).unwrap(),
            EdgeCasOutcome::Stale {
                current_epoch: Some(12)
            }
        );
        // Non-loopback http is rejected.
        assert!(
            EdgeCasClient::new(
                Url::parse("http://edge.example.invalid").unwrap(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
                "sec_test_device".to_owned(),
            )
            .is_err()
        );
    }

    #[test]
    fn edge_cas_from_paths_never_migrates_legacy_toml_when_config_json_absent() {
        let _guard = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!("h3-edge-cas-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.toml"),
            concat!(
                "[edge]\n",
                "link_upstream_origin = \"https://edge.example.invalid\"\n",
                "device_id = \"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\"\n",
            ),
        )
        .unwrap();
        let mut paths = RuntimePaths::discover().unwrap();
        paths.config_dir = root.clone();
        paths.config_file = root.join("config.json");
        let err = EdgeCasClient::from_paths(&paths).expect_err("must fail");
        assert!(matches!(err, EdgeCasInitError::Config(_)));
        assert!(!paths.config_file.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
