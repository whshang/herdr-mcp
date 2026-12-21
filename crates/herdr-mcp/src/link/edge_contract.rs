//! Edge `/health` runtime-contract probe for Rust Link soak/install.
//!
//! The Edge public MCP contract may evolve independently from the workstation
//! runtime execution contract. During an N/N-1 rollout, new Edges publish
//! `currentRuntimeContractEpoch` / `currentRuntimeContractHash` for the current
//! runtime while retaining `runtimeContractEpoch` / `runtimeContractHash` as
//! the frozen rollback view consumed by old Links. v0.4.2 Edges only publish
//! `contractEpoch` / `contractHash`, so parsing keeps each older pair as a
//! compatibility fallback but the current Link still requires the current
//! identity before it connects.

use crate::link::daemon::{
    LEGACY_EPOCH1_CONTRACT_HASH, PREVIOUS_PUBLIC_CONTRACT_EPOCH, PREVIOUS_PUBLIC_CONTRACT_HASH,
    PUBLIC_CONTRACT_EPOCH, PUBLIC_CONTRACT_HASH,
};

/// Snapshot from Edge `GET /health` (non-secret fields only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeHealthContract {
    pub service: Option<String>,
    pub contract_epoch: u64,
    pub contract_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeContractError {
    TransportUnavailable(String),
    Message(String),
}

impl EdgeContractError {
    pub fn is_transport_unavailable(&self) -> bool {
        matches!(self, Self::TransportUnavailable(_))
    }
}

impl std::fmt::Display for EdgeContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TransportUnavailable(message) => write!(f, "{message}"),
            Self::Message(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for EdgeContractError {}

/// Map a Link WSS base URL (`wss://host/ws`) to the Edge HTTPS health URL.
pub fn health_url_from_edge_ws(edge_ws_url: &str) -> Result<String, EdgeContractError> {
    let parsed = url::Url::parse(edge_ws_url).map_err(|_| {
        EdgeContractError::Message("HERDR_EDGE_URL must be a valid wss:// or ws:// URL".to_owned())
    })?;
    let scheme = match parsed.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => {
            return Err(EdgeContractError::Message(format!(
                "HERDR_EDGE_URL scheme must be wss:// or ws:// (got {other})"
            )));
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| EdgeContractError::Message("HERDR_EDGE_URL is missing a host".to_owned()))?;
    let port = match parsed.port() {
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    Ok(format!("{scheme}://{host}{port}/health"))
}

/// Parse Edge `/health` JSON into the runtime execution contract identity.
pub fn parse_edge_health_contract(body: &str) -> Result<EdgeHealthContract, EdgeContractError> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|error| {
        EdgeContractError::Message(format!("Edge /health returned non-JSON: {error}"))
    })?;
    let epoch = value
        .get("currentRuntimeContractEpoch")
        .or_else(|| value.get("runtimeContractEpoch"))
        .or_else(|| value.get("contractEpoch"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            EdgeContractError::Message(
                "Edge /health missing numeric currentRuntimeContractEpoch/runtimeContractEpoch/contractEpoch".to_owned(),
            )
        })?;
    let hash = value
        .get("currentRuntimeContractHash")
        .or_else(|| value.get("runtimeContractHash"))
        .or_else(|| value.get("contractHash"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            EdgeContractError::Message(
                "Edge /health missing currentRuntimeContractHash/runtimeContractHash/contractHash"
                    .to_owned(),
            )
        })?
        .to_owned();
    let service = value
        .get("service")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(EdgeHealthContract {
        service,
        contract_epoch: epoch,
        contract_hash: hash,
    })
}

/// Admission rule for the Edge `/health` preflight.
///
/// `/health` is only an admission gate and never the final compatibility proof.
/// A Link proceeds to the authenticated hello when the advertised runtime
/// identity is either its own current execution contract or the immediately
/// previous rollback baseline — the same window the Edge uses to accept a
/// workstation hello. This keeps a rolling Edge deployment from stranding Links
/// built before the current epoch, because the Edge publishes the
/// rollback-compatible identity in the field an older Link reads first.
///
/// A health result that only matches the previous baseline is deliberately NOT
/// treated as final: whether the Edge accepts the current epoch is decided by
/// the authenticated `hello_ack`, where `code=contract_mismatch` fails the Link
/// closed. An older Edge therefore cannot be mistaken for a current one.
pub fn rust_link_admits_edge_health_contract(contract: &EdgeHealthContract) -> bool {
    (contract.contract_epoch == PUBLIC_CONTRACT_EPOCH
        && contract.contract_hash == PUBLIC_CONTRACT_HASH)
        || (contract.contract_epoch == PREVIOUS_PUBLIC_CONTRACT_EPOCH
            && contract.contract_hash == PREVIOUS_PUBLIC_CONTRACT_HASH)
}

/// Human-readable refusal when the Edge health preflight does not admit the Link.
pub fn refuse_edge_for_rust_link(contract: &EdgeHealthContract) -> EdgeContractError {
    if contract.contract_epoch == 1 && contract.contract_hash == LEGACY_EPOCH1_CONTRACT_HASH {
        return EdgeContractError::Message(format!(
            "Edge runtime contract is still epoch 1 ({}); Rust link run requires runtime epoch {} ({}) or the previous rollback baseline {}. Point HERDR_EDGE_URL at a compatible Edge or deploy an Edge that accepts runtime epoch {}",
            contract.contract_hash,
            PUBLIC_CONTRACT_EPOCH,
            PUBLIC_CONTRACT_HASH,
            PREVIOUS_PUBLIC_CONTRACT_EPOCH,
            PUBLIC_CONTRACT_EPOCH
        ));
    }
    EdgeContractError::Message(format!(
        "Edge /health runtime contract epoch {} hash {} is outside the admission window (current epoch {} hash {}, previous epoch {} hash {}); the authenticated hello remains the final runtime-contract fence",
        contract.contract_epoch,
        contract.contract_hash,
        PUBLIC_CONTRACT_EPOCH,
        PUBLIC_CONTRACT_HASH,
        PREVIOUS_PUBLIC_CONTRACT_EPOCH,
        PREVIOUS_PUBLIC_CONTRACT_HASH
    ))
}

/// Fetch Edge `/health` and refuse when the published contract is not Rust-ready.
pub fn probe_edge_contract_for_rust_link(
    edge_ws_url: &str,
) -> Result<EdgeHealthContract, EdgeContractError> {
    let health_url = health_url_from_edge_ws(edge_ws_url)?;
    let body = fetch_health_body(&health_url)?;
    let contract = parse_edge_health_contract(&body)?;
    if rust_link_admits_edge_health_contract(&contract) {
        Ok(contract)
    } else {
        Err(refuse_edge_for_rust_link(&contract))
    }
}

/// Probe timeout for the pre-connection `/health` read; used for both connect
/// and the whole request so a stalled Edge can never block Link startup.
const HEALTH_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Read Edge `/health` in-process. Shelling out to a hard-coded `/usr/bin/curl`
/// failed on Windows (no such path), so the probe uses the crate's own HTTP
/// client: no executable discovery, no platform-specific path.
fn fetch_health_body(health_url: &str) -> Result<String, EdgeContractError> {
    let builder = super::proxy::apply_blocking_outbound_proxy(
        reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(HEALTH_PROBE_TIMEOUT)
            .timeout(HEALTH_PROBE_TIMEOUT),
    );
    let client = builder.build().map_err(|error| {
        EdgeContractError::TransportUnavailable(format!(
            "cannot build Edge /health probe client: {error}"
        ))
    })?;
    let response = client
        .get(health_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|error| {
            EdgeContractError::TransportUnavailable(format!("cannot probe Edge /health: {error}"))
        })?;
    // A non-2xx status means the HTTP endpoint was reachable but unhealthy or
    // protocol-incompatible. That evidence must never be bypassed by Relay.
    // DNS/connect/TLS/reset/timeout failures are transport-unavailable and may
    // defer the final contract fence to the authenticated Edge hello when a
    // signed Relay route exists.
    if !response.status().is_success() {
        return Err(EdgeContractError::Message(format!(
            "Edge /health probe failed for {health_url}: HTTP {}",
            response.status()
        )));
    }
    let body = response.bytes().map_err(|error| {
        EdgeContractError::TransportUnavailable(format!("cannot read Edge /health body: {error}"))
    })?;
    String::from_utf8(body.to_vec())
        .map_err(|_| EdgeContractError::Message("Edge /health returned non-UTF8 body".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_url_maps_wss_ws_base() {
        assert_eq!(
            health_url_from_edge_ws("wss://herdr-edge-prod.whshang.workers.dev/ws").unwrap(),
            "https://herdr-edge-prod.whshang.workers.dev/health"
        );
        assert_eq!(
            health_url_from_edge_ws("ws://127.0.0.1:8787/ws").unwrap(),
            "http://127.0.0.1:8787/health"
        );
    }

    #[test]
    fn parses_prod_shaped_health() {
        // A current Edge is admitted whether it publishes the current identity
        // or the rollback-compatible previous one in the field old Links read.
        for body in [
            r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":6,"contractHash":"sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e"}"#,
            r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":7,"contractHash":"sha256:public-v7","runtimeContractEpoch":2,"runtimeContractHash":"sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8","currentRuntimeContractEpoch":6,"currentRuntimeContractHash":"sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e"}"#,
        ] {
            let contract = parse_edge_health_contract(body).unwrap();
            assert!(
                rust_link_admits_edge_health_contract(&contract),
                "admitted: {body}"
            );
            assert_eq!(contract.service.as_deref(), Some("herdr-edge-prod"));
        }
    }

    /// Rolling rollback, Link side: a Link built before the current epoch reads
    /// `currentRuntimeContractEpoch` first, so the Edge must publish the
    /// rollback-compatible identity there or the deployed fleet is stranded the
    /// moment the Edge is deployed ahead of the runtime.
    #[test]
    fn rolling_rollback_edge_health_keeps_a_previous_epoch_link_admissible() {
        // A Link that still requires the previous epoch parses this new-Edge `/health` view
        // and finds exactly its own contract.
        let new_edge = r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":7,"contractHash":"sha256:public-v7","runtimeContractEpoch":2,"runtimeContractHash":"sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8","currentRuntimeContractEpoch":6,"currentRuntimeContractHash":"sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e"}"#;
        let contract = parse_edge_health_contract(new_edge).unwrap();
        assert_eq!(contract.contract_epoch, PREVIOUS_PUBLIC_CONTRACT_EPOCH);
        assert_eq!(contract.contract_hash, PREVIOUS_PUBLIC_CONTRACT_HASH);
        // A previous-epoch Link's exact-match rule passes against this view.
        assert!(
            contract.contract_epoch == PREVIOUS_PUBLIC_CONTRACT_EPOCH
                && contract.contract_hash == PREVIOUS_PUBLIC_CONTRACT_HASH
        );
        // The current Link treats the same view as admission-only, never as
        // proof that the Edge accepts the current epoch.
        assert!(rust_link_admits_edge_health_contract(&contract));
    }

    /// Rolling rollback, Edge side: a previous-epoch Edge advertises the same
    /// rollback-compatible view, so the current Link enters the hello; the
    /// authenticated hello is then the final fence and rejects it.
    #[test]
    fn rolling_rollback_previous_epoch_edge_is_admitted_then_fails_the_hello_fence() {
        let old_edge = r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":6,"contractHash":"sha256:public-v6","runtimeContractEpoch":2,"runtimeContractHash":"sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8","currentRuntimeContractEpoch":6,"currentRuntimeContractHash":"sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e"}"#;
        let contract = parse_edge_health_contract(old_edge).unwrap();
        assert!(
            rust_link_admits_edge_health_contract(&contract),
            "the previous baseline is admitted to the hello, not proven compatible"
        );
        assert_ne!(contract.contract_epoch, PUBLIC_CONTRACT_EPOCH);
        assert_ne!(contract.contract_hash, PUBLIC_CONTRACT_HASH);
        // Final fence: the Edge refuses the current-epoch hello, and the Link
        // classifies that refusal as fatal instead of downgrading.
        assert_eq!(
            crate::link::policy::classify_hello_ack_refusal(Some("contract_mismatch")),
            crate::link::policy::LinkDirective::Exit(
                crate::link::policy::LinkExitKind::ContractRejected
            )
        );
    }

    #[test]
    fn prefers_current_runtime_contract_over_legacy_rollback_fields() {
        let body = r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":7,"contractHash":"sha256:public-v7","runtimeContractEpoch":2,"runtimeContractHash":"sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8","currentRuntimeContractEpoch":7,"currentRuntimeContractHash":"sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1"}"#;
        let contract = parse_edge_health_contract(body).unwrap();
        assert!(rust_link_admits_edge_health_contract(&contract));
        assert_eq!(contract.contract_epoch, PUBLIC_CONTRACT_EPOCH);
        assert_eq!(contract.contract_hash, PUBLIC_CONTRACT_HASH);
    }

    #[test]
    fn refuses_edge_outside_the_admission_window() {
        // An Edge two epochs behind cannot accept the current hello, so it is
        // refused before any connection is attempted.
        let body = r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":6,"contractHash":"sha256:public-v6","runtimeContractEpoch":2,"runtimeContractHash":"sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8"}"#;
        let contract = parse_edge_health_contract(body).unwrap();
        assert!(!rust_link_admits_edge_health_contract(&contract));
        let err = refuse_edge_for_rust_link(&contract).to_string();
        assert!(err.contains("outside the admission window"));
        assert!(err.contains("authenticated hello remains the final"));
    }

    #[test]
    fn prefers_runtime_contract_when_public_contract_has_advanced() {
        let body = r#"{"ok":true,"service":"herdr-edge-prod","contractEpoch":7,"contractHash":"sha256:public-v7","runtimeContractEpoch":7,"runtimeContractHash":"sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1"}"#;
        let contract = parse_edge_health_contract(body).unwrap();
        assert!(rust_link_admits_edge_health_contract(&contract));
        assert_eq!(contract.contract_epoch, 7);
        assert_eq!(contract.contract_hash, PUBLIC_CONTRACT_HASH);
    }

    #[test]
    fn refuses_epoch1_dev_health() {
        let body = r#"{"ok":true,"service":"herdr-edge-dev","contractEpoch":1,"contractHash":"sha256:3f23083ae31b977dad21b1ec9d6919c49e1067a27f7b7eea7bdd021b54770c0d"}"#;
        let contract = parse_edge_health_contract(body).unwrap();
        assert!(!rust_link_admits_edge_health_contract(&contract));
        let err = refuse_edge_for_rust_link(&contract).to_string();
        assert!(err.contains("epoch 1"));
        assert!(err.contains("runtime epoch 7"));
        assert!(err.contains("compatible Edge"));
    }

    /// Main path of the error split: a reachable Edge that answers 503 is
    /// protocol evidence, so Relay deferral must not swallow it.
    #[test]
    fn reachable_edge_with_non_2xx_status_is_not_transport_unavailable() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let body = r#"{"ok":false}"#;
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        });

        let error = fetch_health_body(&format!("http://127.0.0.1:{}/health", address.port()))
            .expect_err("503 must fail the probe");
        assert!(matches!(error, EdgeContractError::Message(_)), "{error:?}");
        assert!(!error.is_transport_unavailable());
    }

    /// Key failure path: an unreachable Edge stays transport-unavailable so a
    /// qualified Relay route can defer the contract fence to the hello.
    #[test]
    fn refused_edge_connection_is_transport_unavailable() {
        let port: u16 = 1;

        let error = fetch_health_body(&format!("http://127.0.0.1:{port}/health"))
            .expect_err("a refused connection must fail the probe");
        assert!(error.is_transport_unavailable(), "{error:?}");
    }

    #[test]
    fn only_transport_unavailability_is_relay_deferable() {
        assert!(
            EdgeContractError::TransportUnavailable("reset".to_owned()).is_transport_unavailable()
        );
        assert!(
            !EdgeContractError::Message("epoch mismatch".to_owned()).is_transport_unavailable()
        );
    }

    #[test]
    fn loopback_health_probe_bypasses_ambient_proxy() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        struct RestoreEnv(&'static str, Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                unsafe {
                    match self.1.take() {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        let _guard = crate::test_env::lock();
        let _prev_http = RestoreEnv("HTTP_PROXY", std::env::var_os("HTTP_PROXY"));
        let _prev_https = RestoreEnv("HTTPS_PROXY", std::env::var_os("HTTPS_PROXY"));
        unsafe {
            std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9");
            std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9");
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 512];
            let _ = stream.read(&mut request);
            let body = r#"{"ok":true}"#;
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        });

        let body =
            fetch_health_body(&format!("http://127.0.0.1:{}/health", address.port())).unwrap();
        assert_eq!(body, r#"{"ok":true}"#);
        handle.join().unwrap();
    }
}
