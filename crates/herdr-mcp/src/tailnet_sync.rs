//! Link-side tailnet revocation snapshot sync and tailnet endpoint binding
//! publisher (1.5 P1 / A5c1, DG-1 option B).
//!
//! Security & ownership invariants:
//! - Runs ONLY inside the Link daemon (`link/daemon.rs`), using Link's already
//!   loaded device credential (`LinkDaemonConfig.link_token`). This module
//!   never calls `credential_store::load` and never logs or surfaces secrets.
//! - Calls ONLY two fixed Edge HTTPS routes:
//!   - `GET /devices/direct-tokens/sync` (60s ±5s jitter, bounded timeout,
//!     single-flight, completely independent of the Relay WSS connection)
//!   - `POST /devices/tailnet-binding` (publishes/renews verified `100.64.0.0/10`
//!     endpoint or withdraws with `endpoint: null`)
//! - Delivers ONLY the raw Edge-signed `ds1` envelope and `public_keys` map to
//!   the local runtime's loopback-only private route
//!   (`POST /internal/tailnet/revocation-sync`). Never passes bearer tokens,
//!   private keys, or `"verified"` booleans.
//! - Never modifies Relay Wire Protocol v1 (`RELAY_PROTOCOL_VERSION = 1`).

use crate::config::normalize_device_id;
use crate::mcp_http::{TAILNET_PRIVATE_REVOCATION_SYNC_PATH, TAILNET_PRIVATE_STATE_PATH};
use crate::tailnet_auth::{RevocationStateSummary, TailnetClock};
use crate::tailnet_localapi::{is_valid_tailnet_identifier, parse_tailnet_ipv4};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use url::Url;

pub const EDGE_DIRECT_TOKENS_SYNC_PATH: &str = "/devices/direct-tokens/sync";
pub const EDGE_TAILNET_BINDING_PATH: &str = "/devices/tailnet-binding";
#[cfg_attr(not(test), allow(dead_code))]
pub const WORKSTATION_HEADER: &str = crate::device_auth::WORKSTATION_HEADER;

pub const TAILNET_SYNC_BASE_INTERVAL_MS: u64 = 60_000;
pub const TAILNET_SYNC_JITTER_MS: u64 = 5_000;
pub const TAILNET_STATE_POLL_INTERVAL_MS: u64 = 5_000;
pub const TAILNET_ON_DEMAND_REFRESH_MIN_INTERVAL_MS: u64 = 5_000;
pub const TAILNET_EDGE_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const TAILNET_RUNTIME_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
pub const TAILNET_SHUTDOWN_WITHDRAW_TIMEOUT: Duration = Duration::from_secs(2);
pub const TAILNET_FINAL_REVOCATION_SYNC_TIMEOUT: Duration = Duration::from_secs(5);
pub const TAILNET_BINDING_TTL_SECONDS: u64 = 600;
const MAX_SYNC_RESPONSE_BYTES: usize = 256 * 1024;

/// Compute the next revocation sync interval in milliseconds:
/// `60_000 ± 5_000 ms` (`[55_000, 65_000]`) from a `[0.0, 1.0]` sample.
pub fn compute_next_sync_interval_ms(rng_sample: f64) -> u64 {
    let clamped = if rng_sample.is_finite() {
        rng_sample.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let offset = ((clamped * 2.0 - 1.0) * TAILNET_SYNC_JITTER_MS as f64).round() as i64;
    let total = (TAILNET_SYNC_BASE_INTERVAL_MS as i64 + offset).clamp(
        (TAILNET_SYNC_BASE_INTERVAL_MS - TAILNET_SYNC_JITTER_MS) as i64,
        (TAILNET_SYNC_BASE_INTERVAL_MS + TAILNET_SYNC_JITTER_MS) as i64,
    );
    total as u64
}

/// Derive the fixed Edge HTTP(S) origin from `link_upstream_origin` (if set)
/// or `edge_ws_url` (`wss://` -> `https://`, `ws://` -> `http://`).
/// Strips any path, query, or fragment and rejects embedded credentials.
pub fn derive_edge_http_origin(
    edge_ws_url: &str,
    link_upstream_origin: Option<&str>,
) -> Result<Url, String> {
    let candidate = link_upstream_origin
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| edge_ws_url.trim());
    let parsed =
        Url::parse(candidate).map_err(|_| "tailnet sync: invalid Edge origin URL".to_owned())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("tailnet sync: Edge origin URL must not contain credentials".to_owned());
    }
    let scheme = match parsed.scheme() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        other => {
            return Err(format!(
                "tailnet sync: unsupported Edge origin scheme '{other}'"
            ));
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "tailnet sync: Edge origin URL is missing a host".to_owned())?;
    let port_suffix = match parsed.port() {
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    let host_formatted = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Url::parse(&format!("{scheme}://{host_formatted}{port_suffix}"))
        .map_err(|_| "tailnet sync: failed to normalize Edge origin URL".to_owned())
}

/// Derive the loopback-only HTTP origin for the local runtime's private entry
/// from an endpoint like `http://127.0.0.1:8772/mcp`.
pub fn derive_loopback_runtime_origin(runtime_endpoint: &str) -> Result<Url, String> {
    let parsed = Url::parse(runtime_endpoint.trim())
        .map_err(|_| "tailnet sync: invalid local runtime endpoint URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("tailnet sync: local runtime endpoint must use http or https".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("tailnet sync: local runtime endpoint must not contain credentials".to_owned());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "tailnet sync: local runtime endpoint is missing a host".to_owned())?;
    if !is_loopback_host(host) {
        return Err("tailnet sync: refusing non-loopback local runtime endpoint".to_owned());
    }
    let port_suffix = match parsed.port() {
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    let host_formatted = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Url::parse(&format!(
        "{}://{host_formatted}{port_suffix}",
        parsed.scheme()
    ))
    .map_err(|_| "tailnet sync: failed to normalize local runtime origin".to_owned())
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim_matches(|ch| ch == '[' || ch == ']');
    normalized.eq_ignore_ascii_case("localhost")
        || normalized
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailnetSyncError {
    Config(String),
    EdgeUnreachable,
    EdgeHttp { status: u16, code: Option<String> },
    EdgeMalformedResponse,
    RuntimeUnreachable,
    RuntimeHttp { status: u16, code: Option<String> },
    RuntimeMalformedResponse,
}

impl std::fmt::Display for TailnetSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "config error: {msg}"),
            Self::EdgeUnreachable => write!(f, "Edge HTTPS unreachable or timed out"),
            Self::EdgeHttp { status, code } => write!(
                f,
                "Edge HTTP {status} ({})",
                code.as_deref().unwrap_or("unknown")
            ),
            Self::EdgeMalformedResponse => write!(f, "Edge returned malformed JSON response"),
            Self::RuntimeUnreachable => write!(f, "local runtime unreachable or timed out"),
            Self::RuntimeHttp { status, code } => write!(
                f,
                "local runtime HTTP {status} ({})",
                code.as_deref().unwrap_or("unknown")
            ),
            Self::RuntimeMalformedResponse => {
                write!(f, "local runtime returned malformed JSON response")
            }
        }
    }
}

/// Raw Edge `GET /devices/direct-tokens/sync` payload forwarded to runtime.
/// Intentionally drops the unsigned `snapshot` field — Link never parses or
/// asserts validity of the revocation snapshot (DG-1 option B).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EdgeRevocationSyncEnvelope {
    pub ok: bool,
    pub snapshot_envelope: String,
    pub public_keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailnetBindingEndpoint {
    pub ip: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailnetBindingPublishRequest {
    pub device_id: String,
    pub tailnet_node_stable_id: String,
    pub tailnet_user_id: String,
    pub endpoint: TailnetBindingEndpoint,
    pub runtime_generation: String,
    pub instance: String,
    pub ttl_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TailnetBindingWithdrawRequest {
    device_id: String,
    endpoint: Option<TailnetBindingEndpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RuntimeTailnetStatusView {
    pub enabled: bool,
    pub state: String,
    #[serde(default)]
    pub endpoint_ip: Option<String>,
    #[serde(default)]
    pub endpoint_port: Option<u16>,
    #[serde(default)]
    pub node_stable_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RuntimeTailnetStateView {
    pub ok: bool,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub runtime_generation: Option<String>,
    pub instance: String,
    pub tailnet: RuntimeTailnetStatusView,
    #[serde(default)]
    pub revocation: Option<RevocationStateSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RuntimeSyncDeliveryResponse {
    pub ok: bool,
    pub target_device_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedBindingKey {
    ip: String,
    port: u16,
    node_stable_id: String,
    user_id: String,
    runtime_generation: String,
    instance: String,
    published_at_mono_ms: u64,
}

impl PublishedBindingKey {
    fn same_target(&self, other: &Self) -> bool {
        self.ip == other.ip
            && self.port == other.port
            && self.node_stable_id == other.node_stable_id
            && self.user_id == other.user_id
            && self.runtime_generation == other.runtime_generation
            && self.instance == other.instance
    }
}

/// Fixed-route Edge HTTPS client owned by Link (DG-1 option B).
/// Only ever calls `GET /devices/direct-tokens/sync` and `POST /devices/tailnet-binding`.
struct EdgeTailnetClient {
    origin: Url,
    workstation_id: String,
    device_auth: crate::device_auth::DeviceAuthMaterial,
    client: reqwest::Client,
}

impl EdgeTailnetClient {
    fn new(
        origin: Url,
        workstation_id: String,
        device_auth: crate::device_auth::DeviceAuthMaterial,
        timeout: Duration,
    ) -> Result<Self, TailnetSyncError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout)
            .timeout(timeout)
            .build()
            .map_err(|_| TailnetSyncError::Config("cannot build Edge HTTP client".to_owned()))?;
        Ok(Self {
            origin,
            workstation_id,
            device_auth,
            client,
        })
    }

    fn fixed_url(&self, path: &str) -> Result<Url, TailnetSyncError> {
        self.origin
            .join(path)
            .map_err(|_| TailnetSyncError::Config("cannot build fixed Edge route URL".to_owned()))
    }

    async fn fetch_revocation_sync(&self) -> Result<EdgeRevocationSyncEnvelope, TailnetSyncError> {
        let url = self.fixed_url(EDGE_DIRECT_TOKENS_SYNC_PATH)?;
        let request = crate::device_auth::apply_async_device_auth(
            self.client.get(url),
            &self.device_auth,
            crate::device_auth::DeviceHttpAuthRequest {
                workstation_id: Some(&self.workstation_id),
                json_content_type: false,
            },
        )
        .map_err(|_| TailnetSyncError::Config("invalid Link credential header".to_owned()))?
        .header(ACCEPT, "application/json");
        let response = request
            .send()
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;

        let (status, bytes) = read_bounded_bytes(response, MAX_SYNC_RESPONSE_BYTES)
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;
        if status != 200 {
            let code = extract_json_code(&bytes);
            return Err(TailnetSyncError::EdgeHttp { status, code });
        }
        let parsed: EdgeRevocationSyncEnvelope =
            serde_json::from_slice(&bytes).map_err(|_| TailnetSyncError::EdgeMalformedResponse)?;
        if !parsed.ok || parsed.snapshot_envelope.trim().is_empty() || parsed.public_keys.is_empty()
        {
            return Err(TailnetSyncError::EdgeMalformedResponse);
        }
        Ok(parsed)
    }

    async fn publish_tailnet_binding(
        &self,
        request: &TailnetBindingPublishRequest,
    ) -> Result<(), TailnetSyncError> {
        // Re-validate tailnet IPv4 (100.64.0.0/10) and port on the Link side before posting (§4.2).
        if parse_tailnet_ipv4(&request.endpoint.ip).is_none() || request.endpoint.port == 0 {
            return Err(TailnetSyncError::Config(
                "refusing to publish non-tailnet endpoint".to_owned(),
            ));
        }
        let url = self.fixed_url(EDGE_TAILNET_BINDING_PATH)?;
        let body = serde_json::to_vec(request)
            .map_err(|_| TailnetSyncError::Config("cannot serialize tailnet binding".to_owned()))?;
        let request = crate::device_auth::apply_async_device_auth(
            self.client.post(url),
            &self.device_auth,
            crate::device_auth::DeviceHttpAuthRequest {
                workstation_id: Some(&self.workstation_id),
                json_content_type: true,
            },
        )
        .map_err(|_| TailnetSyncError::Config("invalid Link credential header".to_owned()))?
        .header(ACCEPT, "application/json")
        .body(body);
        let response = request
            .send()
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;

        let (status, bytes) = read_bounded_bytes(response, MAX_SYNC_RESPONSE_BYTES)
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;
        if status != 200 {
            let code = extract_json_code(&bytes);
            return Err(TailnetSyncError::EdgeHttp { status, code });
        }
        Ok(())
    }

    async fn withdraw_tailnet_binding(&self) -> Result<(), TailnetSyncError> {
        let url = self.fixed_url(EDGE_TAILNET_BINDING_PATH)?;
        let body = serde_json::to_vec(&TailnetBindingWithdrawRequest {
            device_id: self.workstation_id.clone(),
            endpoint: None,
        })
        .map_err(|_| TailnetSyncError::Config("cannot serialize binding withdraw".to_owned()))?;
        let request = crate::device_auth::apply_async_device_auth(
            self.client.post(url),
            &self.device_auth,
            crate::device_auth::DeviceHttpAuthRequest {
                workstation_id: Some(&self.workstation_id),
                json_content_type: true,
            },
        )
        .map_err(|_| TailnetSyncError::Config("invalid Link credential header".to_owned()))?
        .header(ACCEPT, "application/json")
        .body(body);
        let response = request
            .send()
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;

        let (status, bytes) = read_bounded_bytes(response, MAX_SYNC_RESPONSE_BYTES)
            .await
            .map_err(|_| TailnetSyncError::EdgeUnreachable)?;
        if status == 200 {
            return Ok(());
        }
        let code = extract_json_code(&bytes);
        // Revoked/suspended devices already had their Edge binding cleared atomically on revoke.
        if status == 403 && matches!(code.as_deref(), Some("device_revoked" | "device_suspended")) {
            return Ok(());
        }
        Err(TailnetSyncError::EdgeHttp { status, code })
    }
}

/// Loopback-only client used by Link to talk to the local runtime's private
/// tailnet control routes (`GET /internal/tailnet/state` and
/// `POST /internal/tailnet/revocation-sync`).
struct RuntimeTailnetPrivateClient {
    runtime_token: String,
    client: reqwest::Client,
}

impl RuntimeTailnetPrivateClient {
    fn new(runtime_token: String, timeout: Duration) -> Result<Self, TailnetSyncError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout)
            .timeout(timeout)
            .build()
            .map_err(|_| TailnetSyncError::Config("cannot build runtime HTTP client".to_owned()))?;
        Ok(Self {
            runtime_token,
            client,
        })
    }

    fn auth_header(&self) -> Result<HeaderValue, TailnetSyncError> {
        HeaderValue::from_str(&format!("Bearer {}", self.runtime_token))
            .map_err(|_| TailnetSyncError::Config("invalid runtime bearer header".to_owned()))
    }

    async fn fetch_state(
        &self,
        runtime_endpoint: &str,
    ) -> Result<RuntimeTailnetStateView, TailnetSyncError> {
        let origin =
            derive_loopback_runtime_origin(runtime_endpoint).map_err(TailnetSyncError::Config)?;
        let url = origin
            .join(TAILNET_PRIVATE_STATE_PATH)
            .map_err(|_| TailnetSyncError::Config("invalid runtime state URL".to_owned()))?;
        let response = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| TailnetSyncError::RuntimeUnreachable)?;

        let (status, bytes) = read_bounded_bytes(response, MAX_SYNC_RESPONSE_BYTES)
            .await
            .map_err(|_| TailnetSyncError::RuntimeUnreachable)?;
        if status != 200 {
            let code = extract_json_code(&bytes);
            return Err(TailnetSyncError::RuntimeHttp { status, code });
        }
        let parsed: RuntimeTailnetStateView = serde_json::from_slice(&bytes)
            .map_err(|_| TailnetSyncError::RuntimeMalformedResponse)?;
        if !parsed.ok {
            return Err(TailnetSyncError::RuntimeMalformedResponse);
        }
        Ok(parsed)
    }

    async fn deliver_revocation_snapshot(
        &self,
        runtime_endpoint: &str,
        snapshot_envelope: &str,
        public_keys: &BTreeMap<String, String>,
    ) -> Result<RuntimeSyncDeliveryResponse, TailnetSyncError> {
        let origin =
            derive_loopback_runtime_origin(runtime_endpoint).map_err(TailnetSyncError::Config)?;
        let url = origin
            .join(TAILNET_PRIVATE_REVOCATION_SYNC_PATH)
            .map_err(|_| TailnetSyncError::Config("invalid runtime sync URL".to_owned()))?;
        #[derive(Serialize)]
        struct DeliveryPayload<'a> {
            snapshot_envelope: &'a str,
            public_keys: &'a BTreeMap<String, String>,
        }
        let body = serde_json::to_vec(&DeliveryPayload {
            snapshot_envelope,
            public_keys,
        })
        .map_err(|_| TailnetSyncError::Config("cannot serialize sync delivery".to_owned()))?;
        let response = self
            .client
            .post(url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| TailnetSyncError::RuntimeUnreachable)?;

        let (status, bytes) = read_bounded_bytes(response, MAX_SYNC_RESPONSE_BYTES)
            .await
            .map_err(|_| TailnetSyncError::RuntimeUnreachable)?;
        if status != 200 {
            let code = extract_json_code(&bytes);
            return Err(TailnetSyncError::RuntimeHttp { status, code });
        }
        let parsed: RuntimeSyncDeliveryResponse = serde_json::from_slice(&bytes)
            .map_err(|_| TailnetSyncError::RuntimeMalformedResponse)?;
        if !parsed.ok {
            return Err(TailnetSyncError::RuntimeMalformedResponse);
        }
        Ok(parsed)
    }
}

async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<(u16, Vec<u8>), ()> {
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

fn extract_json_code(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|value| {
            value
                .get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
}

/// Injectable async timer so the 60s / 5s sync loop can be driven by a
/// deterministic virtual clock in tests with zero real sleeps.
pub trait TailnetSyncTimer: Send + Sync {
    fn sleep_ms(
        &self,
        duration_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

pub struct TokioSyncTimer;

impl TailnetSyncTimer for TokioSyncTimer {
    fn sleep_ms(
        &self,
        duration_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(Duration::from_millis(duration_ms)))
    }
}

/// Returns `(active_loopback_endpoint, fallback_runtime_generation)`.
pub type RuntimeEndpointResolver = Arc<dyn Fn() -> (String, Option<String>) + Send + Sync>;

pub struct TailnetSyncConfig {
    pub edge_origin: Url,
    pub workstation_id: String,
    pub device_auth: crate::device_auth::DeviceAuthMaterial,
    pub runtime_token: String,
    pub runtime_endpoint_resolver: RuntimeEndpointResolver,
    pub clock: Arc<dyn TailnetClock>,
    pub timer: Arc<dyn TailnetSyncTimer>,
    pub rng_sample: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub edge_timeout: Duration,
    pub runtime_timeout: Duration,
    pub binding_ttl_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStepOutcome {
    SkippedInFlight,
    TailnetDisabled,
    Completed {
        snapshot_synced: bool,
        binding_action: BindingAction,
    },
    Error(TailnetSyncError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingAction {
    None,
    Published,
    Withdrawn,
}

struct SyncScheduleState {
    last_sync_attempt_mono_ms: Option<u64>,
    next_sync_delay_ms: u64,
    last_on_demand_refresh_mono_ms: Option<u64>,
    published_binding: Option<PublishedBindingKey>,
    last_error_summary: Option<String>,
}

/// Independent Link-side worker that:
/// 1. Pulls `GET /devices/direct-tokens/sync` over HTTPS every 60s (±5s jitter,
///    bounded timeout, single-flight), completely independent of WSS, and
///    delivers the raw `ds1` envelope + public keys to the local runtime's
///    loopback-private entry immediately.
/// 2. Reads the local runtime's loopback-verified tailnet state and performs
///    `POST /devices/tailnet-binding` (publish, renew, or `endpoint: null`
///    withdrawal on stop/disconnect/revocation/shutdown).
pub struct TailnetSyncWorker {
    edge: EdgeTailnetClient,
    runtime: RuntimeTailnetPrivateClient,
    workstation_id: String,
    runtime_endpoint_resolver: RuntimeEndpointResolver,
    clock: Arc<dyn TailnetClock>,
    timer: Arc<dyn TailnetSyncTimer>,
    rng_sample: Arc<dyn Fn() -> f64 + Send + Sync>,
    binding_ttl_seconds: u64,
    in_flight: Arc<Mutex<()>>,
    state: Mutex<SyncScheduleState>,
}

impl TailnetSyncWorker {
    pub fn new(config: TailnetSyncConfig) -> Result<Self, TailnetSyncError> {
        let canonical_device_id = normalize_device_id(&config.workstation_id).map_err(|err| {
            TailnetSyncError::Config(format!("invalid workstation device id: {err}"))
        })?;
        let edge = EdgeTailnetClient::new(
            config.edge_origin,
            canonical_device_id.clone(),
            config.device_auth,
            config.edge_timeout,
        )?;
        let runtime =
            RuntimeTailnetPrivateClient::new(config.runtime_token, config.runtime_timeout)?;
        let initial_delay = compute_next_sync_interval_ms((config.rng_sample)());
        Ok(Self {
            edge,
            runtime,
            workstation_id: canonical_device_id,
            runtime_endpoint_resolver: config.runtime_endpoint_resolver,
            clock: config.clock,
            timer: config.timer,
            rng_sample: config.rng_sample,
            binding_ttl_seconds: config.binding_ttl_seconds.max(60),
            in_flight: Arc::new(Mutex::new(())),
            state: Mutex::new(SyncScheduleState {
                last_sync_attempt_mono_ms: None,
                next_sync_delay_ms: initial_delay,
                last_on_demand_refresh_mono_ms: None,
                published_binding: None,
                last_error_summary: None,
            }),
        })
    }

    /// Execute one single-flight tick: inspect local runtime tailnet state,
    /// pull+deliver revocation snapshot when due (startup, 60s±5s cadence, or
    /// rate-limited on-demand refresh), and publish/renew/withdraw Edge
    /// tailnet binding as needed.
    pub async fn tick_once(&self) -> SyncStepOutcome {
        let Ok(_flight_guard) = self.in_flight.try_lock() else {
            return SyncStepOutcome::SkippedInFlight;
        };
        let now_mono = self.clock.monotonic_ms();
        let (runtime_endpoint, fallback_generation) = (self.runtime_endpoint_resolver)();

        let runtime_state = match self.runtime.fetch_state(&runtime_endpoint).await {
            Ok(state) => state,
            Err(err) => {
                // If we had an active binding and runtime disappeared, attempt best-effort
                // withdrawal so callers do not attempt a dead endpoint.
                let had_binding = self.state.lock().await.published_binding.is_some();
                if had_binding
                    && matches!(err, TailnetSyncError::RuntimeUnreachable)
                    && self.edge.withdraw_tailnet_binding().await.is_ok()
                {
                    self.state.lock().await.published_binding = None;
                }
                self.record_error(&err).await;
                return SyncStepOutcome::Error(err);
            }
        };

        if !runtime_state.tailnet.enabled {
            let binding_action = self.withdraw_if_published().await;
            self.clear_error().await;
            return if binding_action == BindingAction::None {
                SyncStepOutcome::TailnetDisabled
            } else {
                SyncStepOutcome::Completed {
                    snapshot_synced: false,
                    binding_action,
                }
            };
        }

        // Determine whether a revocation snapshot pull is due.
        let (periodic_due, on_demand_due) = {
            let guard = self.state.lock().await;
            let periodic = match guard.last_sync_attempt_mono_ms {
                None => true,
                Some(last) => now_mono.saturating_sub(last) >= guard.next_sync_delay_ms,
            };
            let refresh_requested = runtime_state
                .revocation
                .as_ref()
                .is_some_and(|summary| summary.refresh_requested);
            let on_demand = refresh_requested
                && guard.last_on_demand_refresh_mono_ms.is_none_or(|prev| {
                    now_mono.saturating_sub(prev) >= TAILNET_ON_DEMAND_REFRESH_MIN_INTERVAL_MS
                });
            (periodic, on_demand)
        };

        let mut snapshot_synced = false;
        let mut snapshot_reported_revoked = runtime_state
            .revocation
            .as_ref()
            .is_some_and(|summary| summary.target_device_active == Some(false));

        if periodic_due || on_demand_due {
            match self.pull_and_deliver_snapshot(&runtime_endpoint).await {
                Ok(delivery) => {
                    snapshot_synced = true;
                    if !delivery.target_device_active {
                        snapshot_reported_revoked = true;
                    }
                    let next_delay = compute_next_sync_interval_ms((self.rng_sample)());
                    let mut guard = self.state.lock().await;
                    guard.last_sync_attempt_mono_ms = Some(now_mono);
                    guard.next_sync_delay_ms = next_delay;
                    if on_demand_due {
                        guard.last_on_demand_refresh_mono_ms = Some(now_mono);
                    }
                    guard.last_error_summary = None;
                }
                Err(err) => {
                    // Advance schedule timestamp so transient failures respect the
                    // bounded 60s cadence instead of spinning hot; on-demand still
                    // respects its 5s rate limit.
                    let next_delay = compute_next_sync_interval_ms((self.rng_sample)());
                    let mut guard = self.state.lock().await;
                    guard.last_sync_attempt_mono_ms = Some(now_mono);
                    guard.next_sync_delay_ms = next_delay;
                    if on_demand_due {
                        guard.last_on_demand_refresh_mono_ms = Some(now_mono);
                    }
                    drop(guard);
                    self.record_error(&err).await;
                }
            }
        }

        let binding_action = self
            .reconcile_binding(
                &runtime_state,
                fallback_generation.as_deref(),
                snapshot_reported_revoked,
                periodic_due,
                now_mono,
            )
            .await;

        SyncStepOutcome::Completed {
            snapshot_synced,
            binding_action,
        }
    }

    async fn pull_and_deliver_snapshot(
        &self,
        runtime_endpoint: &str,
    ) -> Result<RuntimeSyncDeliveryResponse, TailnetSyncError> {
        let fetched = self.edge.fetch_revocation_sync().await?;
        // Deliver immediately after Edge issuance so runtime's 60s `issued_at_ms`
        // clock-skew window is always satisfied.
        self.runtime
            .deliver_revocation_snapshot(
                runtime_endpoint,
                &fetched.snapshot_envelope,
                &fetched.public_keys,
            )
            .await
    }

    async fn reconcile_binding(
        &self,
        runtime_state: &RuntimeTailnetStateView,
        fallback_generation: Option<&str>,
        device_revoked: bool,
        periodic_due: bool,
        now_mono: u64,
    ) -> BindingAction {
        if device_revoked || runtime_state.tailnet.state != "listening" {
            return self.withdraw_if_published().await;
        }

        // Fail closed if runtime claims a different device_id than Link's enrolled credential.
        if let Some(ref runtime_dev) = runtime_state.device_id
            && normalize_device_id(runtime_dev).ok().as_deref()
                != Some(self.workstation_id.as_str())
        {
            return self.withdraw_if_published().await;
        }

        let Some(ref endpoint_ip) = runtime_state.tailnet.endpoint_ip else {
            return self.withdraw_if_published().await;
        };
        let Some(endpoint_port) = runtime_state.tailnet.endpoint_port.filter(|p| *p > 0) else {
            return self.withdraw_if_published().await;
        };
        if parse_tailnet_ipv4(endpoint_ip).is_none() {
            return self.withdraw_if_published().await;
        }
        let Some(ref node_stable_id) = runtime_state.tailnet.node_stable_id else {
            return self.withdraw_if_published().await;
        };
        let Some(ref user_id) = runtime_state.tailnet.user_id else {
            return self.withdraw_if_published().await;
        };
        if !is_valid_tailnet_identifier(node_stable_id) || !is_valid_tailnet_identifier(user_id) {
            return self.withdraw_if_published().await;
        }

        let runtime_generation = runtime_state
            .runtime_generation
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| fallback_generation.map(str::trim).filter(|v| !v.is_empty()));
        let Some(runtime_generation) = runtime_generation else {
            return BindingAction::None;
        };
        let instance = runtime_state.instance.trim();
        if instance.is_empty() {
            return BindingAction::None;
        }

        let candidate = PublishedBindingKey {
            ip: endpoint_ip.clone(),
            port: endpoint_port,
            node_stable_id: node_stable_id.clone(),
            user_id: user_id.clone(),
            runtime_generation: runtime_generation.to_owned(),
            instance: instance.to_owned(),
            published_at_mono_ms: now_mono,
        };

        let should_publish = {
            let guard = self.state.lock().await;
            match guard.published_binding.as_ref() {
                None => true,
                Some(prev) => {
                    !prev.same_target(&candidate)
                        || periodic_due
                        || now_mono.saturating_sub(prev.published_at_mono_ms)
                            >= TAILNET_SYNC_BASE_INTERVAL_MS
                }
            }
        };

        if !should_publish {
            return BindingAction::None;
        }

        let publish_req = TailnetBindingPublishRequest {
            device_id: self.workstation_id.clone(),
            tailnet_node_stable_id: candidate.node_stable_id.clone(),
            tailnet_user_id: candidate.user_id.clone(),
            endpoint: TailnetBindingEndpoint {
                ip: candidate.ip.clone(),
                port: candidate.port,
            },
            runtime_generation: candidate.runtime_generation.clone(),
            instance: candidate.instance.clone(),
            ttl_seconds: self.binding_ttl_seconds,
        };
        match self.edge.publish_tailnet_binding(&publish_req).await {
            Ok(()) => {
                self.state.lock().await.published_binding = Some(candidate);
                BindingAction::Published
            }
            Err(err) => {
                self.record_error(&err).await;
                BindingAction::None
            }
        }
    }

    async fn withdraw_if_published(&self) -> BindingAction {
        let has_binding = self.state.lock().await.published_binding.is_some();
        if !has_binding {
            return BindingAction::None;
        }
        match self.edge.withdraw_tailnet_binding().await {
            Ok(()) => {
                self.state.lock().await.published_binding = None;
                BindingAction::Withdrawn
            }
            Err(err) => {
                self.record_error(&err).await;
                BindingAction::None
            }
        }
    }

    /// Execute one bounded final revocation snapshot pull from Edge and deliver
    /// it to the local runtime before Link shuts down on terminal revocation
    /// (`LinkExitKind::AuthRejected`).
    ///
    /// Edge's `GET /devices/direct-tokens/sync` explicitly accepts a revoked or
    /// suspended device's stored credential (`allow_inactive: true`) to return
    /// its signed `ds1` denial envelope (`target_device_active: false`), and
    /// `DeviceRegistryDO` commits revocation before `WorkstationDO` closes the
    /// WSS with `4401`. Forwarding only the Edge-signed envelope preserves DG-1
    /// option B (signature verification + monotonic `revocation_seq` floor) and
    /// avoids introducing an unsigned local override. On any failure or timeout,
    /// nothing is posted to the local runtime, so admission freshness is never
    /// extended and the runtime still fails closed within its <=5-minute window.
    pub async fn final_revocation_sync(&self, timeout: Duration) -> SyncStepOutcome {
        match tokio::time::timeout(timeout, self.final_revocation_sync_inner()).await {
            Ok(outcome) => outcome,
            Err(_) => {
                let err = TailnetSyncError::EdgeUnreachable;
                self.record_error(&err).await;
                SyncStepOutcome::Error(err)
            }
        }
    }

    async fn final_revocation_sync_inner(&self) -> SyncStepOutcome {
        let _flight_guard = self.in_flight.lock().await;
        let (runtime_endpoint, _fallback_generation) = (self.runtime_endpoint_resolver)();

        let runtime_state = match self.runtime.fetch_state(&runtime_endpoint).await {
            Ok(state) => state,
            Err(err) => {
                self.record_error(&err).await;
                return SyncStepOutcome::Error(err);
            }
        };
        if !runtime_state.tailnet.enabled {
            return SyncStepOutcome::TailnetDisabled;
        }
        if runtime_state
            .revocation
            .as_ref()
            .is_some_and(|summary| summary.target_device_active == Some(false))
        {
            self.state.lock().await.published_binding = None;
            return SyncStepOutcome::Completed {
                snapshot_synced: false,
                binding_action: BindingAction::None,
            };
        }

        match self.pull_and_deliver_snapshot(&runtime_endpoint).await {
            Ok(delivery) => {
                let binding_action = if !delivery.target_device_active {
                    // Revoked/suspended devices already had their Edge binding cleared
                    // atomically on revoke.
                    self.state.lock().await.published_binding = None;
                    BindingAction::None
                } else {
                    self.withdraw_if_published().await
                };
                self.clear_error().await;
                SyncStepOutcome::Completed {
                    snapshot_synced: true,
                    binding_action,
                }
            }
            Err(err) => {
                self.record_error(&err).await;
                SyncStepOutcome::Error(err)
            }
        }
    }

    /// Graceful shutdown withdrawal: if a tailnet endpoint binding was published,
    /// send a bounded best-effort `endpoint: null` withdrawal before exiting.
    pub async fn shutdown_withdraw(&self) -> BindingAction {
        let Ok(_flight_guard) = self.in_flight.try_lock() else {
            return BindingAction::None;
        };
        match tokio::time::timeout(
            TAILNET_SHUTDOWN_WITHDRAW_TIMEOUT,
            self.withdraw_if_published(),
        )
        .await
        {
            Ok(action) => action,
            Err(_) => BindingAction::None,
        }
    }

    async fn next_sleep_ms(&self) -> u64 {
        let now_mono = self.clock.monotonic_ms();
        let guard = self.state.lock().await;
        let remaining_sync_ms = match guard.last_sync_attempt_mono_ms {
            None => TAILNET_STATE_POLL_INTERVAL_MS,
            Some(last) => guard
                .next_sync_delay_ms
                .saturating_sub(now_mono.saturating_sub(last)),
        };
        remaining_sync_ms.clamp(1, TAILNET_STATE_POLL_INTERVAL_MS)
    }

    async fn record_error(&self, err: &TailnetSyncError) {
        let summary = err.to_string();
        let mut guard = self.state.lock().await;
        if guard.last_error_summary.as_deref() != Some(summary.as_str()) {
            let _ = writeln!(io::stderr(), "[herdr-link-tailnet-sync] warn {summary}");
            guard.last_error_summary = Some(summary);
        }
    }

    async fn clear_error(&self) {
        self.state.lock().await.last_error_summary = None;
    }

    /// Run the independent Link tailnet sync + binding loop until `stop_rx`
    /// signals `true`, then perform bounded best-effort binding withdrawal.
    pub async fn run(self: Arc<Self>, mut stop_rx: watch::Receiver<bool>) {
        loop {
            if *stop_rx.borrow() {
                break;
            }
            let _ = self.tick_once().await;
            let delay_ms = self.next_sleep_ms().await;
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = self.timer.sleep_ms(delay_ms) => {}
            }
        }
        let _ = self.shutdown_withdraw().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_http::{
        IsolatedTailnetRuntimeForSyncTest, TAILNET_PRIVATE_REVOCATION_SYNC_PATH,
        TAILNET_PRIVATE_STATE_PATH,
    };
    use crate::tailnet_auth::test_support::{FakeTailnetClock, TestEd25519Keypair};
    use crate::tailnet_auth::{
        DIRECT_REVOCATION_SNAPSHOT_TTL_MS, DirectRevocationSnapshot, DirectTokenClaims,
    };
    use crate::tailnet_localapi::{LocalApiError, TailnetStatus, TailnetWhoIs, TailscaleLocalApi};
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use tokio::sync::Notify;

    const TEST_TARGET_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const TEST_CALLER_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    const TEST_OTHER_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    const TEST_LINK_TOKEN: &str = "a5c1-link-device-secret-token";
    const TEST_KID: &str = "dtk-2026-12";
    const SELF_NODE_ID: &str = "nSELF001CNTRL";
    const CALLER_NODE_ID: &str = "nCALLER2CNTRL";
    const SELF_USER_ID: &str = "987654321";
    /// Device-credential loader forbidden on the runtime path (DG-1 option B).
    const MARKER: &str = "credential_store::load";

    struct VirtualClockAndTimer {
        clock: Arc<FakeTailnetClock>,
        mono_tx: watch::Sender<u64>,
        waiting_tx: watch::Sender<usize>,
    }

    struct WaiterGuard {
        waiting_tx: watch::Sender<usize>,
    }

    impl Drop for WaiterGuard {
        fn drop(&mut self) {
            self.waiting_tx.send_modify(|count| {
                *count = count.saturating_sub(1);
            });
        }
    }

    impl VirtualClockAndTimer {
        fn new(base_wall_ms: u64) -> Arc<Self> {
            let clock = Arc::new(FakeTailnetClock::new(base_wall_ms, 0));
            let (mono_tx, _) = watch::channel(0_u64);
            let (waiting_tx, _) = watch::channel(0_usize);
            Arc::new(Self {
                clock,
                mono_tx,
                waiting_tx,
            })
        }

        async fn wait_until_parked(&self) {
            let mut rx = self.waiting_tx.subscribe();
            let _ = rx.wait_for(|&count| count >= 1).await;
        }

        async fn advance_after_parked_ms(&self, delta_ms: u64) {
            self.wait_until_parked().await;
            self.advance_ms(delta_ms);
        }

        fn advance_ms(&self, delta_ms: u64) {
            self.clock.advance_ms(delta_ms);
            let _ = self.mono_tx.send(self.clock.monotonic_ms());
        }

        fn wall_ms(&self) -> u64 {
            self.clock.wall_ms()
        }
    }

    impl TailnetSyncTimer for VirtualClockAndTimer {
        fn sleep_ms(
            &self,
            duration_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let target = self.clock.monotonic_ms().saturating_add(duration_ms);
            let mut rx = self.mono_tx.subscribe();
            let waiting_tx = self.waiting_tx.clone();
            Box::pin(async move {
                waiting_tx.send_modify(|count| *count += 1);
                let _guard = WaiterGuard { waiting_tx };
                let _ = rx.wait_for(|&now| now >= target).await;
            })
        }
    }

    struct FakeLocalApi {
        self_ip: Ipv4Addr,
        caller_ip: Ipv4Addr,
    }

    impl TailscaleLocalApi for FakeLocalApi {
        fn status(
            &self,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<TailnetStatus, LocalApiError>> + Send + '_>,
        > {
            let ip = self.self_ip;
            Box::pin(async move {
                Ok(TailnetStatus {
                    backend_state: "Running".to_owned(),
                    self_node_stable_id: SELF_NODE_ID.to_owned(),
                    self_user_id: SELF_USER_ID.to_owned(),
                    tailscale_ipv4s: vec![ip],
                })
            })
        }

        fn whois(
            &self,
            _peer_addr: SocketAddr,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<TailnetWhoIs, LocalApiError>> + Send + '_>,
        > {
            let caller_ip = self.caller_ip;
            Box::pin(async move {
                Ok(TailnetWhoIs {
                    node_stable_id: CALLER_NODE_ID.to_owned(),
                    node_key: "nodekey:0123456789abcdef".to_owned(),
                    addresses: vec![IpAddr::V4(caller_ip)],
                    user_id: SELF_USER_ID.to_owned(),
                    tags: vec![],
                    expired: false,
                    has_sharer: false,
                })
            })
        }
    }

    #[derive(Clone)]
    struct FakeEdgeState {
        clock: Arc<FakeTailnetClock>,
        keys: Arc<TestEd25519Keypair>,
        expected_device_id: String,
        expected_link_token: String,
        revocation_seq: Arc<AtomicU64>,
        wss_down: Arc<AtomicBool>,
        sync_gate: Arc<tokio::sync::Mutex<Option<Arc<Notify>>>>,
        sync_started: Arc<Notify>,
        sync_hits: Arc<watch::Sender<usize>>,
        sync_times_mono: Arc<std::sync::Mutex<Vec<u64>>>,
        bindings: Arc<std::sync::Mutex<Vec<Value>>>,
        binding_hits: Arc<watch::Sender<usize>>,
        wss_hits: Arc<AtomicU64>,
    }

    impl FakeEdgeState {
        fn new(
            clock: Arc<FakeTailnetClock>,
            keys: Arc<TestEd25519Keypair>,
        ) -> (Self, watch::Receiver<usize>, watch::Receiver<usize>) {
            let (sync_hits, sync_rx) = watch::channel(0usize);
            let (binding_hits, binding_rx) = watch::channel(0usize);
            let state = Self {
                clock,
                keys,
                expected_device_id: TEST_TARGET_DEV.to_owned(),
                expected_link_token: TEST_LINK_TOKEN.to_owned(),
                revocation_seq: Arc::new(AtomicU64::new(0)),
                wss_down: Arc::new(AtomicBool::new(true)),
                sync_gate: Arc::new(tokio::sync::Mutex::new(None)),
                sync_started: Arc::new(Notify::new()),
                sync_hits: Arc::new(sync_hits),
                sync_times_mono: Arc::new(std::sync::Mutex::new(Vec::new())),
                bindings: Arc::new(std::sync::Mutex::new(Vec::new())),
                binding_hits: Arc::new(binding_hits),
                wss_hits: Arc::new(AtomicU64::new(0)),
            };
            (state, sync_rx, binding_rx)
        }
    }

    async fn fake_edge_auth_ok(state: &FakeEdgeState, headers: &HeaderMap) -> bool {
        let dev = headers
            .get(WORKSTATION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim);
        let auth = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        dev == Some(state.expected_device_id.as_str())
            && auth == Some(state.expected_link_token.as_str())
    }

    async fn fake_edge_sync(
        State(state): State<FakeEdgeState>,
        headers: HeaderMap,
    ) -> impl IntoResponse {
        if !fake_edge_auth_ok(&state, &headers).await {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({ "ok": false, "code": "link_auth_failed" })),
            );
        }
        state.sync_started.notify_waiters();
        let gate = state.sync_gate.lock().await.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let seq = state.revocation_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let wall_now = state.clock.wall_ms();
        let mono_now = state.clock.monotonic_ms();
        let snapshot = DirectRevocationSnapshot {
            v: 1,
            kid: state.keys.kid.clone(),
            iss: "https://edge.example.test".to_owned(),
            target_device_id: state.expected_device_id.clone(),
            target_device_active: true,
            revocation_seq: seq,
            issued_at_ms: wall_now,
            valid_until_ms: wall_now + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
            deny_all: false,
            revoked_token_digests: vec![],
            revoked_caller_device_ids: vec![],
        };
        let envelope = state.keys.sign_revocation_snapshot(&snapshot);
        state.sync_times_mono.lock().unwrap().push(mono_now);
        let next_count = *state.sync_hits.borrow() + 1;
        let _ = state.sync_hits.send(next_count);
        (
            StatusCode::OK,
            axum::Json(json!({
                "ok": true,
                "snapshot_envelope": envelope,
                "snapshot": snapshot,
                "public_keys": state.keys.public_keys_map(),
            })),
        )
    }

    async fn fake_edge_binding(
        State(state): State<FakeEdgeState>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> impl IntoResponse {
        if !fake_edge_auth_ok(&state, &headers).await {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({ "ok": false, "code": "link_auth_failed" })),
            );
        }
        state.bindings.lock().unwrap().push(body.clone());
        let next_count = *state.binding_hits.borrow() + 1;
        let _ = state.binding_hits.send(next_count);
        let unbound = body.get("endpoint").is_some_and(Value::is_null);
        (
            StatusCode::OK,
            axum::Json(json!({
                "ok": true,
                "device_id": state.expected_device_id,
                "unbound": unbound,
                "binding": if unbound { Value::Null } else { body },
            })),
        )
    }

    async fn fake_edge_ws(State(state): State<FakeEdgeState>) -> impl IntoResponse {
        state.wss_hits.fetch_add(1, Ordering::SeqCst);
        if state.wss_down.load(Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({ "ok": false, "code": "wss_down" })),
            );
        }
        (
            StatusCode::UPGRADE_REQUIRED,
            axum::Json(json!({ "ok": false, "code": "upgrade_required" })),
        )
    }

    async fn spawn_fake_edge(state: FakeEdgeState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener =
            tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(EDGE_DIRECT_TOKENS_SYNC_PATH, get(fake_edge_sync))
            .route(EDGE_TAILNET_BINDING_PATH, post(fake_edge_binding))
            .route("/ws/{workstation}", get(fake_edge_ws))
            .with_state(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    fn make_direct_token(
        keys: &TestEd25519Keypair,
        wall_now: u64,
        min_seq: u64,
        jti_suffix: &str,
    ) -> String {
        let claims = DirectTokenClaims {
            v: 1,
            kid: keys.kid.clone(),
            jti: format!("dtok_{jti_suffix:0<32}"),
            iss: "https://edge.example.test".to_owned(),
            caller_device_id: TEST_CALLER_DEV.to_owned(),
            caller_tailnet_node_id: CALLER_NODE_ID.to_owned(),
            caller_tailnet_user_id: SELF_USER_ID.to_owned(),
            target_device_id: TEST_TARGET_DEV.to_owned(),
            iat_ms: wall_now,
            exp_ms: wall_now + 900_000,
            min_revocation_seq: min_seq,
        };
        keys.sign_direct_token(&claims)
    }

    async fn post_tailnet_discover(
        runtime: &IsolatedTailnetRuntimeForSyncTest,
        token: &str,
    ) -> (u16, Value) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client
            .post(format!("http://{}/mcp", runtime.tailnet_addr))
            .header(reqwest::header::HOST, &runtime.expected_tailnet_host)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": "disc-1",
                    "method": "server/discover",
                    "params": {}
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap();
        (status, body)
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-a5c1-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_worker(
        edge_addr: SocketAddr,
        runtime_addr: SocketAddr,
        runtime_token: &str,
        vclock: Arc<VirtualClockAndTimer>,
        rng_sample: f64,
    ) -> Arc<TailnetSyncWorker> {
        let edge_origin = derive_edge_http_origin(&format!("ws://{edge_addr}/ws"), None).unwrap();
        let runtime_ep = format!("http://{runtime_addr}/mcp");
        Arc::new(
            TailnetSyncWorker::new(TailnetSyncConfig {
                edge_origin,
                workstation_id: TEST_TARGET_DEV.to_owned(),
                device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    TEST_LINK_TOKEN,
                ),
                runtime_token: runtime_token.to_owned(),
                runtime_endpoint_resolver: Arc::new(move || {
                    (runtime_ep.clone(), Some("rust-a5c1-gen".to_owned()))
                }),
                clock: vclock.clock.clone(),
                timer: vclock,
                rng_sample: Arc::new(move || rng_sample),
                edge_timeout: TAILNET_EDGE_HTTP_TIMEOUT,
                runtime_timeout: TAILNET_RUNTIME_HTTP_TIMEOUT,
                binding_ttl_seconds: TAILNET_BINDING_TTL_SECONDS,
            })
            .unwrap(),
        )
    }

    /// Acceptance ① + ② + Link-run tailnet binding (publish, renew, withdraw) +
    /// single-flight + virtual clock (zero real sleeps):
    /// - WSS is down (returns 503) while Edge HTTPS is up -> Link refreshes
    ///   revocation snapshots every 60s (±5s jitter) and publishes/renews/withdraws
    ///   `POST /devices/tailnet-binding` from runtime's loopback-verified state.
    /// - Link stops > 5 min (virtual clock +301s) -> tailnet admission returns
    ///   `503 tailnet_revocation_sync_unavailable` (`not_delivered`); restarting
    ///   Link delivers a fresh `ds1` envelope and tailnet admission recovers.
    #[tokio::test]
    async fn acceptance_1_and_2_wss_down_60s_sync_binding_and_5min_link_stop_recovery() {
        assert_eq!(compute_next_sync_interval_ms(0.0), 55_000);
        assert_eq!(compute_next_sync_interval_ms(0.5), 60_000);
        assert_eq!(compute_next_sync_interval_ms(1.0), 65_000);

        let root = unique_test_dir("acc12");
        let base_wall = 1_796_352_000_000_u64;
        let vclock = VirtualClockAndTimer::new(base_wall);
        let keys = Arc::new(TestEd25519Keypair::from_seed(TEST_KID, [0x42; 32]));
        let local_api: Arc<dyn TailscaleLocalApi> = Arc::new(FakeLocalApi {
            self_ip: Ipv4Addr::new(100, 64, 20, 10),
            caller_ip: Ipv4Addr::new(100, 64, 20, 11),
        });

        let runtime = IsolatedTailnetRuntimeForSyncTest::spawn(
            &root,
            TEST_TARGET_DEV,
            SELF_NODE_ID,
            SELF_USER_ID,
            Ipv4Addr::new(100, 64, 20, 10),
            8773,
            Ipv4Addr::new(100, 64, 20, 11),
            "rust-a5c1-gen",
            "default",
            vclock.clock.clone(),
            local_api,
        )
        .await;

        let (edge_state, mut sync_rx, mut binding_rx) =
            FakeEdgeState::new(vclock.clock.clone(), keys.clone());
        let (edge_addr, edge_task) = spawn_fake_edge(edge_state.clone()).await;

        // Confirm WSS endpoint is actually down (503) throughout acceptance ①.
        let wss_probe = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{edge_addr}/ws/{TEST_TARGET_DEV}"))
            .send()
            .await
            .unwrap();
        assert_eq!(wss_probe.status().as_u16(), 503);

        // First-snapshot barrier: before Link runs, tailnet admission MUST return 503.
        let token0 = make_direct_token(&keys, vclock.wall_ms(), 0, "a0");
        let (status, body) = post_tailnet_discover(&runtime, &token0).await;
        assert_eq!(status, 503, "expected first-snapshot barrier: {body}");
        assert_eq!(
            body["error"]["data"]["code"],
            "tailnet_revocation_sync_unavailable"
        );
        assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");

        // Start Link tailnet sync worker (rng_sample = 0.5 -> exact 60_000 ms cadence).
        let worker = make_worker(
            edge_addr,
            runtime.loopback_addr,
            &runtime.runtime_token,
            vclock.clone(),
            0.5,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let worker_task = tokio::spawn(Arc::clone(&worker).run(stop_rx));

        // Tick 0: initial snapshot delivered & tailnet binding published while WSS is down.
        sync_rx.wait_for(|&n| n >= 1).await.unwrap();
        binding_rx.wait_for(|&n| n >= 1).await.unwrap();
        vclock.wait_until_parked().await;

        let token1 = make_direct_token(&keys, vclock.wall_ms(), 1, "a1");
        let (status, body) = post_tailnet_discover(&runtime, &token1).await;
        assert_eq!(
            status, 200,
            "tailnet discover should succeed after sync: {body}"
        );
        assert_eq!(body["result"]["_meta"]["herdr_device_id"], TEST_TARGET_DEV);

        // Verify published binding payload came from runtime's loopback-verified state.
        {
            let bindings = edge_state.bindings.lock().unwrap();
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0]["device_id"], TEST_TARGET_DEV);
            assert_eq!(bindings[0]["tailnet_node_stable_id"], SELF_NODE_ID);
            assert_eq!(bindings[0]["tailnet_user_id"], SELF_USER_ID);
            assert_eq!(bindings[0]["endpoint"]["ip"], "100.64.20.10");
            assert_eq!(bindings[0]["endpoint"]["port"], 8773);
            assert_eq!(bindings[0]["runtime_generation"], "rust-a5c1-gen");
            assert_eq!(bindings[0]["instance"], "default");
            assert_eq!(bindings[0]["ttl_seconds"], 600);
        }

        // Acceptance ①: advance virtual clock across two 60s periods while WSS stays DOWN.
        for expected_sync in 2..=3 {
            vclock.advance_after_parked_ms(60_000).await;
            sync_rx.wait_for(|&n| n >= expected_sync).await.unwrap();
            binding_rx.wait_for(|&n| n >= expected_sync).await.unwrap();
        }
        vclock.wait_until_parked().await;
        {
            let times = edge_state.sync_times_mono.lock().unwrap();
            assert_eq!(*times, vec![0, 60_000, 120_000]);
        }
        assert_eq!(runtime.admission.summary().revocation_seq, Some(3));

        // Verify single-flight: block an in-flight sync call on Edge and invoke tick_once()
        // concurrently on a dedicated worker -> second caller MUST return SkippedInFlight.
        {
            let gate = Arc::new(Notify::new());
            *edge_state.sync_gate.lock().await = Some(gate.clone());
            let sf_worker = make_worker(
                edge_addr,
                runtime.loopback_addr,
                &runtime.runtime_token,
                vclock.clone(),
                0.5,
            );
            vclock.advance_ms(1_000);
            let sync_started = edge_state.sync_started.notified();
            let w1 = Arc::clone(&sf_worker);
            let t1 = tokio::spawn(async move { w1.tick_once().await });
            sync_started.await;
            let concurrent_outcome = sf_worker.tick_once().await;
            assert_eq!(concurrent_outcome, SyncStepOutcome::SkippedInFlight);
            *edge_state.sync_gate.lock().await = None;
            gate.notify_one();
            let first_outcome = t1.await.unwrap();
            assert!(matches!(
                first_outcome,
                SyncStepOutcome::Completed {
                    snapshot_synced: true,
                    ..
                }
            ));
        }

        // Verify runtime disconnect -> Link withdraws binding with `endpoint: null`.
        let bindings_before_withdraw = *binding_rx.borrow();
        runtime.set_tailnet_stopped("stopped_unavailable", "tailnet_localapi_unavailable");
        vclock.advance_after_parked_ms(5_000).await;
        binding_rx
            .wait_for(|&n| n > bindings_before_withdraw)
            .await
            .unwrap();
        {
            let bindings = edge_state.bindings.lock().unwrap();
            let last = bindings.last().unwrap();
            assert_eq!(last["device_id"], TEST_TARGET_DEV);
            assert!(
                last["endpoint"].is_null(),
                "expected endpoint: null withdraw, got {last}"
            );
        }

        // Acceptance ②: Stop Link for > 5 minutes (301s virtual time) -> tailnet admission
        // MUST fail closed with 503 `tailnet_revocation_sync_unavailable`.
        let _ = stop_tx.send(true);
        worker_task.await.unwrap();

        vclock.advance_ms(301_000);
        let token_stale = make_direct_token(&keys, vclock.wall_ms(), 1, "a2");
        let (status, body) = post_tailnet_discover(&runtime, &token_stale).await;
        assert_eq!(status, 503, "expected 503 after >5min without Link: {body}");
        assert_eq!(
            body["error"]["data"]["code"],
            "tailnet_revocation_sync_unavailable"
        );
        assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");

        // Restart Link -> fresh ds1 envelope delivered -> tailnet admission recovers.
        let syncs_before_restart = *sync_rx.borrow();
        let worker2 = make_worker(
            edge_addr,
            runtime.loopback_addr,
            &runtime.runtime_token,
            vclock.clone(),
            0.5,
        );
        let (stop_tx2, stop_rx2) = watch::channel(false);
        let worker_task2 = tokio::spawn(Arc::clone(&worker2).run(stop_rx2));
        sync_rx
            .wait_for(|&n| n > syncs_before_restart)
            .await
            .unwrap();
        vclock.wait_until_parked().await;

        let token_recovered = make_direct_token(&keys, vclock.wall_ms(), 1, "a3");
        let (status, body) = post_tailnet_discover(&runtime, &token_recovered).await;
        assert_eq!(
            status, 200,
            "tailnet admission should recover after fresh envelope: {body}"
        );
        assert_eq!(body["result"]["_meta"]["herdr_device_id"], TEST_TARGET_DEV);

        let _ = stop_tx2.send(true);
        worker_task2.await.unwrap();
        edge_task.abort();
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Acceptance ③: Structural guard proving the runtime path (and new
    /// `tailnet_sync.rs`) introduces ZERO new `credential_store::load` callers.
    ///
    /// The scan reads *all* production code in each file through
    /// [`crate::test_source_scan`]: only the items annotated with a test-only
    /// `cfg` predicate are skipped, so private entry handlers, `#[cfg(test)]
    /// fn` helpers in the middle of an impl block, and code after a test module
    /// are all covered.
    #[test]
    fn acceptance_3_structural_no_new_credential_store_load_callers() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let raw_allowed: BTreeSet<&str> =
            BTreeSet::from(["device_auth.rs", "windows_service_manager.rs"]);
        let raw_found = crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, MARKER);

        for rel in [
            "mcp_http.rs",
            "mcp_http/tailnet.rs",
            "tailnet_auth.rs",
            "tailnet_localapi.rs",
            "tailnet_sync.rs",
            "link/daemon.rs",
        ] {
            assert!(
                !raw_found.contains_key(rel),
                "runtime/tailnet module {rel} must never call {MARKER} (DG-1 B); found on lines {:?}",
                raw_found.get(rel).map(Vec::as_slice),
            );
        }
        let unexpected_raw: Vec<&String> = raw_found
            .keys()
            .filter(|rel| !raw_allowed.contains(rel.as_str()))
            .collect();
        assert!(
            unexpected_raw.is_empty(),
            "unexpected {MARKER} callers outside device_auth.rs: {unexpected_raw:?}"
        );

        const UNIFIED_MARKER: &str = "DeviceCredentialStore::load";
        let unified_allowed: BTreeSet<&str> = BTreeSet::from([
            "link/run.rs",
            "linux_service_manager.rs",
            "updater/edge_cas.rs",
            "windows_service_manager.rs",
            "worker.rs",
        ]);
        let unified_found =
            crate::test_source_scan::scan_rs_tree(&src_dir, &src_dir, UNIFIED_MARKER);
        for rel in [
            "mcp_http.rs",
            "mcp_http/tailnet.rs",
            "tailnet_auth.rs",
            "tailnet_localapi.rs",
            "tailnet_sync.rs",
            "link/daemon.rs",
        ] {
            assert!(
                !unified_found.contains_key(rel),
                "runtime/tailnet module {rel} must never call {UNIFIED_MARKER} (DG-1 B); found on lines {:?}",
                unified_found.get(rel).map(Vec::as_slice),
            );
        }
        let unexpected_unified: Vec<&String> = unified_found
            .keys()
            .filter(|rel| !unified_allowed.contains(rel.as_str()))
            .collect();
        assert!(
            unexpected_unified.is_empty(),
            "unexpected {UNIFIED_MARKER} callers introduced: {unexpected_unified:?}"
        );

        // `updater/edge_cas.rs` may ONLY use the installed-helper read mode, never
        // `DeviceCredentialStore::load_default` / `load_in_config_dir` or raw `credential_store::load*`.
        let edge_cas_source = std::fs::read_to_string(src_dir.join("updater/edge_cas.rs"))
            .expect("read updater/edge_cas.rs");
        let installed_only_lines = crate::test_source_scan::marker_lines(
            &edge_cas_source,
            "DeviceCredentialStore::load_installed_in_config_dir(",
        );
        assert_eq!(
            installed_only_lines.len(),
            1,
            "updater/edge_cas.rs must have exactly one installed-helper credential read"
        );
        assert_eq!(
            unified_found.get("updater/edge_cas.rs"),
            Some(&installed_only_lines),
            "updater/edge_cas.rs must not call any other {UNIFIED_MARKER} function"
        );
        let device_auth_source =
            std::fs::read_to_string(src_dir.join("device_auth.rs")).expect("read device_auth.rs");
        let raw_installed_lines = crate::test_source_scan::marker_lines(
            &device_auth_source,
            "credential_store::load_installed_in_config_dir(",
        );
        assert_eq!(
            raw_installed_lines.len(),
            1,
            "device_auth.rs must have exactly one installed-helper credential read forwarding"
        );
    }

    /// Acceptance ④:
    /// - Private entry refused from ALL four forbidden surfaces:
    ///   1) tailnet listener (`POST /internal/tailnet/revocation-sync` & `POST /mcp`),
    ///   2) relay (`x-herdr-transport: relay` header),
    ///   3) public `herdr_call` (`POST /mcp`),
    ///   4) trusted Unix extension IPC socket (`candidate_router` with `trusted_extension_ipc = true`).
    ///   Plus: loopback without bearer, wrong bearer, `Origin` header, and extra `"verified"` field.
    /// - Replayed, other-target, and seq-rollback envelopes rejected at the private entry.
    #[tokio::test]
    async fn acceptance_4_private_entry_surface_isolation_and_envelope_anti_replay() {
        let root = unique_test_dir("acc4");
        let base_wall = 1_796_352_000_000_u64;
        let clock = Arc::new(FakeTailnetClock::new(base_wall, 0));
        let keys = Arc::new(TestEd25519Keypair::from_seed(TEST_KID, [0x77; 32]));
        let local_api: Arc<dyn TailscaleLocalApi> = Arc::new(FakeLocalApi {
            self_ip: Ipv4Addr::new(100, 64, 21, 10),
            caller_ip: Ipv4Addr::new(100, 64, 21, 11),
        });

        let runtime = IsolatedTailnetRuntimeForSyncTest::spawn(
            &root,
            TEST_TARGET_DEV,
            SELF_NODE_ID,
            SELF_USER_ID,
            Ipv4Addr::new(100, 64, 21, 10),
            8773,
            Ipv4Addr::new(100, 64, 21, 11),
            "rust-a5c1-gen",
            "default",
            clock.clone(),
            local_api,
        )
        .await;

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let make_snap = |target: &str, seq: u64, issued_at_ms: u64| {
            keys.sign_revocation_snapshot(&DirectRevocationSnapshot {
                v: 1,
                kid: TEST_KID.to_owned(),
                iss: "https://edge.example.test".to_owned(),
                target_device_id: target.to_owned(),
                target_device_active: true,
                revocation_seq: seq,
                issued_at_ms,
                valid_until_ms: issued_at_ms + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
                deny_all: false,
                revoked_token_digests: vec![],
                revoked_caller_device_ids: vec![],
            })
        };

        let valid_env_10 = make_snap(TEST_TARGET_DEV, 10, clock.wall_ms());
        let valid_body = json!({
            "snapshot_envelope": valid_env_10,
            "public_keys": keys.public_keys_map(),
        });

        // 1) Refused from tailnet listener (both private path -> 404 and tailnet POST /mcp).
        let tailnet_private_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.tailnet_addr
            ))
            .header(reqwest::header::HOST, &runtime.expected_tailnet_host)
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(tailnet_private_resp.status().as_u16(), 404);

        let tailnet_state_resp = client
            .get(format!(
                "http://{}{TAILNET_PRIVATE_STATE_PATH}",
                runtime.tailnet_addr
            ))
            .header(reqwest::header::HOST, &runtime.expected_tailnet_host)
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .send()
            .await
            .unwrap();
        assert_eq!(tailnet_state_resp.status().as_u16(), 404);

        // Tailnet POST /mcp cannot reach sync (and still fails closed on first-snapshot barrier).
        let tok = make_direct_token(&keys, clock.wall_ms(), 0, "b0");
        let tailnet_mcp_resp = client
            .post(format!("http://{}/mcp", runtime.tailnet_addr))
            .header(reqwest::header::HOST, &runtime.expected_tailnet_host)
            .header(AUTHORIZATION, format!("Bearer {tok}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": "t-sync-1",
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {
                        "method": "internal.tailnet.revocation_sync",
                        "params": valid_body
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(tailnet_mcp_resp.status().as_u16(), 503);

        // 2) Refused from relay (`x-herdr-transport: relay` header).
        let relay_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header("x-herdr-transport", "relay")
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(relay_resp.status().as_u16(), 403);
        let relay_json: Value = relay_resp.json().await.unwrap();
        assert_eq!(relay_json["code"], "tailnet_private_entry_forbidden");

        let relay_state_resp = client
            .get(format!(
                "http://{}{TAILNET_PRIVATE_STATE_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header("x-herdr-transport", "relay")
            .send()
            .await
            .unwrap();
        assert_eq!(relay_state_resp.status().as_u16(), 403);

        // 3) Refused from public `herdr_call` over loopback POST /mcp.
        let herdr_call_resp = client
            .post(format!("http://{}/mcp", runtime.loopback_addr))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": "hc-sync-1",
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {
                        "method": "internal.tailnet.revocation_sync",
                        "params": valid_body
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(herdr_call_resp.status().as_u16(), 200);
        let hc_json: Value = herdr_call_resp.json().await.unwrap();
        assert!(
            hc_json["result"]["isError"] == json!(true)
                || hc_json["error"].is_object()
                || hc_json["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("\"ok\":false")
                        || t.contains("not_allowed")
                        || t.contains("unsupported")),
            "public herdr_call must reject fabricated tailnet sync method: {hc_json}"
        );
        // Admission must still be uninitialized!
        assert!(!runtime.admission.summary().initialized);

        // 4) Refused from trusted Unix extension IPC socket.
        #[cfg(unix)]
        {
            let sync_status = send_unix_http_request(
                &runtime.extension_ipc_socket,
                "POST",
                TAILNET_PRIVATE_REVOCATION_SYNC_PATH,
                &serde_json::to_vec(&valid_body).unwrap(),
            )
            .await;
            assert_eq!(
                sync_status, 404,
                "trusted extension IPC must not mount private sync entry"
            );
            let state_status = send_unix_http_request(
                &runtime.extension_ipc_socket,
                "GET",
                TAILNET_PRIVATE_STATE_PATH,
                b"",
            )
            .await;
            assert_eq!(
                state_status, 404,
                "trusted extension IPC must not mount private state entry"
            );
        }

        // Loopback without bearer -> 401 (no unauthenticated bypass); Origin -> 403;
        // extra `"verified": true` field -> 400.
        let no_auth = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(no_auth.status().as_u16(), 401);

        let with_origin = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(reqwest::header::ORIGIN, "http://127.0.0.1:3000")
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(with_origin.status().as_u16(), 403);

        let extra_verified_field = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&json!({
                "snapshot_envelope": valid_env_10,
                "public_keys": keys.public_keys_map(),
                "verified": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(extra_verified_field.status().as_u16(), 400);

        // --- Envelope rejection tests via loopback private entry ---

        // Other-target envelope -> 403 `tailnet_snapshot_target_mismatch`.
        let other_target_env = make_snap(TEST_OTHER_DEV, 10, clock.wall_ms());
        let other_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&json!({
                "snapshot_envelope": other_target_env,
                "public_keys": keys.public_keys_map(),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(other_resp.status().as_u16(), 403);
        let other_json: Value = other_resp.json().await.unwrap();
        assert_eq!(other_json["code"], "tailnet_snapshot_target_mismatch");
        assert!(!runtime.admission.summary().initialized);

        // Ingest valid seq=10 envelope -> 200 OK.
        let ok_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        assert_eq!(runtime.admission.summary().revocation_seq, Some(10));

        // Exact replay of seq=10 (within 60s skew window) -> 409 `tailnet_snapshot_replayed`.
        clock.advance_ms(30_000);
        let replay_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(replay_resp.status().as_u16(), 409);
        let replay_json: Value = replay_resp.json().await.unwrap();
        assert_eq!(replay_json["code"], "tailnet_snapshot_replayed");

        // Seq-rollback envelope (seq=9 < floor 10, even with fresher issued_at_ms) -> 409 `tailnet_snapshot_seq_rollback`.
        let rollback_env = make_snap(TEST_TARGET_DEV, 9, clock.wall_ms());
        let rollback_resp = client
            .post(format!(
                "http://{}{TAILNET_PRIVATE_REVOCATION_SYNC_PATH}",
                runtime.loopback_addr
            ))
            .header(AUTHORIZATION, format!("Bearer {}", runtime.runtime_token))
            .header(CONTENT_TYPE, "application/json")
            .json(&json!({
                "snapshot_envelope": rollback_env,
                "public_keys": keys.public_keys_map(),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(rollback_resp.status().as_u16(), 409);
        let rollback_json: Value = rollback_resp.json().await.unwrap();
        assert_eq!(rollback_json["code"], "tailnet_snapshot_seq_rollback");
        assert_eq!(runtime.admission.summary().revocation_seq, Some(10));

        // Prove the rejected replay did NOT extend freshness: advancing another 271s
        // (total 301s since original seq=10 ingest, only 271s since replay) MUST 503.
        clock.advance_ms(271_000);
        let tok_after = make_direct_token(&keys, clock.wall_ms(), 10, "b1");
        let (status, body) = post_tailnet_discover(&runtime, &tok_after).await;
        assert_eq!(
            status, 503,
            "rejected replay must not extend freshness: {body}"
        );
        assert_eq!(
            body["error"]["data"]["code"],
            "tailnet_revocation_sync_unavailable"
        );
        assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");

        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    async fn send_unix_http_request(
        socket_path: &Path,
        method: &str,
        uri: &str,
        body: &[u8],
    ) -> u16 {
        use http_body_util::Full;
        use hyper::body::Bytes;
        use hyper::client::conn::http1;
        use hyper_util::rt::TokioIo;
        use tokio::net::UnixStream;

        let stream = UnixStream::connect(socket_path).await.unwrap();
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = hyper::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::copy_from_slice(body)))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        resp.status().as_u16()
    }
}
