//! Thread-safe resident cross-device connection pool, short-TTL inventory
//! cache, and loopback daemon proxy client.
//!
//! Designed as a transport-agnostic, `Send + Sync` module shared by the
//! `v1.7.1` resident daemon (`mcp_http.rs` + `host.rs`), `hm` CLI, and
//! `mcp-stdio` shim, and reusable directly by `v2.0` (`Herdrex`).
//!
//! Security boundary:
//! - Never loads device credentials from OS keychains or disk; callers inject an
//!   already-loaded `CrossDeviceClientConfig`.
//! - Tailnet writes require a durable `client_request_id` / `idempotency_key`
//!   and target `advertised_dedupe_kinds` support; pre-send rejections may fall
//!   back to Edge `/mcp`, while post-send `delivery_state="unknown"` errors
//!   ALWAYS fail closed with zero Edge fallback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde_json::{Value, json};

use crate::config::normalize_device_id;
use crate::device_auth::DeviceAuthMaterial;
use crate::mcp_http::{EXPECTED_INSTANCE_HEADER, EXPECTED_RUNTIME_GENERATION_HEADER};
use crate::mcp_stdio_shim::{
    CrossDeviceClientConfig, DeliveryState, DirectAttachEndpoint, IssuedDirectToken, PeerHandshake,
    PeerWriteGate, RemoteCallOutcome, RemoteRouteEvidence, RemoteTransportFailure,
    RemoteTransportRoute, ResponseBody, ShimConfig, TAILNET_CIRCUIT_BREAKER_COOLDOWN,
    TAILNET_CLIENT_MAX_CONN_AGE, TAILNET_REQUEST_TIMEOUT, TailnetPostError, build_edge_client,
    build_tailnet_client, check_peer_write_dedupe_gate, current_wall_ms, forward_edge_devices,
    forward_edge_mcp, has_edge_auth, issue_direct_token, post_tailnet_json, verify_peer_handshake,
    verify_upstream_response,
};
use crate::tailnet_localapi::{
    LocalApiError, SystemTailscaleLocalApi, TailnetStatus, TailscaleLocalApi,
};

/// Expected local device ID header checked by loopback `/internal/cross-device/*`.
pub(crate) const EXPECTED_DEVICE_ID_HEADER: &str = "x-herdr-expected-device-id";

/// Short TTL for cached Edge `GET /devices` inventory in the resident daemon.
pub(crate) const INVENTORY_CACHE_TTL: Duration = Duration::from_secs(20);

const LOCAL_DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const LOCAL_DAEMON_RPC_TIMEOUT: Duration = Duration::from_secs(75);
const MAX_PROXY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

static FALLBACK_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Thread-safe LocalAPI provider usable from both Tokio `spawn_blocking`
/// threads and plain synchronous threads.
pub(crate) trait SendTailnetStatusProvider: Send + Sync {
    fn local_status(&self) -> Result<TailnetStatus, LocalApiError>;
}

pub(crate) struct SystemSendTailnetStatusProvider {
    api: SystemTailscaleLocalApi,
    fallback_runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl SystemSendTailnetStatusProvider {
    pub(crate) fn new() -> Self {
        Self {
            api: SystemTailscaleLocalApi::new(),
            fallback_runtime: Mutex::new(None),
        }
    }
}

impl SendTailnetStatusProvider for SystemSendTailnetStatusProvider {
    fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            return handle.block_on(self.api.status());
        }
        let mut slot = self.fallback_runtime.lock().map_err(|_| {
            LocalApiError::Unavailable("localapi fallback runtime lock poisoned".to_owned())
        })?;
        if slot.is_none() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    LocalApiError::Unavailable(format!("cannot start localapi runtime: {err}"))
                })?;
            *slot = Some(rt);
        }
        let rt = slot.as_ref().expect("fallback runtime initialized above");
        rt.block_on(self.api.status())
    }
}

struct SafeBlockingClient(Option<reqwest::blocking::Client>);

impl SafeBlockingClient {
    fn new(client: reqwest::blocking::Client) -> Self {
        Self(Some(client))
    }

    fn as_client(&self) -> &reqwest::blocking::Client {
        self.0.as_ref().expect("blocking client present until drop")
    }
}

impl Clone for SafeBlockingClient {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Drop for SafeBlockingClient {
    fn drop(&mut self) {
        if let Some(client) = self.0.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let _ = std::thread::Builder::new()
                .name("herdr-drop-client".to_owned())
                .spawn(move || drop(client));
        }
    }
}

#[derive(Clone)]
struct PeerSessionSnapshot {
    endpoint_ip: std::net::Ipv4Addr,
    endpoint_port: u16,
    canonical_host: String,
    dial_url: String,
    client: SafeBlockingClient,
    pool_created_at: Instant,
    token: IssuedDirectToken,
    pinned_instance: String,
    pinned_generation: String,
    advertised_dedupe_kinds: Vec<String>,
}

struct PeerSlot {
    handshake_lock: Mutex<()>,
    session: Mutex<Option<PeerSessionSnapshot>>,
}

impl PeerSlot {
    fn new() -> Self {
        Self {
            handshake_lock: Mutex::new(()),
            session: Mutex::new(None),
        }
    }
}

/// Thread-safe pooled cross-device router + short-TTL inventory cache.
pub(crate) struct CrossDevicePool {
    config: RwLock<CrossDeviceClientConfig>,
    edge_client: std::sync::OnceLock<SafeBlockingClient>,
    inventory_cache: Mutex<Option<(Instant, Value)>>,
    inventory_refresh_lock: Mutex<()>,
    status_provider: Arc<dyn SendTailnetStatusProvider>,
    local_status_cache: Mutex<Option<(Instant, TailnetStatus)>>,
    peers: Mutex<HashMap<String, Arc<PeerSlot>>>,
    cooldowns: Mutex<HashMap<String, Instant>>,
    #[cfg(test)]
    test_endpoint_rewrites: HashMap<String, String>,
}

impl std::fmt::Debug for CrossDevicePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let peer_count = self.peers.lock().map(|g| g.len()).unwrap_or(0);
        let cooldown_count = self.cooldowns.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("CrossDevicePool")
            .field("source_device_id", &self.source_device_id())
            .field("peers", &peer_count)
            .field("cooldowns", &cooldown_count)
            .finish()
    }
}

impl CrossDevicePool {
    pub(crate) fn new(config: CrossDeviceClientConfig) -> Result<Self, String> {
        Ok(Self {
            config: RwLock::new(config),
            edge_client: std::sync::OnceLock::new(),
            inventory_cache: Mutex::new(None),
            inventory_refresh_lock: Mutex::new(()),
            status_provider: Arc::new(SystemSendTailnetStatusProvider::new()),
            local_status_cache: Mutex::new(None),
            peers: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_endpoint_rewrites: HashMap::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        config: CrossDeviceClientConfig,
        status_provider: Arc<dyn SendTailnetStatusProvider>,
        test_endpoint_rewrites: HashMap<String, String>,
    ) -> Result<Self, String> {
        Ok(Self {
            config: RwLock::new(config),
            edge_client: std::sync::OnceLock::new(),
            inventory_cache: Mutex::new(None),
            inventory_refresh_lock: Mutex::new(()),
            status_provider,
            local_status_cache: Mutex::new(None),
            peers: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
            test_endpoint_rewrites,
        })
    }

    fn edge_client(&self) -> Result<&reqwest::blocking::Client, String> {
        if let Some(client) = self.edge_client.get() {
            return Ok(client.as_client());
        }
        let built = SafeBlockingClient::new(build_edge_client()?);
        let _ = self.edge_client.set(built);
        Ok(self
            .edge_client
            .get()
            .expect("edge_client initialized above")
            .as_client())
    }

    /// Update the enrolled device auth material in-place (e.g. after startup
    /// self-claim promotes a bearer credential to `BearerAndEd25519`).
    pub(crate) fn update_auth(&self, auth: DeviceAuthMaterial) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.update_auth(auth);
        }
    }

    pub(crate) fn source_device_id(&self) -> String {
        self.config
            .read()
            .map(|cfg| cfg.source_device_id.clone())
            .unwrap_or_default()
    }

    fn shim_snapshot(&self) -> ShimConfig {
        self.config
            .read()
            .expect("cross_device_pool config lock poisoned")
            .to_shim_config()
    }

    pub(crate) fn invalidate_inventory(&self) {
        if let Ok(mut cache) = self.inventory_cache.lock() {
            *cache = None;
        }
    }

    /// Return Edge `GET /devices` inventory, serving from the 20s cache unless
    /// `force_refresh` is set. Coalesces concurrent refreshes under
    /// `inventory_refresh_lock`.
    pub(crate) fn inventory(
        &self,
        force_refresh: bool,
    ) -> Result<(Value, bool), RemoteTransportFailure> {
        let now = Instant::now();
        if !force_refresh
            && let Ok(guard) = self.inventory_cache.lock()
            && let Some((fetched_at, payload)) = guard.as_ref()
            && now.saturating_duration_since(*fetched_at) < INVENTORY_CACHE_TTL
        {
            return Ok((payload.clone(), true));
        }

        let _refresh_guard =
            self.inventory_refresh_lock
                .lock()
                .map_err(|_| RemoteTransportFailure {
                    code: "transport_error",
                    message: "inventory refresh lock poisoned".to_owned(),
                    delivery_state: "not_delivered",
                    retryable: false,
                })?;

        let now = Instant::now();
        if !force_refresh
            && let Ok(guard) = self.inventory_cache.lock()
            && let Some((fetched_at, payload)) = guard.as_ref()
            && now.saturating_duration_since(*fetched_at) < INVENTORY_CACHE_TTL
        {
            return Ok((payload.clone(), true));
        }

        let shim = self.shim_snapshot();
        if !has_edge_auth(&shim) {
            return Err(RemoteTransportFailure {
                code: "edge_credential_unsupported",
                message:
                    "enrolled device credential is unavailable; cross-device inventory requires Edge authorization"
                        .to_owned(),
                delivery_state: "not_delivered",
                retryable: false,
            });
        }

        let edge_client = self
            .edge_client()
            .map_err(|message| RemoteTransportFailure {
                code: "transport_error",
                message,
                delivery_state: "not_delivered",
                retryable: false,
            })?;
        let payload = match forward_edge_devices(edge_client, &shim) {
            Ok(ResponseBody::ToolResult(result)) => {
                let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
                    return Err(RemoteTransportFailure {
                        code: "invalid_runtime_response",
                        message: "Edge /devices inventory wrapper missing text payload".to_owned(),
                        delivery_state: "unknown",
                        retryable: false,
                    });
                };
                serde_json::from_str::<Value>(text).map_err(|_| RemoteTransportFailure {
                    code: "invalid_runtime_response",
                    message: "Edge /devices inventory payload is not valid JSON".to_owned(),
                    delivery_state: "unknown",
                    retryable: false,
                })?
            }
            Ok(ResponseBody::JsonRpc(value)) => value,
            Err(err) => {
                return Err(RemoteTransportFailure {
                    code: if err.delivery_state == DeliveryState::Unknown {
                        "device_inventory_unavailable"
                    } else {
                        "transport_error"
                    },
                    message: err.message,
                    delivery_state: err.delivery_state.as_str(),
                    retryable: err.retryable,
                });
            }
        };

        if payload.get("ok").and_then(Value::as_bool) == Some(true)
            && let Ok(mut guard) = self.inventory_cache.lock()
        {
            *guard = Some((Instant::now(), payload.clone()));
        }

        Ok((payload, false))
    }

    /// Dispatch a JSON-RPC MCP request (`read` or `client_request_id`-keyed
    /// `write`) to `target_device_id`, preferring a pooled Tailnet direct
    /// session and falling back to Edge `/mcp` only on pre-send failures.
    pub(crate) fn dispatch_rpc(
        &self,
        target_device_id: &str,
        request: &Value,
        request_id: &Value,
    ) -> Result<RemoteCallOutcome, RemoteTransportFailure> {
        let shim = self.shim_snapshot();
        if !has_edge_auth(&shim) {
            return Err(RemoteTransportFailure {
                code: "edge_credential_unsupported",
                message:
                    "the enrolled device credential is unavailable; cross-device calls require Edge authorization"
                        .to_owned(),
                delivery_state: "not_delivered",
                retryable: false,
            });
        }

        let now = Instant::now();
        if self.is_in_cooldown(target_device_id, now) {
            return self.send_edge_fallback(&shim, request, request_id, true);
        }

        let slot = self.peer_slot(target_device_id);
        let initial_session = match self.ensure_peer_session(&shim, &slot, target_device_id, now) {
            Ok(session) => session,
            Err(_) => {
                self.mark_cooldown(target_device_id, Instant::now());
                return self.send_edge_fallback(&shim, request, request_id, true);
            }
        };

        let mut current_session = initial_session;
        let mut refreshed_token = false;
        let mut rehandshaked = false;

        loop {
            match check_peer_write_dedupe_gate(request, &current_session.advertised_dedupe_kinds) {
                PeerWriteGate::Allow => {}
                PeerWriteGate::FallbackEdge => {
                    return self.send_edge_fallback(&shim, request, request_id, true);
                }
                PeerWriteGate::Reject(payload) => {
                    let code: &'static str = match payload.get("code").and_then(Value::as_str) {
                        Some("idempotency_key_required") => "idempotency_key_required",
                        Some("invalid_params") => "invalid_params",
                        _ => "client_request_id_required",
                    };
                    let message = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("mutating direct call requires a durable dedupe key")
                        .to_owned();
                    return Err(RemoteTransportFailure {
                        code,
                        message,
                        delivery_state: "not_delivered",
                        retryable: false,
                    });
                }
            }

            if Instant::now().saturating_duration_since(current_session.pool_created_at)
                >= TAILNET_CLIENT_MAX_CONN_AGE
                && let Ok(fresh_client) = build_tailnet_client()
            {
                current_session.client = SafeBlockingClient::new(fresh_client);
                current_session.pool_created_at = Instant::now();
                if let Ok(mut guard) = slot.session.lock()
                    && let Some(existing) = guard.as_mut()
                {
                    existing.client = current_session.client.clone();
                    existing.pool_created_at = current_session.pool_created_at;
                }
            }

            let headers = [
                ("host".to_owned(), current_session.canonical_host.clone()),
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", current_session.token.token.as_str()),
                ),
                (
                    EXPECTED_INSTANCE_HEADER.to_owned(),
                    current_session.pinned_instance.clone(),
                ),
                (
                    EXPECTED_RUNTIME_GENERATION_HEADER.to_owned(),
                    current_session.pinned_generation.clone(),
                ),
            ];

            match post_tailnet_json(
                current_session.client.as_client(),
                &current_session.dial_url,
                &headers,
                request,
                TAILNET_REQUEST_TIMEOUT,
            ) {
                Ok(parsed) => {
                    if let Err(err) = verify_upstream_response(&parsed, false, request_id) {
                        return Err(RemoteTransportFailure {
                            code: "delivery_unknown",
                            message: format!(
                                "{}; query herdr_mcp.request.status to check outcome",
                                err.message
                            ),
                            delivery_state: "unknown",
                            retryable: false,
                        });
                    }
                    self.maybe_invalidate_inventory_on_response(&parsed);
                    return Ok(RemoteCallOutcome {
                        response: parsed,
                        route: RemoteRouteEvidence {
                            transport: RemoteTransportRoute::TailnetDirect,
                            fallback_from_tailnet: false,
                            peer_instance: Some(current_session.pinned_instance),
                            peer_runtime_generation: Some(current_session.pinned_generation),
                        },
                    });
                }
                Err(TailnetPostError::TokenExpired) if !refreshed_token => {
                    refreshed_token = true;
                    match self.refresh_peer_session(&shim, &slot, target_device_id) {
                        Ok(next) => current_session = next,
                        Err(_) => {
                            self.mark_cooldown(target_device_id, Instant::now());
                            return self.send_edge_fallback(&shim, request, request_id, true);
                        }
                    }
                }
                Err(TailnetPostError::IdentityFenceMismatch) if !rehandshaked => {
                    rehandshaked = true;
                    match self.rehandshake_peer_session(&shim, &slot, target_device_id) {
                        Ok(next) => current_session = next,
                        Err(_) => {
                            self.mark_cooldown(target_device_id, Instant::now());
                            return self.send_edge_fallback(&shim, request, request_id, true);
                        }
                    }
                }
                Err(
                    TailnetPostError::ConnectFailed
                    | TailnetPostError::TokenExpired
                    | TailnetPostError::IdentityFenceMismatch
                    | TailnetPostError::PreDispatchRejected,
                ) => {
                    self.mark_cooldown(target_device_id, Instant::now());
                    return self.send_edge_fallback(&shim, request, request_id, true);
                }
                Err(TailnetPostError::PostSendUnknown(message)) => {
                    return Err(RemoteTransportFailure {
                        code: "delivery_unknown",
                        message: format!(
                            "{message}; query herdr_mcp.request.status to check outcome"
                        ),
                        delivery_state: "unknown",
                        retryable: false,
                    });
                }
            }
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn acquire_attach_endpoint(
        &self,
        target_device_id: &str,
    ) -> Result<DirectAttachEndpoint, RemoteTransportFailure> {
        let fail = |code: &'static str, message: String| RemoteTransportFailure {
            code,
            message,
            delivery_state: "not_delivered",
            retryable: false,
        };
        let shim = self.shim_snapshot();
        if !has_edge_auth(&shim) {
            return Err(fail(
                "edge_credential_unsupported",
                "enrolled device credential is unavailable; cross-device attach requires Edge authorization".to_owned(),
            ));
        }

        let now = Instant::now();
        let wall_ms = current_wall_ms();
        let slot = self.peer_slot(target_device_id);
        if let Ok(guard) = slot.session.lock()
            && let Some(existing) = guard.as_ref()
            && !existing.token.is_expired(now, wall_ms)
            && !existing.token.needs_proactive_renewal(now)
            && self.local_tailnet_status(now, false).is_some()
        {
            let canonical_host = existing.canonical_host.clone();
            let dial_addr = self.resolve_dial_host(&canonical_host);
            return Ok(DirectAttachEndpoint::from_parts(
                dial_addr,
                canonical_host,
                existing.token.token.as_str().to_owned(),
            ));
        }

        let Some(local_status) = self.local_tailnet_status(now, true) else {
            return Err(fail(
                "runtime_capability_unsupported",
                "local Tailscale direct route is unavailable and Edge attach is not yet supported (H1-A6); no fallback was attempted".to_owned(),
            ));
        };
        let edge_client = self
            .edge_client()
            .map_err(|err| fail("transport_error", format!("edge client unavailable: {err}")))?;
        let issued = issue_direct_token(
            edge_client,
            &shim,
            target_device_id,
            &local_status,
        )
            .map_err(|reason| {
                fail(
                    "runtime_capability_unsupported",
                    format!(
                        "tailnet direct attach route to '{target_device_id}' is unavailable ({reason}); Edge attach is not yet supported (H1-A6) and no fallback was attempted"
                    ),
                )
            })?;
        let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
        let dial_addr = self.resolve_dial_host(&canonical_host);
        Ok(DirectAttachEndpoint::from_parts(
            dial_addr,
            canonical_host,
            issued.token.as_str().to_owned(),
        ))
    }

    fn send_edge_fallback(
        &self,
        shim: &ShimConfig,
        request: &Value,
        request_id: &Value,
        fallback_from_tailnet: bool,
    ) -> Result<RemoteCallOutcome, RemoteTransportFailure> {
        let edge_client = match self.edge_client() {
            Ok(client) => client,
            Err(message) => {
                return Err(RemoteTransportFailure {
                    code: "transport_error",
                    message,
                    delivery_state: "not_delivered",
                    retryable: false,
                });
            }
        };
        match forward_edge_mcp(edge_client, shim, request, false, request_id) {
            Ok(ResponseBody::JsonRpc(response)) => {
                self.maybe_invalidate_inventory_on_response(&response);
                Ok(RemoteCallOutcome {
                    response,
                    route: RemoteRouteEvidence {
                        transport: RemoteTransportRoute::Edge,
                        fallback_from_tailnet,
                        peer_instance: None,
                        peer_runtime_generation: None,
                    },
                })
            }
            Ok(ResponseBody::ToolResult(_)) => Err(RemoteTransportFailure {
                code: "invalid_runtime_response",
                message: "Edge /mcp returned unexpected tool wrapper".to_owned(),
                delivery_state: "unknown",
                retryable: false,
            }),
            Err(err) => Err(RemoteTransportFailure {
                code: if err.delivery_state == DeliveryState::Unknown {
                    "delivery_unknown"
                } else {
                    "transport_error"
                },
                message: err.message,
                delivery_state: err.delivery_state.as_str(),
                retryable: err.retryable,
            }),
        }
    }

    fn maybe_invalidate_inventory_on_response(&self, response: &Value) {
        let Some(text) = response
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
        else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if parsed.get("ok").and_then(Value::as_bool) == Some(false)
            && matches!(
                parsed.get("code").and_then(Value::as_str),
                Some("device_offline" | "device_revoked" | "device_suspended")
            )
        {
            self.invalidate_inventory();
        }
    }

    fn peer_slot(&self, target_device_id: &str) -> Arc<PeerSlot> {
        let mut peers = self
            .peers
            .lock()
            .expect("cross_device_pool peers lock poisoned");
        peers
            .entry(target_device_id.to_owned())
            .or_insert_with(|| Arc::new(PeerSlot::new()))
            .clone()
    }

    fn is_in_cooldown(&self, target_device_id: &str, now: Instant) -> bool {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .expect("cross_device_pool cooldowns lock poisoned");
        let Some(until) = cooldowns.get(target_device_id).copied() else {
            return false;
        };
        if now < until {
            true
        } else {
            cooldowns.remove(target_device_id);
            false
        }
    }

    fn mark_cooldown(&self, target_device_id: &str, now: Instant) {
        if let Ok(mut cooldowns) = self.cooldowns.lock() {
            cooldowns.insert(
                target_device_id.to_owned(),
                now + TAILNET_CIRCUIT_BREAKER_COOLDOWN,
            );
        }
    }

    fn resolve_dial_host(&self, canonical_host: &str) -> String {
        #[cfg(test)]
        if let Some(rewritten) = self.test_endpoint_rewrites.get(canonical_host) {
            return rewritten.clone();
        }
        canonical_host.to_owned()
    }

    fn resolve_dial_url(&self, canonical_host: &str) -> String {
        format!("http://{}/mcp", self.resolve_dial_host(canonical_host))
    }

    fn local_tailnet_status(&self, now: Instant, force_refresh: bool) -> Option<TailnetStatus> {
        if !force_refresh
            && let Ok(guard) = self.local_status_cache.lock()
            && let Some((fetched_at, status)) = guard.as_ref()
            && now.saturating_duration_since(*fetched_at)
                < crate::mcp_stdio_shim::LOCAL_TAILNET_STATUS_CACHE_TTL
        {
            return status.is_running().then(|| status.clone());
        }
        match self.status_provider.local_status() {
            Ok(status) if status.is_running() => {
                if let Ok(mut guard) = self.local_status_cache.lock() {
                    *guard = Some((now, status.clone()));
                }
                Some(status)
            }
            _ => {
                if let Ok(mut guard) = self.local_status_cache.lock() {
                    *guard = None;
                }
                None
            }
        }
    }

    fn ensure_peer_session(
        &self,
        shim: &ShimConfig,
        slot: &PeerSlot,
        target_device_id: &str,
        now: Instant,
    ) -> Result<PeerSessionSnapshot, String> {
        let wall_ms = current_wall_ms();
        if let Ok(guard) = slot.session.lock()
            && let Some(existing) = guard.as_ref()
            && !existing.token.is_expired(now, wall_ms)
        {
            if self.local_tailnet_status(now, false).is_none() {
                drop(guard);
                if let Ok(mut session) = slot.session.lock() {
                    *session = None;
                }
                return Err("local Tailscale LocalAPI is not running".to_owned());
            }
            let snapshot = existing.clone();
            drop(guard);
            if snapshot.token.needs_proactive_renewal(now)
                && let Ok(renewed) = self.refresh_peer_session(shim, slot, target_device_id)
            {
                return Ok(renewed);
            }
            return Ok(snapshot);
        }

        let _handshake_guard = slot
            .handshake_lock
            .lock()
            .map_err(|_| "peer handshake lock poisoned".to_owned())?;
        let now = Instant::now();
        let wall_ms = current_wall_ms();
        if let Ok(guard) = slot.session.lock()
            && let Some(existing) = guard.as_ref()
            && !existing.token.is_expired(now, wall_ms)
        {
            return Ok(existing.clone());
        }

        let local_status = self
            .local_tailnet_status(now, true)
            .ok_or_else(|| "local Tailscale LocalAPI is unavailable or not running".to_owned())?;
        let edge_client = self.edge_client()?;
        let issued = issue_direct_token(edge_client, shim, target_device_id, &local_status)?;
        let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
        let dial_url = self.resolve_dial_url(&canonical_host);
        let client = SafeBlockingClient::new(build_tailnet_client()?);
        let pool_created_at = Instant::now();
        let handshake: PeerHandshake = verify_peer_handshake(
            client.as_client(),
            &dial_url,
            &canonical_host,
            issued.token.as_str(),
            shim,
            target_device_id,
        )?;
        let snapshot = PeerSessionSnapshot {
            endpoint_ip: issued.endpoint_ip,
            endpoint_port: issued.endpoint_port,
            canonical_host,
            dial_url,
            client,
            pool_created_at,
            token: issued,
            pinned_instance: handshake.pinned_instance,
            pinned_generation: handshake.pinned_generation,
            advertised_dedupe_kinds: handshake.advertised_dedupe_kinds,
        };
        if let Ok(mut guard) = slot.session.lock() {
            *guard = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    fn refresh_peer_session(
        &self,
        shim: &ShimConfig,
        slot: &PeerSlot,
        target_device_id: &str,
    ) -> Result<PeerSessionSnapshot, String> {
        let _handshake_guard = slot
            .handshake_lock
            .lock()
            .map_err(|_| "peer handshake lock poisoned".to_owned())?;
        let now = Instant::now();
        let local_status = self
            .local_tailnet_status(now, true)
            .ok_or_else(|| "local Tailscale LocalAPI is unavailable or not running".to_owned())?;
        let edge_client = self.edge_client()?;
        let issued = issue_direct_token(edge_client, shim, target_device_id, &local_status)?;

        if let Ok(mut guard) = slot.session.lock()
            && let Some(existing) = guard.as_mut()
            && existing.endpoint_ip == issued.endpoint_ip
            && existing.endpoint_port == issued.endpoint_port
        {
            existing.token = issued;
            return Ok(existing.clone());
        }

        let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
        let dial_url = self.resolve_dial_url(&canonical_host);
        let client = SafeBlockingClient::new(build_tailnet_client()?);
        let pool_created_at = Instant::now();
        let handshake = verify_peer_handshake(
            client.as_client(),
            &dial_url,
            &canonical_host,
            issued.token.as_str(),
            shim,
            target_device_id,
        )?;
        let snapshot = PeerSessionSnapshot {
            endpoint_ip: issued.endpoint_ip,
            endpoint_port: issued.endpoint_port,
            canonical_host,
            dial_url,
            client,
            pool_created_at,
            token: issued,
            pinned_instance: handshake.pinned_instance,
            pinned_generation: handshake.pinned_generation,
            advertised_dedupe_kinds: handshake.advertised_dedupe_kinds,
        };
        if let Ok(mut guard) = slot.session.lock() {
            *guard = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    fn rehandshake_peer_session(
        &self,
        shim: &ShimConfig,
        slot: &PeerSlot,
        target_device_id: &str,
    ) -> Result<PeerSessionSnapshot, String> {
        let _handshake_guard = slot
            .handshake_lock
            .lock()
            .map_err(|_| "peer handshake lock poisoned".to_owned())?;
        let current = slot
            .session
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| "missing peer session".to_owned())?;
        let handshake = verify_peer_handshake(
            current.client.as_client(),
            &current.dial_url,
            &current.canonical_host,
            current.token.token.as_str(),
            shim,
            target_device_id,
        )?;
        let mut updated = current;
        updated.pinned_instance = handshake.pinned_instance;
        updated.pinned_generation = handshake.pinned_generation;
        updated.advertised_dedupe_kinds = handshake.advertised_dedupe_kinds;
        if let Ok(mut guard) = slot.session.lock() {
            *guard = Some(updated.clone());
        }
        Ok(updated)
    }
}

/// Generate a fresh `client_request_id` for `hm --on` mutating CLI calls so
/// they can take the durable Tailnet direct write path safely.
pub(crate) fn generate_hm_client_request_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(9 + 32);
        hex.push_str("hm-write-");
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        return hex;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = FALLBACK_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("hm-write-{nanos:032x}-{seq}")
}

pub(crate) fn daemon_pool_disabled_by_env() -> bool {
    matches!(
        std::env::var("HERDR_MCP_DISABLE_DAEMON_POOL")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RedactedDaemonToken(pub(crate) String);

impl RedactedDaemonToken {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RedactedDaemonToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug)]
pub(crate) enum DaemonProxyError {
    /// Pre-send local daemon unavailability (connect refused, 503 pool
    /// unavailable / admission, 409 runtime identity mismatch, 401
    /// unauthorized, or 404 on read-only capability probe). Caller may fall
    /// back to in-process direct/Edge.
    Unavailable(#[allow(dead_code)] String),
    /// Remote execution/transport failure or post-send unknown delivery from
    /// the loopback proxy. Caller MUST NOT fall back.
    RemoteFailure(RemoteTransportFailure),
}

#[derive(Debug, Clone)]
pub(crate) struct DaemonInventoryResponse {
    pub(crate) cached: bool,
    pub(crate) inventory: Value,
}

/// Loopback-only HTTP client used by `hm` and `mcp-stdio` to share the resident
/// `herdr-mcp` daemon's warm `CrossDevicePool`.
pub(crate) struct DaemonCrossDeviceClient;

impl DaemonCrossDeviceClient {
    fn build_client() -> Result<reqwest::blocking::Client, DaemonProxyError> {
        reqwest::blocking::Client::builder()
            .connect_timeout(LOCAL_DAEMON_CONNECT_TIMEOUT)
            .timeout(LOCAL_DAEMON_RPC_TIMEOUT)
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(|err| {
                DaemonProxyError::Unavailable(format!("cannot build loopback pool client: {err}"))
            })
    }

    /// Read-only capability probe against `/internal/cross-device/capabilities`
    /// before sending any mutating RPC. Returns `Ok(pool_ready)` when supported.
    pub(crate) fn probe_capabilities(
        port: u16,
        bearer_token: &str,
        expected_instance: &str,
        expected_device_id: &str,
    ) -> Result<bool, DaemonProxyError> {
        let client = Self::build_client()?;
        let url = format!("http://127.0.0.1:{port}/internal/cross-device/capabilities");
        let response = client
            .get(url)
            .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bearer_token}"),
            )
            .header(EXPECTED_INSTANCE_HEADER, expected_instance)
            .header(EXPECTED_DEVICE_ID_HEADER, expected_device_id)
            .send()
            .map_err(|err| Self::classify_send_error(err, false))?;

        let status = response.status();
        let body_bytes = Self::read_bounded_bytes(response).map_err(|_| {
            DaemonProxyError::Unavailable(
                "local daemon /internal/cross-device/capabilities read failed".to_owned(),
            )
        })?;
        let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|_| {
            DaemonProxyError::Unavailable(format!(
                "local daemon /internal/cross-device/capabilities returned non-JSON (HTTP {status})"
            ))
        })?;
        if !status.is_success() || parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Self::classify_http_failure(status, &parsed, true));
        }
        if parsed.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(DaemonProxyError::Unavailable(
                "unsupported local daemon cross-device capabilities version".to_owned(),
            ));
        }
        Ok(parsed
            .get("pool_ready")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    pub(crate) fn fetch_devices(
        port: u16,
        bearer_token: &str,
        expected_instance: &str,
        expected_device_id: &str,
        refresh: bool,
    ) -> Result<DaemonInventoryResponse, DaemonProxyError> {
        let client = Self::build_client()?;
        let url = if refresh {
            format!("http://127.0.0.1:{port}/internal/cross-device/devices?refresh=1")
        } else {
            format!("http://127.0.0.1:{port}/internal/cross-device/devices")
        };
        let response = client
            .get(url)
            .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bearer_token}"),
            )
            .header(EXPECTED_INSTANCE_HEADER, expected_instance)
            .header(EXPECTED_DEVICE_ID_HEADER, expected_device_id)
            .send()
            .map_err(|err| Self::classify_send_error(err, false))?;

        let status = response.status();
        let body_bytes = Self::read_bounded_bytes(response)?;
        let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|_| {
            DaemonProxyError::Unavailable(format!(
                "local daemon /internal/cross-device/devices returned non-JSON (HTTP {status})"
            ))
        })?;
        if !status.is_success() || parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Self::classify_http_failure(status, &parsed, true));
        }
        let cached = parsed
            .get("cached")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inventory = parsed.get("inventory").cloned().unwrap_or(Value::Null);
        Ok(DaemonInventoryResponse { cached, inventory })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_rpc(
        port: u16,
        bearer_token: &str,
        expected_instance: &str,
        expected_device_id: &str,
        target_device_id: &str,
        request: &Value,
        request_id: &Value,
        is_notification: bool,
    ) -> Result<RemoteCallOutcome, DaemonProxyError> {
        let client = Self::build_client()?;
        let url = format!("http://127.0.0.1:{port}/internal/cross-device/rpc");
        let payload = json!({
            "target_device_id": target_device_id,
            "request": request,
            "request_id": request_id,
        });
        let response = client
            .post(url)
            .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bearer_token}"),
            )
            .header(EXPECTED_INSTANCE_HEADER, expected_instance)
            .header(EXPECTED_DEVICE_ID_HEADER, expected_device_id)
            .json(&payload)
            .send()
            .map_err(|err| Self::classify_send_error(err, true))?;

        let status = response.status();
        let body_bytes = Self::read_bounded_bytes(response).map_err(|_| {
            DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: "local daemon /internal/cross-device/rpc body read failed after send"
                    .to_owned(),
                delivery_state: "unknown",
                retryable: false,
            })
        })?;
        let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|_| {
            // Post-send non-JSON (including unstructured 404/413/500) NEVER falls back.
            DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: format!(
                    "local daemon /internal/cross-device/rpc returned non-JSON (HTTP {status})"
                ),
                delivery_state: "unknown",
                retryable: false,
            })
        })?;
        if !status.is_success() || parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Self::classify_http_failure(status, &parsed, false));
        }

        let rpc_response = parsed.get("response").cloned().ok_or_else(|| {
            DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "invalid_runtime_response",
                message: "local daemon /internal/cross-device/rpc missing response".to_owned(),
                delivery_state: "unknown",
                retryable: false,
            })
        })?;
        if let Err(err) = verify_upstream_response(&rpc_response, is_notification, request_id) {
            return Err(DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: err.message,
                delivery_state: "unknown",
                retryable: false,
            }));
        }
        let Some(route_val) = parsed.get("route").filter(|v| v.is_object()) else {
            return Err(DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "invalid_runtime_response",
                message: "local daemon /internal/cross-device/rpc missing route object".to_owned(),
                delivery_state: "unknown",
                retryable: false,
            }));
        };
        let transport = match route_val.get("transport").and_then(Value::as_str) {
            Some("tailnet_direct") => RemoteTransportRoute::TailnetDirect,
            Some("edge") => RemoteTransportRoute::Edge,
            _ => {
                return Err(DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                    code: "invalid_runtime_response",
                    message:
                        "local daemon /internal/cross-device/rpc returned unknown route.transport"
                            .to_owned(),
                    delivery_state: "unknown",
                    retryable: false,
                }));
            }
        };
        let route = RemoteRouteEvidence {
            transport,
            fallback_from_tailnet: route_val
                .get("fallback_from_tailnet")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            peer_instance: route_val
                .get("peer_instance")
                .and_then(Value::as_str)
                .map(str::to_owned),
            peer_runtime_generation: route_val
                .get("peer_runtime_generation")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        Ok(RemoteCallOutcome {
            response: rpc_response,
            route,
        })
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn acquire_attach_endpoint(
        port: u16,
        bearer_token: &str,
        expected_instance: &str,
        expected_device_id: &str,
        target_device_id: &str,
    ) -> Result<DirectAttachEndpoint, DaemonProxyError> {
        let client = Self::build_client()?;
        let url = format!("http://127.0.0.1:{port}/internal/cross-device/attach-endpoint");
        let response = client
            .post(url)
            .header(reqwest::header::HOST, format!("127.0.0.1:{port}"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bearer_token}"),
            )
            .header(EXPECTED_INSTANCE_HEADER, expected_instance)
            .header(EXPECTED_DEVICE_ID_HEADER, expected_device_id)
            .json(&json!({ "target_device_id": target_device_id }))
            .send()
            .map_err(|err| Self::classify_send_error(err, false))?;

        let status = response.status();
        let body_bytes = Self::read_bounded_bytes(response)?;
        let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|_| {
            DaemonProxyError::Unavailable(format!(
                "local daemon /internal/cross-device/attach-endpoint returned non-JSON (HTTP {status})"
            ))
        })?;
        if !status.is_success() || parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Self::classify_http_failure(status, &parsed, true));
        }
        let dial_addr = parsed
            .get("dial_addr")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DaemonProxyError::Unavailable("missing dial_addr in daemon response".to_owned())
            })?
            .to_owned();
        let canonical_host = parsed
            .get("canonical_host")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DaemonProxyError::Unavailable(
                    "missing canonical_host in daemon response".to_owned(),
                )
            })?
            .to_owned();
        let direct_token = parsed
            .get("direct_token")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DaemonProxyError::Unavailable("missing direct_token in daemon response".to_owned())
            })?
            .to_owned();
        Ok(DirectAttachEndpoint::from_parts(
            dial_addr,
            canonical_host,
            direct_token,
        ))
    }

    fn read_bounded_bytes(
        response: reqwest::blocking::Response,
    ) -> Result<Vec<u8>, DaemonProxyError> {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut limited = response.take((MAX_PROXY_RESPONSE_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).map_err(|err| {
            DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: format!("failed reading local daemon response: {err}"),
                delivery_state: "unknown",
                retryable: false,
            })
        })?;
        if buf.len() > MAX_PROXY_RESPONSE_BYTES {
            return Err(DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: "local daemon response exceeded 16 MiB cap".to_owned(),
                delivery_state: "unknown",
                retryable: false,
            }));
        }
        Ok(buf)
    }

    fn classify_send_error(err: reqwest::Error, post_send_is_unknown: bool) -> DaemonProxyError {
        if err.is_connect() || err.is_builder() {
            DaemonProxyError::Unavailable(format!("local daemon unavailable: {err}"))
        } else if post_send_is_unknown {
            DaemonProxyError::RemoteFailure(RemoteTransportFailure {
                code: "delivery_unknown",
                message: format!("local daemon proxy request failed after send: {err}"),
                delivery_state: "unknown",
                retryable: false,
            })
        } else {
            DaemonProxyError::Unavailable(format!("local daemon request failed: {err}"))
        }
    }

    fn classify_http_failure(
        status: StatusCode,
        body: &Value,
        allow_404_unavailable: bool,
    ) -> DaemonProxyError {
        if status == StatusCode::NOT_FOUND && allow_404_unavailable {
            return DaemonProxyError::Unavailable(
                "local daemon does not expose cross-device pool endpoint".to_owned(),
            );
        }
        let ok_is_false = body.get("ok").and_then(Value::as_bool) == Some(false);
        let code_str = body.get("code").and_then(Value::as_str).unwrap_or("");
        let delivery_state = body
            .get("delivery_state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let fallback_disallowed =
            body.get("fallback_allowed").and_then(Value::as_bool) == Some(false);
        let message = body
            .get("message")
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("local daemon cross-device proxy failed")
            .to_owned();

        let is_verified_pre_dispatch_unavailable = ok_is_false
            && delivery_state == "not_delivered"
            && !fallback_disallowed
            && ((status == StatusCode::SERVICE_UNAVAILABLE
                && matches!(
                    code_str,
                    "cross_device_pool_unavailable"
                        | "backend_admission_overloaded"
                        | "backend_admission_failed"
                ))
                || (status == StatusCode::CONFLICT && code_str == "runtime_identity_mismatch")
                || (status == StatusCode::UNAUTHORIZED && code_str == "unauthorized"));
        if is_verified_pre_dispatch_unavailable {
            return DaemonProxyError::Unavailable(message);
        }

        let code: &'static str = match code_str {
            "edge_credential_unsupported" => "edge_credential_unsupported",
            "device_inventory_unavailable" => "device_inventory_unavailable",
            "invalid_runtime_response" => "invalid_runtime_response",
            "runtime_capability_unsupported" => "runtime_capability_unsupported",
            "client_request_id_required" => "client_request_id_required",
            "idempotency_key_required" => "idempotency_key_required",
            "payload_too_large" => "payload_too_large",
            "delivery_unknown" => "delivery_unknown",
            "invalid_params" => "invalid_params",
            _ if delivery_state == "not_delivered" => "transport_error",
            _ => "delivery_unknown",
        };
        let static_delivery = if delivery_state == "not_delivered" {
            "not_delivered"
        } else {
            "unknown"
        };
        let retryable = body
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        DaemonProxyError::RemoteFailure(RemoteTransportFailure {
            code,
            message,
            delivery_state: static_delivery,
            retryable,
        })
    }
}

/// Resolve a display name / alias against a `GET /devices` inventory JSON
/// payload, returning `Some(canonical_device_id)` ONLY when there is a single
/// unambiguous match that is `authorization == "active"`,
/// `scheduling == "enabled"`, and `connection == "online"`.
pub(crate) fn resolve_unique_online_device_from_inventory(
    inventory: &Value,
    raw_selector: &str,
) -> Option<String> {
    if inventory.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let devices = inventory.get("devices").and_then(Value::as_array)?;
    let needle = raw_selector.trim();
    if needle.is_empty() {
        return None;
    }

    let mut matched: Option<(&str, &Value)> = None;
    for item in devices {
        let Some(dev_id) = item
            .get("device_id")
            .and_then(Value::as_str)
            .and_then(|s| normalize_device_id(s).ok().map(|_| s))
        else {
            continue;
        };
        let name_hit = item
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(needle));
        let alias_hit = item
            .get("aliases")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|a| a.eq_ignore_ascii_case(needle))
            });
        if name_hit || alias_hit {
            if matched.is_some() {
                // Ambiguous display name across multiple devices -> never guess locally.
                return None;
            }
            matched = Some((dev_id, item));
        }
    }

    let (dev_id, item) = matched?;
    let auth_ok = item
        .get("authorization")
        .and_then(Value::as_str)
        .unwrap_or("active")
        == "active";
    let sched_ok = item
        .get("scheduling")
        .and_then(Value::as_str)
        .unwrap_or("enabled")
        == "enabled";
    let online_ok = item
        .get("connection")
        .and_then(Value::as_str)
        .is_some_and(|c| c == "online");
    if auth_ok && sched_ok && online_ok {
        normalize_device_id(dev_id).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
    const PEER_DEV: &str = "dev_01J9Z000000000000000000002";

    struct FakeStatusProvider {
        running: bool,
    }

    impl SendTailnetStatusProvider for FakeStatusProvider {
        fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
            if !self.running {
                return Err(LocalApiError::Unavailable("stopped".to_owned()));
            }
            Ok(TailnetStatus {
                backend_state: "Running".to_owned(),
                self_node_stable_id: "node-local-1".to_owned(),
                self_user_id: "42".to_owned(),
                tailscale_ipv4s: vec!["100.64.0.1".parse().unwrap()],
            })
        }
    }

    fn test_cfg(edge_origin: String) -> CrossDeviceClientConfig {
        CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            edge_origin,
            "sec_pool_test_secret".to_owned(),
            crate::contract::identity().unwrap().epoch as u64,
            crate::contract::identity().unwrap().hash,
        )
    }

    fn spawn_scripted_http<F>(handler: F) -> (String, std::thread::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> Option<(u16, String)> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let handler = Arc::clone(&handler);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                    let mut body_buf = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_buf);
                    }
                    let body_str = String::from_utf8_lossy(&body_buf).into_owned();
                    let mut stream = stream;
                    match handler(&method, &path, &body_str) {
                        Some((status, json_body)) => {
                            let resp = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                                json_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        None => {
                            // Drop connection immediately after reading request to simulate post-send drop.
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn pool_inventory_caches_refreshes_and_invalidates() {
        let devices_calls = Arc::new(AtomicUsize::new(0));
        let devices_calls_srv = Arc::clone(&devices_calls);
        let (origin, _srv) = spawn_scripted_http(move |method, path, _| {
            if method == "GET" && path == "/devices" {
                let n = devices_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                Some((
                    200,
                    json!({
                        "ok": true,
                        "devices": [{
                            "device_id": PEER_DEV,
                            "name": format!("peer-{n}"),
                            "authorization": "active",
                            "scheduling": "enabled",
                            "connection": "online"
                        }]
                    })
                    .to_string(),
                ))
            } else {
                Some((404, "{}".to_owned()))
            }
        });

        let pool = CrossDevicePool::new(test_cfg(origin)).unwrap();
        let (inv1, cached1) = pool.inventory(false).unwrap();
        assert!(!cached1);
        assert_eq!(inv1["devices"][0]["name"], "peer-1");
        assert_eq!(devices_calls.load(Ordering::SeqCst), 1);

        let (inv2, cached2) = pool.inventory(false).unwrap();
        assert!(cached2);
        assert_eq!(inv2["devices"][0]["name"], "peer-1");
        assert_eq!(devices_calls.load(Ordering::SeqCst), 1);

        let (inv3, cached3) = pool.inventory(true).unwrap();
        assert!(!cached3);
        assert_eq!(inv3["devices"][0]["name"], "peer-2");
        assert_eq!(devices_calls.load(Ordering::SeqCst), 2);

        pool.invalidate_inventory();
        let (inv4, cached4) = pool.inventory(false).unwrap();
        assert!(!cached4);
        assert_eq!(inv4["devices"][0]["name"], "peer-3");
        assert_eq!(devices_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn pool_coalesces_concurrent_handshakes_and_routes_tailnet_write_then_fails_closed_on_drop() {
        let dt_calls = Arc::new(AtomicUsize::new(0));
        let edge_mcp_calls = Arc::new(AtomicUsize::new(0));
        let peer_discover_calls = Arc::new(AtomicUsize::new(0));
        let peer_write_calls = Arc::new(AtomicUsize::new(0));
        let drop_next_write = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let peer_disc_srv = Arc::clone(&peer_discover_calls);
        let peer_write_srv = Arc::clone(&peer_write_calls);
        let drop_srv = Arc::clone(&drop_next_write);
        let identity = crate::contract::identity().unwrap();
        let (peer_origin, _peer_srv) = spawn_scripted_http(move |method, path, body| {
            if method != "POST" || path != "/mcp" {
                return Some((404, "{}".to_owned()));
            }
            let req: Value = serde_json::from_str(body).unwrap();
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            match req.get("method").and_then(Value::as_str) {
                Some("server/discover") => {
                    peer_disc_srv.fetch_add(1, Ordering::SeqCst);
                    Some((
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "_meta": {
                                    "herdr_device_id": PEER_DEV,
                                    "herdr_contract_epoch": identity.epoch,
                                    "herdr_contract_hash": identity.hash,
                                    "herdr_instance": "default",
                                    "herdr_runtime_generation": "rust-peer-1",
                                    "herdr_capabilities": [
                                        crate::mcp::RUNTIME_IDENTITY_FENCE_CAPABILITY,
                                        crate::durable_request_ledger::HERDR_CALL_CLIENT_REQUEST_KIND,
                                    ],
                                }
                            }
                        })
                        .to_string(),
                    ))
                }
                Some("tools/call") => {
                    if drop_srv.load(Ordering::SeqCst) {
                        return None;
                    }
                    peer_write_srv.fetch_add(1, Ordering::SeqCst);
                    Some((
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": json!({"ok": true, "delivery_state": "delivered"}).to_string()
                                }]
                            }
                        })
                        .to_string(),
                    ))
                }
                _ => Some((404, "{}".to_owned())),
            }
        });

        let dt_srv = Arc::clone(&dt_calls);
        let edge_mcp_srv = Arc::clone(&edge_mcp_calls);
        let (edge_origin, _edge_srv) = spawn_scripted_http(move |method, path, _| {
            if method == "POST" && path == "/devices/direct-tokens/issue" {
                dt_srv.fetch_add(1, Ordering::SeqCst);
                let now_ms = current_wall_ms();
                Some((
                    200,
                    json!({
                        "ok": true,
                        "token": "dt1.pool_test_direct_token_0123456789",
                        "target_device_id": PEER_DEV,
                        "iat_ms": now_ms,
                        "exp_ms": now_ms + 300_000,
                        "target_tailnet_endpoint": { "ip": "100.64.2.2", "port": 8773 }
                    })
                    .to_string(),
                ))
            } else if method == "POST" && path == "/mcp" {
                edge_mcp_srv.fetch_add(1, Ordering::SeqCst);
                Some((500, "{}".to_owned()))
            } else {
                Some((404, "{}".to_owned()))
            }
        });

        let peer_addr = peer_origin.strip_prefix("http://").unwrap().to_owned();
        let rewrites = HashMap::from([("100.64.2.2:8773".to_owned(), peer_addr)]);
        let pool = Arc::new(
            CrossDevicePool::new_for_test(
                test_cfg(edge_origin),
                Arc::new(FakeStatusProvider { running: true }),
                rewrites,
            )
            .unwrap(),
        );

        let mut handles = Vec::new();
        for i in 0..4 {
            let pool = Arc::clone(&pool);
            handles.push(std::thread::spawn(move || {
                let req_id = json!(format!("w-{i}"));
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {
                        "name": "herdr_call",
                        "arguments": {
                            "device": PEER_DEV,
                            "method": "herdr_mcp.terminal.send",
                            "client_request_id": format!("cr-{i}"),
                            "params": { "target": "core:t1", "text": "hi" }
                        }
                    }
                });
                pool.dispatch_rpc(PEER_DEV, &req, &req_id).unwrap()
            }));
        }
        for h in handles {
            let out = h.join().unwrap();
            assert_eq!(out.route.transport, RemoteTransportRoute::TailnetDirect);
        }
        assert_eq!(dt_calls.load(Ordering::SeqCst), 1);
        assert_eq!(peer_discover_calls.load(Ordering::SeqCst), 1);
        assert_eq!(peer_write_calls.load(Ordering::SeqCst), 4);
        assert_eq!(edge_mcp_calls.load(Ordering::SeqCst), 0);

        // Post-send drop MUST fail closed with delivery_state=unknown and zero Edge fallback.
        drop_next_write.store(true, Ordering::SeqCst);
        let req_id = json!("w-drop");
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": {
                    "device": PEER_DEV,
                    "method": "herdr_mcp.terminal.send",
                    "client_request_id": "cr-drop",
                    "params": { "target": "core:t1", "text": "drop" }
                }
            }
        });
        let err = pool.dispatch_rpc(PEER_DEV, &req, &req_id).unwrap_err();
        assert_eq!(err.delivery_state, "unknown");
        assert_eq!(edge_mcp_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unique_online_device_resolution_rejects_ambiguous_and_offline() {
        let inv = json!({
            "ok": true,
            "devices": [
                {
                    "device_id": LOCAL_DEV,
                    "name": "alpha-node",
                    "authorization": "active",
                    "scheduling": "enabled",
                    "connection": "online"
                },
                {
                    "device_id": PEER_DEV,
                    "name": "dup-node",
                    "authorization": "active",
                    "scheduling": "enabled",
                    "connection": "online"
                },
                {
                    "device_id": "dev_01J9Z000000000000000000003",
                    "name": "dup-node",
                    "authorization": "active",
                    "scheduling": "enabled",
                    "connection": "online"
                },
                {
                    "device_id": "dev_01J9Z000000000000000000004",
                    "name": "offline-node",
                    "authorization": "active",
                    "scheduling": "enabled",
                    "connection": "offline"
                }
            ]
        });
        assert_eq!(
            resolve_unique_online_device_from_inventory(&inv, "Alpha-Node").as_deref(),
            Some(LOCAL_DEV)
        );
        assert_eq!(
            resolve_unique_online_device_from_inventory(&inv, "dup-node"),
            None
        );
        assert_eq!(
            resolve_unique_online_device_from_inventory(&inv, "offline-node"),
            None
        );
    }

    #[test]
    fn daemon_client_capabilities_404_and_rpc_correlation_contracts() {
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_srv = Arc::clone(&mode);
        let (origin, _srv) = spawn_scripted_http(move |method, path, _| {
            let m = mode_srv.load(Ordering::SeqCst);
            match (method, path, m) {
                ("GET", "/internal/cross-device/capabilities", 0) => {
                    Some((404, "not found".to_owned()))
                }
                ("GET", "/internal/cross-device/capabilities", 1) => Some((
                    200,
                    json!({"ok": true, "version": 1, "pool_ready": false}).to_string(),
                )),
                ("GET", "/internal/cross-device/capabilities", _) => Some((
                    200,
                    json!({"ok": true, "version": 1, "pool_ready": true}).to_string(),
                )),
                ("POST", "/internal/cross-device/rpc", 2) => Some((404, "plain 404".to_owned())),
                ("POST", "/internal/cross-device/rpc", 3) => Some((
                    503,
                    json!({
                        "ok": false,
                        "code": "cross_device_pool_unavailable",
                        "delivery_state": "not_delivered",
                        "fallback_allowed": false
                    })
                    .to_string(),
                )),
                ("POST", "/internal/cross-device/rpc", 4) => Some((
                    200,
                    json!({
                        "ok": true,
                        "response": {"jsonrpc": "2.0", "id": "wrong-id", "result": {"ok": true}},
                        "route": {"transport": "tailnet_direct", "fallback_from_tailnet": false}
                    })
                    .to_string(),
                )),
                ("POST", "/internal/cross-device/rpc", 5) => Some((
                    200,
                    json!({
                        "ok": true,
                        "response": {"jsonrpc": "2.0", "id": "req-1", "result": {"ok": true}},
                        "route": {"transport": "mystery_bus"}
                    })
                    .to_string(),
                )),
                ("POST", "/internal/cross-device/rpc", 6) => Some((
                    413,
                    json!({
                        "ok": false,
                        "code": "payload_too_large",
                        "delivery_state": "not_delivered",
                        "fallback_allowed": false,
                        "error": "too big"
                    })
                    .to_string(),
                )),
                _ => Some((404, "{}".to_owned())),
            }
        });
        let port: u16 = origin
            .strip_prefix("http://127.0.0.1:")
            .unwrap()
            .parse()
            .unwrap();
        let req_id = json!("req-1");
        let req = json!({"jsonrpc": "2.0", "id": req_id, "method": "tools/list", "params": {}});

        // 0: capabilities 404 -> Unavailable (safe read-only probe)
        assert!(matches!(
            DaemonCrossDeviceClient::probe_capabilities(port, "tok", "default", LOCAL_DEV),
            Err(DaemonProxyError::Unavailable(_))
        ));
        // 1: capabilities pool_ready=false -> Ok(false)
        mode.store(1, Ordering::SeqCst);
        assert!(
            !DaemonCrossDeviceClient::probe_capabilities(port, "tok", "default", LOCAL_DEV)
                .unwrap()
        );
        // 2: POST /rpc unstructured 404 -> RemoteFailure(delivery_unknown), NEVER Unavailable
        mode.store(2, Ordering::SeqCst);
        match DaemonCrossDeviceClient::dispatch_rpc(
            port, "tok", "default", LOCAL_DEV, PEER_DEV, &req, &req_id, false,
        ) {
            Err(DaemonProxyError::RemoteFailure(err)) => {
                assert_eq!(err.code, "delivery_unknown");
                assert_eq!(err.delivery_state, "unknown");
            }
            other => panic!("expected RemoteFailure on 404 POST /rpc, got {other:?}"),
        }
        // 3: 503 with fallback_allowed=false -> RemoteFailure (never Unavailable)
        mode.store(3, Ordering::SeqCst);
        assert!(matches!(
            DaemonCrossDeviceClient::dispatch_rpc(
                port, "tok", "default", LOCAL_DEV, PEER_DEV, &req, &req_id, false,
            ),
            Err(DaemonProxyError::RemoteFailure(_))
        ));
        // 4: mismatched JSON-RPC response id -> RemoteFailure(delivery_unknown)
        mode.store(4, Ordering::SeqCst);
        assert!(matches!(
            DaemonCrossDeviceClient::dispatch_rpc(
                port, "tok", "default", LOCAL_DEV, PEER_DEV, &req, &req_id, false,
            ),
            Err(DaemonProxyError::RemoteFailure(err)) if err.delivery_state == "unknown"
        ));
        // 5: unknown route.transport -> RemoteFailure(invalid_runtime_response, unknown)
        mode.store(5, Ordering::SeqCst);
        assert!(matches!(
            DaemonCrossDeviceClient::dispatch_rpc(
                port, "tok", "default", LOCAL_DEV, PEER_DEV, &req, &req_id, false,
            ),
            Err(DaemonProxyError::RemoteFailure(err)) if err.code == "invalid_runtime_response" && err.delivery_state == "unknown"
        ));
        // 6: 413 payload_too_large -> RemoteFailure(payload_too_large, not_delivered)
        mode.store(6, Ordering::SeqCst);
        assert!(matches!(
            DaemonCrossDeviceClient::dispatch_rpc(
                port, "tok", "default", LOCAL_DEV, PEER_DEV, &req, &req_id, false,
            ),
            Err(DaemonProxyError::RemoteFailure(err)) if err.code == "payload_too_large" && err.delivery_state == "not_delivered"
        ));
    }
}
