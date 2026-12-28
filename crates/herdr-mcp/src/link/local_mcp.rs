//! Async local MCP runtime transport for the staged Rust Link runner.
//!
//! This mirrors `src/link/local-mcp-transport.ts`: every dispatch is one
//! sessionless JSON-RPC POST to a loopback MCP endpoint. Requests and response
//! bodies are bounded, cancellation is request-scoped, JSON-RPC ids are exact,
//! and remote bodies/messages never enter local transport errors.
//!
//! This module is staged library code only. It does not own WebSockets,
//! generation activation, daemon/service mutation, credential persistence, or
//! production cutover.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Map, Number, Value, json};
use tokio::sync::watch;
use url::Url;

#[cfg(unix)]
use http_body_util::{BodyExt, Full};
#[cfg(unix)]
use hyper::body::Bytes;
#[cfg(unix)]
use hyper::client::conn::http1;
#[cfg(unix)]
use hyper::header::HOST;
#[cfg(unix)]
use hyper_util::rt::TokioIo;
#[cfg(unix)]
use tokio::net::UnixStream;

use super::request_core::{
    RuntimeRequest, apply_exec_settlement_grace, dedupe_kinds_from_discover,
};
use crate::relay::protocol::RuntimeContractInfo;

pub const LOCAL_MCP_DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8772/mcp";
// 16 MiB: covers the contract-legal maximum result (fs_read reads[] of
// 32 x 256 KiB content ~= 8 MiB plus envelope) so oversized results reach the
// transport degradation path that preserves `session_id` instead of dying
// here as `local_mcp_response_too_large`.
pub const LOCAL_MCP_DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const LOCAL_MCP_DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const LOCAL_MCP_MAX_TIMEOUT_MS: u64 = 120_000;
/// Runtime execution contract epoch implemented by the local managed runtime.
pub const LOCAL_MCP_CONTRACT_EPOCH: u64 = 7;

pub fn default_endpoint_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

pub fn default_endpoint_for_instance(instance: &crate::instance::InstanceId) -> String {
    default_endpoint_for_port(instance.default_port())
}

pub fn endpoint_targets_port(endpoint: &str, target_port: u16) -> bool {
    Url::parse(endpoint.trim())
        .ok()
        .and_then(|url| url.port_or_known_default())
        .is_some_and(|port| port == target_port)
}

const LOCAL_MCP_RUNTIME_GENERATION_HEADER: &str = "x-herdr-runtime-generation";
const EDGE_WEBCHAT_CONTROL_GRANTS_HEADER: &str = "x-herdr-edge-webchat-control-grants";
const EDGE_WEBCHAT_AUTHORIZATION_HEADER: &str = "x-herdr-edge-webchat-authorization";
const EDGE_BROWSER_CALLER_SESSION_HEADER: &str = "x-herdr-edge-browser-caller-session";
const EDGE_PAGE_ASSIST_GRANTS_HEADER: &str = "x-herdr-edge-page-assist-grants";
const EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER: &str =
    "x-herdr-edge-caller-browser-on-other-device";
const EDGE_RELAYED_SOURCE_TURN_HEADER: &str = "x-herdr-edge-relayed-source-turn";
const EDGE_EXPECTED_RUNTIME_GENERATION_HEADER: &str = "x-herdr-edge-expected-runtime-generation";
const MAX_RELAYED_SOURCE_TURN_TTL_MS: i64 = crate::mcp::RELAYED_SOURCE_TURN_MAX_TTL_MS;
const LOCAL_MCP_MIN_FRAME_BYTES: usize = 64;
const LOCAL_MCP_MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub mod code {
    pub const BAD_REQUEST: &str = "local_mcp_bad_request";
    pub const DUPLICATE_REQUEST: &str = "local_mcp_duplicate_request";
    pub const REQUEST_TOO_LARGE: &str = "local_mcp_request_too_large";
    pub const TIMEOUT: &str = "local_mcp_timeout";
    pub const CANCELLED: &str = "local_mcp_cancelled";
    pub const UNREACHABLE: &str = "local_mcp_unreachable";
    pub const HTTP_ERROR: &str = "local_mcp_http_error";
    pub const RESPONSE_TOO_LARGE: &str = "local_mcp_response_too_large";
    pub const MALFORMED_RESPONSE: &str = "local_mcp_malformed_response";
    pub const ID_MISMATCH: &str = "local_mcp_id_mismatch";
    pub const JSONRPC_ERROR: &str = "local_mcp_jsonrpc_error";
    pub const RUNTIME_GENERATION_MISMATCH: &str = "local_mcp_runtime_generation_mismatch";
}

/// 1.2 S0: correlation id header the runtime echoes back in tool result envelopes.
const REQUEST_ID_HEADER: &str = "x-herdr-request-id";
/// 1.2 S0: transport label for the frame this link forwards to the runtime.
const TRANSPORT_HEADER: &str = "x-herdr-transport";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalMcpConfigError {
    MissingBearerToken,
    MissingContractHash,
    UnsupportedContractEpoch,
    InvalidEndpoint,
    UnsupportedScheme,
    NonLoopbackEndpoint,
    ClientBuildFailed,
}

#[derive(Clone)]
pub struct LocalMcpConfig {
    pub endpoint: String,
    pub bearer_token: String,
    pub contract_hash: String,
    pub contract_epoch: u64,
    pub runtime_version: Option<String>,
    pub runtime_commit: Option<String>,
    pub runtime_generation: Option<String>,
    pub herdr_version: Option<String>,
    pub herdr_protocol: Option<String>,
    pub allow_non_loopback: bool,
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
    pub max_frame_bytes: usize,
    pub health_method: String,
    pub health_params: Value,
    pub trusted_ipc_socket: Option<PathBuf>,
}

impl LocalMcpConfig {
    pub fn new(bearer_token: impl Into<String>, contract_hash: impl Into<String>) -> Self {
        let discovered = crate::paths::RuntimePaths::discover().ok();
        let endpoint = discovered
            .as_ref()
            .map(|paths| default_endpoint_for_instance(&paths.instance))
            .unwrap_or_else(|| LOCAL_MCP_DEFAULT_ENDPOINT.to_owned());
        Self {
            endpoint,
            bearer_token: bearer_token.into(),
            contract_hash: contract_hash.into(),
            contract_epoch: LOCAL_MCP_CONTRACT_EPOCH,
            runtime_version: None,
            runtime_commit: None,
            runtime_generation: None,
            herdr_version: None,
            herdr_protocol: None,
            allow_non_loopback: false,
            default_timeout_ms: LOCAL_MCP_DEFAULT_TIMEOUT_MS,
            max_timeout_ms: LOCAL_MCP_MAX_TIMEOUT_MS,
            max_frame_bytes: LOCAL_MCP_DEFAULT_MAX_FRAME_BYTES,
            health_method: "server/discover".to_owned(),
            health_params: Value::Object(Map::new()),
            trusted_ipc_socket: discovered.map(|paths| paths.config_dir.join("extension.sock")),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeToolResult {
    Success {
        result: Option<Value>,
    },
    Failure {
        code: String,
        retryable: bool,
        message: String,
        details: Option<Value>,
    },
}

impl RuntimeToolResult {
    pub fn failure_code(&self) -> Option<&str> {
        match self {
            Self::Success { .. } => None,
            Self::Failure { code, .. } => Some(code),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHealth {
    pub healthy: bool,
    pub details: Option<String>,
}

pub trait LinkRuntimeTransport: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn runtime_info(&self) -> RuntimeContractInfo;
    /// Reserve the generation that owns this request at accept time.
    ///
    /// Static transports use their configured generation. Generation-aware
    /// transports override this method so the returned lease comes from the
    /// same ownership fence that controls activation/draining.
    fn begin_request_lease(&self, _request_id: &str) -> Result<String, String> {
        self.runtime_info()
            .runtime_generation
            .ok_or_else(|| "runtime generation is unavailable".to_owned())
    }
    fn dispatch_request(
        &self,
        request: RuntimeRequest,
    ) -> impl std::future::Future<Output = RuntimeToolResult> + Send;
    /// Dispatch a request on the generation reserved by `begin_request_lease`.
    /// Static transports cannot switch generations, so their default behavior
    /// is the ordinary dispatch path. Runtime generation managers override this
    /// to route by the reserved generation instead of re-reading current active.
    fn dispatch_request_with_lease(
        &self,
        request: RuntimeRequest,
        _generation: String,
    ) -> impl std::future::Future<Output = RuntimeToolResult> + Send {
        self.dispatch_request(request)
    }
    fn cancel_request(
        &self,
        request_id: &str,
        reason: &str,
    ) -> impl std::future::Future<Output = ()> + Send;
    fn get_health(&self) -> impl std::future::Future<Output = RuntimeHealth> + Send;
    /// Dedupe kinds from the bound runtime's `server/discover`
    /// `_meta.herdr_capabilities`. Empty when discover cannot be read, the
    /// field is absent, or the response names a different runtime generation.
    /// Callers must not infer kinds from version or contract epoch.
    fn discover_dedupe_kinds(&self) -> impl std::future::Future<Output = Vec<String>> + Send {
        std::future::ready(Vec::new())
    }
}

#[derive(Clone)]
struct AbortEntry {
    nonce: u64,
    cancel_tx: watch::Sender<bool>,
}

struct RoutedDispatchContext {
    force_trusted_ipc: bool,
    /// 1.2 S0: Edge frame `request_id`, forwarded so the runtime can echo it in
    /// the result envelope and structured activity record.
    request_id: Option<String>,
    /// 1.2 S0: true when this frame arrived from the Edge relay (as opposed to a
    /// local CLI read/worker call that merely traverses the link).
    forwarded_from_edge: bool,
    webchat_grants_header: Option<String>,
    page_assist_grants_header: Option<String>,
    authorization_header: Option<String>,
    browser_caller_session_header: Option<String>,
    caller_browser_on_other_device_header: Option<String>,
    relayed_source_turn_header: Option<String>,
}

pub struct LocalMcpTransport {
    endpoint: Url,
    bearer_token: String,
    contract_hash: String,
    runtime_version: Option<String>,
    runtime_commit: Option<String>,
    runtime_generation: Option<String>,
    herdr_version: Option<String>,
    herdr_protocol: Option<String>,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
    max_frame_bytes: usize,
    health_method: String,
    health_params: Value,
    trusted_ipc_socket: Option<PathBuf>,
    client: reqwest::Client,
    discovered_version: RwLock<Option<String>>,
    in_flight: Mutex<BTreeMap<String, AbortEntry>>,
    id_counter: AtomicU64,
    nonce_counter: AtomicU64,
}

impl LocalMcpTransport {
    pub fn new(config: LocalMcpConfig) -> Result<Self, LocalMcpConfigError> {
        if config.bearer_token.is_empty() {
            return Err(LocalMcpConfigError::MissingBearerToken);
        }
        if config.contract_hash.is_empty() {
            return Err(LocalMcpConfigError::MissingContractHash);
        }
        if config.contract_epoch != LOCAL_MCP_CONTRACT_EPOCH {
            return Err(LocalMcpConfigError::UnsupportedContractEpoch);
        }
        let endpoint =
            Url::parse(&config.endpoint).map_err(|_| LocalMcpConfigError::InvalidEndpoint)?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(LocalMcpConfigError::UnsupportedScheme);
        }
        let host = endpoint
            .host_str()
            .ok_or(LocalMcpConfigError::InvalidEndpoint)?;
        if !config.allow_non_loopback && !is_loopback_host(host) {
            return Err(LocalMcpConfigError::NonLoopbackEndpoint);
        }

        // Redirects are disabled deliberately: a loopback endpoint must never
        // forward the bearer credential to another origin. Loopback endpoints
        // also bypass ambient HTTP/system proxies so local MCP traffic never
        // routes through an external proxy or blocks on OS proxy discovery.
        let mut client_builder =
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if is_loopback_host(host) {
            client_builder = client_builder.no_proxy();
        }
        let client = client_builder
            .build()
            .map_err(|_| LocalMcpConfigError::ClientBuildFailed)?;
        let default_timeout_ms = config.default_timeout_ms.max(1);
        let max_timeout_ms = config.max_timeout_ms.max(1);
        let max_frame_bytes = config
            .max_frame_bytes
            .clamp(LOCAL_MCP_MIN_FRAME_BYTES, LOCAL_MCP_MAX_FRAME_BYTES);
        let health_method = if config.health_method.is_empty() {
            "server/discover".to_owned()
        } else {
            config.health_method
        };

        Ok(Self {
            endpoint,
            bearer_token: config.bearer_token,
            contract_hash: config.contract_hash,
            runtime_version: config.runtime_version,
            runtime_commit: config.runtime_commit,
            runtime_generation: config.runtime_generation,
            herdr_version: config.herdr_version,
            herdr_protocol: config.herdr_protocol,
            default_timeout_ms,
            max_timeout_ms,
            max_frame_bytes,
            health_method,
            health_params: config.health_params,
            trusted_ipc_socket: config.trusted_ipc_socket,
            client,
            discovered_version: RwLock::new(None),
            in_flight: Mutex::new(BTreeMap::new()),
            id_counter: AtomicU64::new(0),
            nonce_counter: AtomicU64::new(0),
        })
    }

    fn next_rpc_id(&self) -> String {
        let id = self.id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("local-{id}")
    }

    fn next_nonce(&self) -> u64 {
        self.nonce_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn lock_in_flight(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, AbortEntry>> {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn discovered_version(&self) -> Option<String> {
        self.discovered_version
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn cache_discovered_version(&self, value: String) {
        *self
            .discovered_version
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
    }

    pub(crate) fn observed_runtime_version(&self) -> Option<String> {
        self.discovered_version()
    }

    fn runtime_snapshot(&self) -> RuntimeContractInfo {
        RuntimeContractInfo {
            runtime_version: self
                .runtime_version
                .clone()
                .or_else(|| self.discovered_version())
                .unwrap_or_else(|| "unknown".to_owned()),
            runtime_commit: self.runtime_commit.clone(),
            runtime_generation: self.runtime_generation.clone(),
            contract_epoch: Number::from(LOCAL_MCP_CONTRACT_EPOCH),
            contract_hash: Some(self.contract_hash.clone()),
            herdr_version: self.herdr_version.clone(),
            herdr_protocol: self.herdr_protocol.clone(),
        }
    }

    fn webchat_control_grants_header(
        trace: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("webchat_control_grants")) else {
            return Ok(None);
        };
        let items = value.as_array().ok_or(())?;
        if items.is_empty() {
            return Ok(None);
        }
        if items.len() > 32 {
            return Err(());
        }
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            let object = item.as_object().ok_or(())?;
            const ALLOWED_GRANT_KEYS: &[&str] =
                &["endpoint_ref", "provider", "account_ref", "device_id"];
            if !object.contains_key("endpoint_ref")
                || !object.contains_key("provider")
                || !object.contains_key("account_ref")
                || object
                    .keys()
                    .any(|key| !ALLOWED_GRANT_KEYS.contains(&key.as_str()))
            {
                return Err(());
            }
            let endpoint_ref = object
                .get("endpoint_ref")
                .and_then(Value::as_str)
                .ok_or(())?;
            let provider = object.get("provider").and_then(Value::as_str).ok_or(())?;
            let account_ref = object
                .get("account_ref")
                .and_then(Value::as_str)
                .ok_or(())?;
            let device_id = match object.get("device_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) if valid_grant_ref(raw, 128) && raw == raw.trim() => {
                    Some(raw.as_str())
                }
                _ => return Err(()),
            };
            // A wildcard endpoint is not per-endpoint authority. A pre-#713
            // Edge derives the `*/*/*` tuple from a wildcard Page Assist row,
            // so drop the row here rather than forwarding it as device scope.
            if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
                continue;
            }
            // Provider `*` is the WebChat control wildcard (exact endpoint, any
            // provider); this runtime advertises `webchat_control.any_provider`.
            if !valid_grant_ref(endpoint_ref, 96)
                || !(valid_grant_provider(provider) || provider == "*")
                || !valid_grant_ref(account_ref, 96)
            {
                return Err(());
            }
            let mut grant_obj = json!({
                "endpoint_ref": endpoint_ref,
                "provider": provider,
                "account_ref": account_ref,
            });
            if let Some(dev_id) = device_id
                && let Some(map) = grant_obj.as_object_mut()
            {
                map.insert("device_id".to_owned(), json!(dev_id));
            }
            normalized.push(grant_obj);
        }
        serde_json::to_string(&normalized).map(Some).map_err(|_| ())
    }

    fn page_assist_grants_header(trace: Option<&Map<String, Value>>) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("page_assist_grants")) else {
            return Ok(None);
        };
        let items = value.as_array().ok_or(())?;
        if items.is_empty() {
            return Ok(None);
        }
        if items.len() > 32 {
            return Err(());
        }
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            let object = item.as_object().ok_or(())?;
            if object.len() != 1 || !object.contains_key("endpoint_ref") {
                return Err(());
            }
            let endpoint_ref = object
                .get("endpoint_ref")
                .and_then(Value::as_str)
                .ok_or(())?;
            // Page Assist is per-endpoint authority only; a wildcard row is
            // dropped so it can never derive device-wide WebChat control.
            if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
                continue;
            }
            if !valid_grant_ref(endpoint_ref, 96) {
                return Err(());
            }
            normalized.push(json!({ "endpoint_ref": endpoint_ref }));
        }
        serde_json::to_string(&normalized).map(Some).map_err(|_| ())
    }

    /// #774: the Edge forwards one non-secret marker, and only when the caller
    /// browser is on another enrolled device. A present-but-not-`true` value is
    /// invalid: the marker never carries a device id or any other identifier.
    fn caller_browser_on_other_device_header(
        trace: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("caller_browser_on_other_device"))
        else {
            return Ok(None);
        };
        if value != &Value::Bool(true) {
            return Err(());
        }
        Ok(Some("true".to_owned()))
    }

    /// #775 / #921: privacy-preserving relayed source-turn evidence forwarded by
    /// Edge when the caller browser is on another enrolled device. Never carries
    /// raw prompt text; bounded TTL (`<= 24h`).
    fn relayed_source_turn_header(
        trace: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("relayed_source_turn")) else {
            return Ok(None);
        };
        let object = value.as_object().ok_or(())?;
        const ALLOWED_KEYS: &[&str] = &[
            "owning_device_id",
            "session_ref",
            "user_text_sha256",
            "expected_generation",
            "observed_at",
            "expires_at",
            "provider",
            "endpoint_ref",
        ];
        if object
            .keys()
            .any(|key| !ALLOWED_KEYS.contains(&key.as_str()))
        {
            return Err(());
        }
        let valid_ref = |raw: &str, max_len: usize| -> bool {
            !raw.is_empty()
                && raw.len() <= max_len
                && raw == raw.trim()
                && !raw.chars().any(char::is_control)
        };
        let owning_device_id = object
            .get("owning_device_id")
            .and_then(Value::as_str)
            .filter(|v| valid_ref(v, 128))
            .ok_or(())?;
        let session_ref = object
            .get("session_ref")
            .and_then(Value::as_str)
            .filter(|v| valid_ref(v, 96))
            .ok_or(())?;
        let user_text_sha256 = object
            .get("user_text_sha256")
            .and_then(Value::as_str)
            .filter(|v| v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()))
            .map(|v| v.to_ascii_lowercase())
            .ok_or(())?;
        let expected_generation = object
            .get("expected_generation")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .ok_or(())?;
        let observed_at = object
            .get("observed_at")
            .and_then(Value::as_i64)
            .filter(|v| *v >= 0)
            .ok_or(())?;
        let expires_at = object
            .get("expires_at")
            .and_then(Value::as_i64)
            .filter(|v| {
                *v > 0
                    && *v >= observed_at
                    && v.saturating_sub(observed_at) <= MAX_RELAYED_SOURCE_TURN_TTL_MS
            })
            .ok_or(())?;
        let provider = object
            .get("provider")
            .and_then(Value::as_str)
            .filter(|v| {
                !v.is_empty()
                    && v.len() <= 32
                    && v.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-')
                    })
            })
            .ok_or(())?;
        let endpoint_ref = match object.get("endpoint_ref") {
            None | Some(Value::Null) => None,
            Some(Value::String(ep)) if valid_ref(ep, 128) && ep != "*" => Some(ep.as_str()),
            _ => return Err(()),
        };
        let mut normalized = json!({
            "owning_device_id": owning_device_id,
            "session_ref": session_ref,
            "user_text_sha256": user_text_sha256,
            "expected_generation": expected_generation,
            "observed_at": observed_at,
            "expires_at": expires_at,
            "provider": provider,
        });
        if let Some(ep) = endpoint_ref
            && let Some(map) = normalized.as_object_mut()
        {
            map.insert("endpoint_ref".to_owned(), json!(ep));
        }
        serde_json::to_string(&normalized).map(Some).map_err(|_| ())
    }

    fn webchat_authorization_header(
        trace: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("webchat_authorization")) else {
            return Ok(None);
        };
        let object = value.as_object().ok_or(())?;
        // The authorization wire is exactly three fields. A fourth
        // (platform_account) must never ride the header: old runtimes
        // reject the extra field and new runtimes do not consume it.
        if object.len() != 3
            || !object.contains_key("principal_ref")
            || !object.contains_key("connector_id")
            || !object.contains_key("grant_generation")
        {
            return Err(());
        }
        let principal_ref = object
            .get("principal_ref")
            .and_then(Value::as_str)
            .ok_or(())?;
        let connector_id = object
            .get("connector_id")
            .and_then(Value::as_str)
            .ok_or(())?;
        let grant_generation = object
            .get("grant_generation")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            .ok_or(())?;
        if !connector_id.starts_with("conn_")
            || connector_id.len() < 13
            || connector_id.len() > 133
            || !connector_id[5..]
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            || principal_ref != format!("connector:{connector_id}")
        {
            return Err(());
        }
        serde_json::to_string(&json!({
            "principal_ref": principal_ref,
            "connector_id": connector_id,
            "grant_generation": grant_generation,
        }))
        .map(Some)
        .map_err(|_| ())
    }

    fn browser_caller_session_header(
        trace: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = trace.and_then(|trace| trace.get("browser_caller_session")) else {
            return Ok(None);
        };
        let object = value.as_object().ok_or(())?;
        if object.len() != 2
            || !object.contains_key("provider")
            || !object.contains_key("opaque_session_id")
        {
            return Err(());
        }
        let provider = object.get("provider").and_then(Value::as_str).ok_or(())?;
        let opaque_session_id = object
            .get("opaque_session_id")
            .and_then(Value::as_str)
            .ok_or(())?;
        if provider != "chatgpt"
            || opaque_session_id.is_empty()
            || opaque_session_id.len() > 256
            || opaque_session_id != opaque_session_id.trim()
            || opaque_session_id.chars().any(char::is_control)
        {
            return Err(());
        }
        serde_json::to_string(&json!({
            "provider": provider,
            "opaque_session_id": opaque_session_id,
        }))
        .map(Some)
        .map_err(|_| ())
    }

    fn failure(
        &self,
        code: &str,
        retryable: bool,
        message: &str,
        details: Option<Value>,
    ) -> RuntimeToolResult {
        RuntimeToolResult::Failure {
            code: code.to_owned(),
            retryable,
            message: message.to_owned(),
            details,
        }
    }

    async fn send_json(
        &self,
        body: String,
        request_id: Option<&str>,
        transport: &'static str,
    ) -> Result<reqwest::Response, HttpFailure> {
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.bearer_token))
            .map_err(|_| HttpFailure::Unreachable)?;
        let mut builder = self
            .client
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(request_id) = request_id {
            builder = builder.header(REQUEST_ID_HEADER, request_id);
        }
        builder = builder.header(TRANSPORT_HEADER, transport);
        builder
            .body(body)
            .send()
            .await
            .map_err(|_| HttpFailure::Unreachable)
    }

    async fn read_bounded_body(
        &self,
        mut response: reqwest::Response,
    ) -> Result<(u16, String), HttpFailure> {
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| HttpFailure::BodyRead)? {
            if bytes.len().saturating_add(chunk.len()) > self.max_frame_bytes {
                return Err(HttpFailure::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    async fn dispatch_http(
        &self,
        body: String,
        rpc_id: String,
        request_id: Option<&str>,
        transport: &'static str,
    ) -> RuntimeToolResult {
        let response = match self.send_json(body, request_id, transport).await {
            Ok(response) => response,
            Err(HttpFailure::Unreachable) => {
                return self.failure(code::UNREACHABLE, true, "local runtime unreachable", None);
            }
            Err(_) => unreachable!("send_json only returns unreachable"),
        };
        let observed_generation = response
            .headers()
            .get(LOCAL_MCP_RUNTIME_GENERATION_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let (status, text) = match self.read_bounded_body(response).await {
            Ok(value) => value,
            Err(error) => return self.body_failure(error),
        };
        self.interpret_http_response(status, observed_generation.as_deref(), &text, &rpc_id)
    }

    #[cfg(unix)]
    async fn dispatch_trusted_ipc(
        &self,
        body: String,
        rpc_id: String,
        context: &RoutedDispatchContext,
    ) -> RuntimeToolResult {
        let webchat_grants_header = context.webchat_grants_header.as_deref();
        let page_assist_grants_header = context.page_assist_grants_header.as_deref();
        let authorization_header = context.authorization_header.as_deref();
        let browser_caller_session_header = context.browser_caller_session_header.as_deref();
        let caller_browser_on_other_device_header =
            context.caller_browser_on_other_device_header.as_deref();
        let relayed_source_turn_header = context.relayed_source_turn_header.as_deref();
        let request_id_header = context.request_id.as_deref();
        let transport_header = if context.forwarded_from_edge {
            "relay"
        } else {
            "local"
        };
        let Some(expected_generation) = self.runtime_generation.as_deref() else {
            return self.failure(
                code::RUNTIME_GENERATION_MISMATCH,
                false,
                "trusted caller grant dispatch requires a reserved runtime generation",
                None,
            );
        };
        let Some(socket_path) = self.trusted_ipc_socket.as_ref() else {
            return self.failure(
                code::UNREACHABLE,
                true,
                "trusted local runtime IPC is unavailable",
                None,
            );
        };
        let stream = match UnixStream::connect(socket_path).await {
            Ok(stream) => stream,
            Err(_) => {
                return self.failure(
                    code::UNREACHABLE,
                    true,
                    "trusted local runtime IPC is unavailable",
                    None,
                );
            }
        };
        let io = TokioIo::new(stream);
        let (mut sender, connection) = match http1::handshake(io).await {
            Ok(value) => value,
            Err(_) => {
                return self.failure(
                    code::UNREACHABLE,
                    true,
                    "trusted local runtime IPC is unavailable",
                    None,
                );
            }
        };
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request_builder = hyper::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(HOST, "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(value) = webchat_grants_header {
            request_builder = request_builder.header(EDGE_WEBCHAT_CONTROL_GRANTS_HEADER, value);
        }
        if let Some(value) = page_assist_grants_header {
            request_builder = request_builder.header(EDGE_PAGE_ASSIST_GRANTS_HEADER, value);
        }
        if let Some(value) = authorization_header {
            request_builder = request_builder.header(EDGE_WEBCHAT_AUTHORIZATION_HEADER, value);
        }
        if let Some(value) = browser_caller_session_header {
            request_builder = request_builder.header(EDGE_BROWSER_CALLER_SESSION_HEADER, value);
        }
        if let Some(value) = caller_browser_on_other_device_header {
            request_builder =
                request_builder.header(EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER, value);
        }
        if let Some(value) = relayed_source_turn_header {
            request_builder = request_builder.header(EDGE_RELAYED_SOURCE_TURN_HEADER, value);
        }
        if let Some(value) = request_id_header {
            request_builder = request_builder.header(REQUEST_ID_HEADER, value);
        }
        request_builder = request_builder.header(TRANSPORT_HEADER, transport_header);
        let request = match request_builder
            .header(EDGE_EXPECTED_RUNTIME_GENERATION_HEADER, expected_generation)
            .body(Full::new(Bytes::from(body)))
        {
            Ok(request) => request,
            Err(_) => {
                return self.failure(
                    code::BAD_REQUEST,
                    false,
                    "invalid trusted caller grant context",
                    None,
                );
            }
        };
        let mut response = match sender.send_request(request).await {
            Ok(response) => response,
            Err(_) => {
                return self.failure(
                    code::UNREACHABLE,
                    true,
                    "trusted local runtime IPC is unavailable",
                    None,
                );
            }
        };
        let status = response.status().as_u16();
        let observed_generation = response
            .headers()
            .get(LOCAL_MCP_RUNTIME_GENERATION_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        while let Some(frame) = response.body_mut().frame().await {
            let frame = match frame {
                Ok(frame) => frame,
                Err(_) => return self.body_failure(HttpFailure::BodyRead),
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if bytes.len().saturating_add(data.len()) > self.max_frame_bytes {
                return self.body_failure(HttpFailure::ResponseTooLarge);
            }
            bytes.extend_from_slice(&data);
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        self.interpret_http_response(status, observed_generation.as_deref(), &text, &rpc_id)
    }

    #[cfg(not(unix))]
    async fn dispatch_trusted_ipc(
        &self,
        _body: String,
        _rpc_id: String,
        _context: &RoutedDispatchContext,
    ) -> RuntimeToolResult {
        self.failure(
            code::UNREACHABLE,
            false,
            "trusted local runtime IPC is unavailable on this platform",
            None,
        )
    }

    fn body_failure(&self, error: HttpFailure) -> RuntimeToolResult {
        match error {
            HttpFailure::ResponseTooLarge => self.failure(
                code::RESPONSE_TOO_LARGE,
                false,
                "response exceeds maxFrameBytes",
                Some(json!({"max_bytes": self.max_frame_bytes})),
            ),
            HttpFailure::BodyRead => self.failure(
                code::MALFORMED_RESPONSE,
                false,
                "malformed MCP response",
                None,
            ),
            HttpFailure::Unreachable => {
                self.failure(code::UNREACHABLE, true, "local runtime unreachable", None)
            }
        }
    }

    fn interpret_http_response(
        &self,
        status: u16,
        observed_generation: Option<&str>,
        text: &str,
        rpc_id: &str,
    ) -> RuntimeToolResult {
        if let (Some(expected), Some(observed)) =
            (self.runtime_generation.as_deref(), observed_generation)
            && expected != observed
        {
            return self.failure(
                code::RUNTIME_GENERATION_MISMATCH,
                false,
                "local runtime generation does not match the reserved generation; response withheld",
                Some(json!({
                    "expected_generation": expected,
                    "observed_generation": observed,
                })),
            );
        }
        let expected_id = Value::String(rpc_id.to_owned());
        let parsed = parse_mcp_body(text, &expected_id);
        if let ParsedBody::RpcError { code: rpc_code } = parsed {
            return self.failure(
                code::JSONRPC_ERROR,
                false,
                "local runtime reported a JSON-RPC error",
                Some(json!({"rpc_code": rpc_code})),
            );
        }
        if !(200..300).contains(&status) {
            return self.failure(
                code::HTTP_ERROR,
                status == 429 || status >= 500,
                "local runtime returned an HTTP error",
                Some(json!({"status": status})),
            );
        }
        match parsed {
            ParsedBody::Result { result } => RuntimeToolResult::Success { result },
            ParsedBody::Malformed => self.failure(
                code::MALFORMED_RESPONSE,
                false,
                "malformed MCP response",
                None,
            ),
            ParsedBody::IdMismatch { .. } => self.failure(
                code::ID_MISMATCH,
                false,
                "MCP response id does not match request",
                None,
            ),
            ParsedBody::RpcError { .. } => unreachable!("rpc error handled above"),
        }
    }

    async fn dispatch_routed(
        &self,
        body: String,
        rpc_id: String,
        context: RoutedDispatchContext,
    ) -> RuntimeToolResult {
        if context.force_trusted_ipc
            || context.webchat_grants_header.is_some()
            || context.page_assist_grants_header.is_some()
            || context.authorization_header.is_some()
            || context.browser_caller_session_header.is_some()
            || context.caller_browser_on_other_device_header.is_some()
            || context.relayed_source_turn_header.is_some()
        {
            self.dispatch_trusted_ipc(body, rpc_id, &context).await
        } else {
            let transport = if context.forwarded_from_edge {
                "relay"
            } else {
                "local"
            };
            self.dispatch_http(body, rpc_id, context.request_id.as_deref(), transport)
                .await
        }
    }

    async fn dispatch_inner(&self, request: RuntimeRequest) -> RuntimeToolResult {
        self.dispatch_inner_with_trust(request, false, true).await
    }

    /// Local CLI-only read path. This is intentionally not part of the routed
    /// transport trait, so remote requests cannot select trusted IPC.
    pub async fn dispatch_trusted_local_read_request(
        &self,
        request: RuntimeRequest,
    ) -> RuntimeToolResult {
        self.dispatch_inner_with_trust(request, true, false).await
    }

    /// Worker CLI-only mutation path. The routed transport cannot select
    /// trusted IPC without caller identity; report never falls back to TCP.
    pub async fn dispatch_worker_report_request(
        &self,
        request: RuntimeRequest,
    ) -> RuntimeToolResult {
        if request.operation != "herdr_call"
            || request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("method"))
                .and_then(Value::as_str)
                != Some(crate::prompt::AGENT_TASK_REPORT_METHOD)
            || request.trace.is_some()
        {
            return self.failure(
                code::BAD_REQUEST,
                false,
                "invalid local worker report",
                None,
            );
        }
        self.dispatch_inner_with_trust(request, true, false).await
    }

    async fn dispatch_inner_with_trust(
        &self,
        request: RuntimeRequest,
        force_trusted_ipc: bool,
        forwarded_from_edge: bool,
    ) -> RuntimeToolResult {
        if request.request_id.is_empty() {
            return self.failure(code::BAD_REQUEST, false, "invalid tool request frame", None);
        }
        if request.operation.is_empty() {
            return self.failure(
                code::BAD_REQUEST,
                false,
                "tool request is missing an operation",
                None,
            );
        }

        let rpc_id = self.next_rpc_id();
        let timeout_hint_ms = request.timeout_hint_ms();
        let operation = request.operation.clone();
        let webchat_grants_header =
            match Self::webchat_control_grants_header(request.trace.as_ref()) {
                Ok(value) => value,
                Err(()) => {
                    return self.failure(
                        code::BAD_REQUEST,
                        false,
                        "invalid trusted caller grant context",
                        None,
                    );
                }
            };
        let page_assist_grants_header =
            match Self::page_assist_grants_header(request.trace.as_ref()) {
                Ok(value) => value,
                Err(()) => {
                    return self.failure(
                        code::BAD_REQUEST,
                        false,
                        "invalid trusted caller grant context",
                        None,
                    );
                }
            };
        let authorization_header = match Self::webchat_authorization_header(request.trace.as_ref())
        {
            Ok(value) => value,
            Err(()) => {
                return self.failure(
                    code::BAD_REQUEST,
                    false,
                    "invalid trusted caller authorization context",
                    None,
                );
            }
        };
        let browser_caller_session_header =
            match Self::browser_caller_session_header(request.trace.as_ref()) {
                Ok(value) => value,
                Err(()) => {
                    return self.failure(
                        code::BAD_REQUEST,
                        false,
                        "invalid trusted caller session context",
                        None,
                    );
                }
            };
        let caller_browser_on_other_device_header =
            match Self::caller_browser_on_other_device_header(request.trace.as_ref()) {
                Ok(value) => value,
                Err(()) => {
                    return self.failure(
                        code::BAD_REQUEST,
                        false,
                        "invalid trusted caller dispatch context",
                        None,
                    );
                }
            };
        let relayed_source_turn_header =
            match Self::relayed_source_turn_header(request.trace.as_ref()) {
                Ok(value) => value,
                Err(()) => {
                    return self.failure(
                        code::BAD_REQUEST,
                        false,
                        "invalid trusted caller relayed source turn context",
                        None,
                    );
                }
            };
        let body = match serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "tools/call",
            "params": {
                "name": request.operation,
                "arguments": request.arguments.unwrap_or_default(),
            }
        })) {
            Ok(body) => body,
            Err(_) => {
                return self.failure(code::BAD_REQUEST, false, "invalid tool request frame", None);
            }
        };
        if utf8_byte_len(&body) > self.max_frame_bytes {
            return self.failure(
                code::REQUEST_TOO_LARGE,
                false,
                "request exceeds maxFrameBytes",
                Some(json!({"max_bytes": self.max_frame_bytes})),
            );
        }

        let base_timeout_ms = clamp_request_timeout(
            timeout_hint_ms,
            self.default_timeout_ms,
            self.max_timeout_ms,
        );
        let timeout_ms = apply_exec_settlement_grace(&operation, base_timeout_ms);
        let request_id = request.request_id;
        let nonce = self.next_nonce();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut in_flight = self.lock_in_flight();
            if in_flight.contains_key(&request_id) {
                return self.failure(
                    code::DUPLICATE_REQUEST,
                    false,
                    "request_id is already in flight",
                    None,
                );
            }
            in_flight.insert(request_id.clone(), AbortEntry { nonce, cancel_tx });
        }

        let timeout = tokio::time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(timeout);
        let result = tokio::select! {
            biased;
            _ = &mut timeout => self.failure(
                code::TIMEOUT,
                true,
                "local runtime request timed out",
                Some(json!({"timeout_ms": timeout_ms})),
            ),
            changed = cancel_rx.changed() => {
                let _ = changed;
                self.failure(
                    code::CANCELLED,
                    false,
                    "local runtime request cancelled",
                    None,
                )
            },
            result = self.dispatch_routed(
                body,
                rpc_id,
                RoutedDispatchContext {
                    force_trusted_ipc,
                    request_id: Some(request_id.clone()),
                    forwarded_from_edge,
                    webchat_grants_header,
                    page_assist_grants_header,
                    authorization_header,
                    browser_caller_session_header,
                    caller_browser_on_other_device_header,
                    relayed_source_turn_header,
                },
            ) => result,
        };

        let mut in_flight = self.lock_in_flight();
        if in_flight
            .get(&request_id)
            .is_some_and(|entry| entry.nonce == nonce)
        {
            in_flight.remove(&request_id);
        }
        result
    }

    async fn cancel_inner(&self, request_id: &str) {
        let sender = self
            .lock_in_flight()
            .get(request_id)
            .map(|entry| entry.cancel_tx.clone());
        if let Some(sender) = sender {
            let _ = sender.send(true);
        }
    }

    /// One `server/discover` round trip. `None` is every failure, including a
    /// non-2xx status, so callers project no dedupe kinds.
    async fn fetch_server_discover(&self) -> Option<(Option<String>, Value)> {
        let rpc_id = self.next_rpc_id();
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "server/discover",
            "params": {},
        }))
        .ok()?;
        let timeout_ms = clamp_request_timeout(None, self.default_timeout_ms, self.max_timeout_ms);
        let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            let response = self.send_json(body, None, "local").await?;
            let observed_generation = response
                .headers()
                .get(LOCAL_MCP_RUNTIME_GENERATION_HEADER)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let status = response.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(HttpFailure::Unreachable);
            }
            let (_, text) = self.read_bounded_body(response).await?;
            Ok((observed_generation, text))
        })
        .await;
        let (observed_generation, text) = outcome.ok()?.ok()?;
        match parse_mcp_body(&text, &Value::String(rpc_id)) {
            ParsedBody::Result {
                result: Some(result),
            } => Some((observed_generation, result)),
            _ => None,
        }
    }

    async fn health_inner(&self) -> RuntimeHealth {
        let rpc_id = self.next_rpc_id();
        let body = match serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": self.health_method,
            "params": self.health_params,
        })) {
            Ok(body) => body,
            Err(_) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some("malformed".to_owned()),
                };
            }
        };
        let timeout_ms = clamp_request_timeout(None, self.default_timeout_ms, self.max_timeout_ms);
        let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            let response = self.send_json(body, None, "local").await?;
            let status = response.status().as_u16();
            if !(200..300).contains(&status) {
                return Ok::<_, HttpFailure>(HealthHttp::Http(status));
            }
            let (_, text) = self.read_bounded_body(response).await?;
            Ok(HealthHttp::Body(text))
        })
        .await;

        let text = match outcome {
            Err(_) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some("timeout".to_owned()),
                };
            }
            Ok(Err(HttpFailure::Unreachable)) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some("unreachable".to_owned()),
                };
            }
            Ok(Err(HttpFailure::BodyRead)) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some("malformed".to_owned()),
                };
            }
            Ok(Err(HttpFailure::ResponseTooLarge)) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some("response_too_large".to_owned()),
                };
            }
            Ok(Ok(HealthHttp::Http(status))) => {
                return RuntimeHealth {
                    healthy: false,
                    details: Some(format!("http_{status}")),
                };
            }
            Ok(Ok(HealthHttp::Body(text))) => text,
        };

        match parse_mcp_body(&text, &Value::String(rpc_id)) {
            ParsedBody::Malformed => RuntimeHealth {
                healthy: false,
                details: Some("malformed".to_owned()),
            },
            ParsedBody::IdMismatch { .. } => RuntimeHealth {
                healthy: false,
                details: Some("id_mismatch".to_owned()),
            },
            ParsedBody::RpcError { .. } => RuntimeHealth {
                healthy: false,
                details: Some("rpc_error".to_owned()),
            },
            ParsedBody::Result { result } => {
                if let Some(version) = result.as_ref().and_then(find_server_version) {
                    self.cache_discovered_version(version.to_owned());
                }
                RuntimeHealth {
                    healthy: true,
                    details: None,
                }
            }
        }
    }
}

impl LinkRuntimeTransport for LocalMcpTransport {
    fn name(&self) -> &str {
        "local-mcp-http"
    }

    fn runtime_info(&self) -> RuntimeContractInfo {
        self.runtime_snapshot()
    }

    async fn dispatch_request(&self, request: RuntimeRequest) -> RuntimeToolResult {
        self.dispatch_inner(request).await
    }

    async fn cancel_request(&self, request_id: &str, reason: &str) {
        let _ = reason;
        self.cancel_inner(request_id).await;
    }

    async fn get_health(&self) -> RuntimeHealth {
        self.health_inner().await
    }

    async fn discover_dedupe_kinds(&self) -> Vec<String> {
        let Some((observed_generation, result)) = self.fetch_server_discover().await else {
            return Vec::new();
        };
        // Same generation header tool dispatch already withholds on. A body
        // from another process is not this binding. A missing header does not
        // invent kinds; the discover field still decides.
        if let (Some(expected), Some(observed)) = (
            self.runtime_generation.as_deref(),
            observed_generation.as_deref(),
        ) && expected != observed
        {
            return Vec::new();
        }
        dedupe_kinds_from_discover(&result)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpFailure {
    Unreachable,
    BodyRead,
    ResponseTooLarge,
}

enum HealthHttp {
    Http(u16),
    Body(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ParsedBody {
    Result { result: Option<Value> },
    RpcError { code: Option<i64> },
    IdMismatch { parsed: usize },
    Malformed,
}

#[derive(Debug, Clone, PartialEq)]
enum ScanOutcome {
    Messages(Vec<Value>),
    Malformed,
}

fn valid_grant_ref(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn valid_grant_provider(value: &str) -> bool {
    if value.is_empty() || value.len() > 32 {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

pub fn is_loopback_host(hostname: &str) -> bool {
    let host = hostname
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(hostname)
        .to_ascii_lowercase();
    if host == "localhost"
        || host == "::1"
        || host == "0:0:0:0:0:0:0:1"
        || host == "0:0:0:0:0:0:0:0:1"
    {
        return true;
    }
    let octets = host.split('.').collect::<Vec<_>>();
    if octets.len() != 4 || octets[0] != "127" {
        return false;
    }
    octets
        .iter()
        .all(|octet| !octet.is_empty() && octet.len() <= 3 && octet.parse::<u8>().is_ok())
}

pub fn utf8_byte_len(text: &str) -> usize {
    text.len()
}

pub fn clamp_request_timeout(hint: Option<f64>, fallback: u64, max: u64) -> u64 {
    let base = match hint {
        Some(value) if value.is_finite() && value >= 1.0 => value.floor() as u64,
        _ => fallback.max(1),
    };
    base.max(1).min(max.max(1))
}

pub(crate) fn parse_mcp_body(text: &str, expected_id: &Value) -> ParsedBody {
    let messages = match scan_rpc_messages(text) {
        ScanOutcome::Messages(messages) => messages,
        ScanOutcome::Malformed => return ParsedBody::Malformed,
    };
    let rpc = messages
        .into_iter()
        .filter(|message| {
            message.as_object().and_then(|object| object.get("jsonrpc"))
                == Some(&Value::String("2.0".to_owned()))
        })
        .collect::<Vec<_>>();
    if rpc.is_empty() {
        return ParsedBody::Malformed;
    }
    let Some(hit) = rpc.iter().find(|message| {
        message.as_object().and_then(|object| object.get("id")) == Some(expected_id)
    }) else {
        return ParsedBody::IdMismatch { parsed: rpc.len() };
    };
    let object = hit
        .as_object()
        .expect("RPC messages were filtered as objects");
    if let Some(error) = object.get("error") {
        let code = error
            .as_object()
            .and_then(|value| value.get("code"))
            .and_then(Value::as_i64);
        return ParsedBody::RpcError { code };
    }
    ParsedBody::Result {
        result: object.get("result").cloned(),
    }
}

fn scan_rpc_messages(text: &str) -> ScanOutcome {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ScanOutcome::Messages(Vec::new());
    }
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
    {
        return ScanOutcome::Messages(vec![value]);
    }

    let mut messages = Vec::new();
    let mut data_lines = Vec::new();
    let flush = |data_lines: &mut Vec<String>, messages: &mut Vec<Value>| -> bool {
        if data_lines.is_empty() {
            return true;
        }
        let joined = data_lines.join("\n");
        data_lines.clear();
        match serde_json::from_str::<Value>(&joined) {
            Ok(value) => {
                messages.push(value);
                true
            }
            Err(_) => false,
        }
    };

    for raw_line in text.lines() {
        if raw_line.is_empty() {
            if !flush(&mut data_lines, &mut messages) {
                return ScanOutcome::Malformed;
            }
            continue;
        }
        if raw_line.starts_with(':') {
            continue;
        }
        if let Some(data) = raw_line.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            continue;
        }
        if raw_line.starts_with("event:")
            || raw_line.starts_with("id:")
            || raw_line.starts_with("retry:")
        {
            continue;
        }
    }
    if !flush(&mut data_lines, &mut messages) {
        return ScanOutcome::Malformed;
    }
    ScanOutcome::Messages(messages)
}

fn find_server_version(result: &Value) -> Option<&str> {
    let object = result.as_object()?;
    if let Some(version) = object
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .and_then(Value::as_object)
        .and_then(|server_info| server_info.get("version"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(version);
    }
    for path in [["serverInfo", "version"], ["server_info", "version"]] {
        if let Some(version) = object
            .get(path[0])
            .and_then(Value::as_object)
            .and_then(|nested| nested.get(path[1]))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return Some(version);
        }
    }
    object
        .get("version")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[cfg(unix)]
    use serde_json::Map;
    use serde_json::{Number, Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    #[cfg(unix)]
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    use super::{
        LOCAL_MCP_CONTRACT_EPOCH, LinkRuntimeTransport, LocalMcpConfig, LocalMcpConfigError,
        LocalMcpTransport, ParsedBody, RuntimeToolResult, ScanOutcome, clamp_request_timeout, code,
        is_loopback_host, parse_mcp_body, scan_rpc_messages, utf8_byte_len,
    };
    use crate::link::request_core::RuntimeRequest;

    fn request(id: &str) -> RuntimeRequest {
        RuntimeRequest {
            workstation_id: "ws1".to_owned(),
            request_id: id.to_owned(),
            operation: "herdr_inspect".to_owned(),
            arguments: Some(serde_json::Map::from_iter([(
                "query".to_owned(),
                Value::String("ping".to_owned()),
            )])),
            timeout_ms: Some(Number::from(500)),
            contract_epoch: Some(Number::from(2)),
            contract_hash: Some("sha256:test".to_owned()),
            idempotency_key: None,
            trace: None,
        }
    }

    async fn spawn_server(
        status: u16,
        body: String,
        delay_ms: u64,
    ) -> (String, oneshot::Receiver<String>) {
        spawn_server_with_generation(status, body, delay_ms, None).await
    }

    async fn spawn_server_with_generation(
        status: u16,
        body: String,
        delay_ms: u64,
        runtime_generation: Option<&str>,
    ) -> (String, oneshot::Receiver<String>) {
        let runtime_generation = runtime_generation.map(str::to_owned);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if bytes.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let _ = request_tx.send(String::from_utf8_lossy(&bytes).into_owned());
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            let reason = if (200..300).contains(&status) {
                "OK"
            } else {
                "ERR"
            };
            let generation_header = runtime_generation
                .as_deref()
                .map(|generation| format!("X-Herdr-Runtime-Generation: {generation}\r\n"))
                .unwrap_or_default();
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{generation_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        (format!("http://{address}/mcp"), request_rx)
    }

    #[cfg(unix)]
    async fn spawn_unix_server(
        body: String,
        runtime_generation: &str,
    ) -> (
        std::path::PathBuf,
        oneshot::Receiver<String>,
        crate::test_env::TempUnixSocketGuard,
    ) {
        let runtime_generation = runtime_generation.to_owned();
        let socket = crate::test_env::short_socket_base().join(format!(
            "herdr-mcp-local-mcp-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&socket);
        let guard = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let (request_tx, request_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if bytes.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let _ = request_tx.send(String::from_utf8_lossy(&bytes).into_owned());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Herdr-Runtime-Generation: {runtime_generation}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        (socket, request_rx, guard)
    }

    async fn spawn_disconnect_observer() -> (String, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = oneshot::channel();
        let (disconnect_tx, disconnect_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    return;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if bytes.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let _ = request_tx.send(());
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => {
                        let _ = disconnect_tx.send(());
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
        (format!("http://{address}/mcp"), request_rx, disconnect_rx)
    }

    fn transport_for(endpoint: String) -> LocalMcpTransport {
        let mut config = LocalMcpConfig::new("token-test", "sha256:test");
        config.endpoint = endpoint;
        LocalMcpTransport::new(config).unwrap()
    }

    #[test]
    fn pure_helpers_match_node_oracle() {
        for host in [
            "127.0.0.1",
            "127.250.1.9",
            "localhost",
            "[::1]",
            "::1",
            "0:0:0:0:0:0:0:1",
            "0:0:0:0:0:0:0:0:1",
        ] {
            assert!(is_loopback_host(host), "expected loopback {host}");
        }
        for host in ["127.0.0.256", "192.168.1.5", "10.0.0.1", "herdr.local"] {
            assert!(!is_loopback_host(host), "expected non-loopback {host}");
        }
        assert_eq!(utf8_byte_len("é"), 2);
        assert_eq!(clamp_request_timeout(None, 10_000, 120_000), 10_000);
        assert_eq!(clamp_request_timeout(Some(9.9), 10_000, 120_000), 9);
        assert_eq!(clamp_request_timeout(Some(999.0), 10_000, 30), 30);
    }

    #[test]
    fn parser_accepts_plain_json_and_sse_with_exact_id() {
        assert_eq!(
            parse_mcp_body(
                r#"{"jsonrpc":"2.0","id":"local-1","result":{"ok":true}}"#,
                &Value::String("local-1".to_owned())
            ),
            ParsedBody::Result {
                result: Some(json!({"ok": true}))
            }
        );
        let sse = concat!(
            ": keepalive\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"notifications/progress\"}\n\n",
            "id: 2\n",
            "data: {\"jsonrpc\":\"2.0\",\n",
            "data: \"id\":\"local-2\",\"result\":{\"ok\":2}}\n\n"
        );
        assert_eq!(
            parse_mcp_body(sse, &Value::String("local-2".to_owned())),
            ParsedBody::Result {
                result: Some(json!({"ok": 2}))
            }
        );
        assert!(matches!(
            parse_mcp_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                &Value::String("1".to_owned())
            ),
            ParsedBody::IdMismatch { parsed: 1 }
        ));
        assert_eq!(scan_rpc_messages("data: {bad}\n\n"), ScanOutcome::Malformed);
    }

    #[test]
    fn construction_is_loopback_epoch_and_secret_fail_closed() {
        assert_eq!(
            LocalMcpTransport::new(LocalMcpConfig::new("", "sha256:test"))
                .err()
                .unwrap(),
            LocalMcpConfigError::MissingBearerToken
        );
        assert_eq!(
            LocalMcpTransport::new(LocalMcpConfig::new("token", ""))
                .err()
                .unwrap(),
            LocalMcpConfigError::MissingContractHash
        );
        let mut epoch = LocalMcpConfig::new("token", "sha256:test");
        epoch.contract_epoch = LOCAL_MCP_CONTRACT_EPOCH - 1;
        assert_eq!(
            LocalMcpTransport::new(epoch).err().unwrap(),
            LocalMcpConfigError::UnsupportedContractEpoch
        );
        let mut remote = LocalMcpConfig::new("token", "sha256:test");
        remote.endpoint = "http://192.168.1.5:8772/mcp".to_owned();
        assert_eq!(
            LocalMcpTransport::new(remote).err().unwrap(),
            LocalMcpConfigError::NonLoopbackEndpoint
        );
        let mut insecure_shape = LocalMcpConfig::new("token", "sha256:test");
        insecure_shape.endpoint = "ws://127.0.0.1:8772/mcp".to_owned();
        assert_eq!(
            LocalMcpTransport::new(insecure_shape).err().unwrap(),
            LocalMcpConfigError::UnsupportedScheme
        );
    }

    #[tokio::test]
    async fn dispatch_posts_exact_tools_call_and_preserves_full_result_envelope() {
        let result = json!({
            "content": [{"type": "image", "data": "abc", "mimeType": "image/png"}],
            "structuredContent": {"n": 1},
            "_meta": {"trace": "safe"},
            "isError": true
        });
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": result});
        let (endpoint, request_rx) = spawn_server(200, response.to_string(), 0).await;
        let transport = transport_for(endpoint);
        let outcome = transport.dispatch_request(request("r1")).await;
        assert_eq!(
            outcome,
            RuntimeToolResult::Success {
                result: Some(result.clone())
            }
        );
        let raw_request = request_rx.await.unwrap();
        assert!(raw_request.starts_with("POST /mcp HTTP/1.1"));
        assert!(
            raw_request
                .to_ascii_lowercase()
                .contains("authorization: bearer token-test")
        );
        let body = raw_request.split("\r\n\r\n").nth(1).unwrap();
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], "local-1");
        assert_eq!(value["method"], "tools/call");
        assert_eq!(value["params"]["name"], "herdr_inspect");
        assert_eq!(value["params"]["arguments"], json!({"query": "ping"}));
    }

    /// user worker | Given a local report request | When it is transported |
    /// Then it uses generation-fenced Unix IPC without TCP fallback; other
    /// methods and caller traces cannot use the worker-only path.
    #[cfg(unix)]
    #[tokio::test]
    async fn worker_report_uses_trusted_ipc_and_fails_closed() {
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {"ok": true}});
        let (socket, request_rx, _sock_guard) =
            spawn_unix_server(response.to_string(), "rust-test").await;
        let mut config = LocalMcpConfig::new("token-test", "sha256:test");
        config.trusted_ipc_socket = Some(socket.clone());
        config.runtime_generation = Some("rust-test".to_owned());
        let transport = LocalMcpTransport::new(config).unwrap();
        let mut report = request("worker-report");
        assert_eq!(
            transport
                .dispatch_worker_report_request(report.clone())
                .await
                .failure_code(),
            Some(code::BAD_REQUEST)
        );
        report.operation = "herdr_call".to_owned();
        report.arguments = Some(Map::from_iter([
            (
                "method".to_owned(),
                json!(crate::prompt::AGENT_TASK_REPORT_METHOD),
            ),
            (
                "params".to_owned(),
                json!(
                    "{\"task_id\":\"task\",\"dispatch_id\":\"dispatch\",\"kind\":\"worker_done\"}"
                ),
            ),
        ]));
        let mut remote = report.clone();
        remote.trace = Some(Map::new());
        assert_eq!(
            transport
                .dispatch_worker_report_request(remote)
                .await
                .failure_code(),
            Some(code::BAD_REQUEST)
        );
        let outcome = transport
            .dispatch_worker_report_request(report.clone())
            .await;
        assert!(matches!(outcome, RuntimeToolResult::Success { .. }));
        let raw = request_rx.await.unwrap();
        let lowered = raw.to_ascii_lowercase();
        assert!(lowered.contains("x-herdr-edge-expected-runtime-generation: rust-test"));
        assert!(!lowered.contains("authorization: bearer"));
        assert!(!lowered.contains("x-herdr-edge-browser-caller-session"));
        assert!(raw.contains(crate::prompt::AGENT_TASK_REPORT_METHOD));
        assert_eq!(
            transport
                .dispatch_worker_report_request(report)
                .await
                .failure_code(),
            Some(code::UNREACHABLE)
        );
        let _ = std::fs::remove_file(socket);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn webchat_caller_trace_uses_trusted_unix_ipc_without_bearer_fallback() {
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {"ok": true}});
        let (socket, request_rx, _sock_guard) =
            spawn_unix_server(response.to_string(), "rust-test").await;
        let mut config = LocalMcpConfig::new("token-test", "sha256:test");
        config.trusted_ipc_socket = Some(socket.clone());
        config.runtime_generation = Some("rust-test".to_owned());
        let transport = LocalMcpTransport::new(config).unwrap();
        let mut grant_request = request("grant-r1");
        grant_request.trace = Some(serde_json::Map::from_iter([
            (
                "webchat_control_grants".to_owned(),
                json!([{
                    "endpoint_ref": "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "provider": "chatgpt",
                    "account_ref": "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }]),
            ),
            (
                "page_assist_grants".to_owned(),
                json!([{
                    "endpoint_ref": "be_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                }]),
            ),
            (
                "webchat_authorization".to_owned(),
                json!({
                    "principal_ref": "connector:conn_auditconnector123",
                    "connector_id": "conn_auditconnector123",
                    "grant_generation": 7
                }),
            ),
            (
                "browser_caller_session".to_owned(),
                json!({
                    "provider": "chatgpt",
                    "opaque_session_id": "openai-session-anon-123"
                }),
            ),
        ]));
        let outcome = transport.dispatch_request(grant_request).await;
        assert_eq!(
            outcome,
            RuntimeToolResult::Success {
                result: Some(json!({"ok": true}))
            }
        );
        let raw_request = request_rx.await.unwrap();
        let lowered = raw_request.to_ascii_lowercase();
        assert!(lowered.starts_with("post /mcp http/1.1"));
        assert!(lowered.contains("x-herdr-edge-webchat-control-grants:"));
        assert!(lowered.contains("x-herdr-edge-webchat-authorization:"));
        assert!(lowered.contains("x-herdr-edge-browser-caller-session:"));
        assert!(lowered.contains("x-herdr-edge-page-assist-grants:"));
        assert!(lowered.contains("x-herdr-edge-expected-runtime-generation: rust-test"));
        assert!(
            !lowered
                .lines()
                .any(|line| line.starts_with("authorization:")),
            "trusted Unix IPC must not carry the workstation bearer header",
        );
        assert!(raw_request.contains("\"provider\":\"chatgpt\""));
        assert!(raw_request.contains("conn_auditconnector123"));
        assert!(raw_request.contains("\"grant_generation\":7"));
        assert!(raw_request.contains("openai-session-anon-123"));
        assert!(
            raw_request
                .contains("be_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
        );
        let _ = std::fs::remove_file(socket);

        let mut malformed = request("grant-bad");
        malformed.trace = Some(serde_json::Map::from_iter([(
            "webchat_control_grants".to_owned(),
            json!([{"endpoint_ref": "be_only"}]),
        )]));
        let outcome = transport.dispatch_request(malformed).await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure {
                ref code,
                retryable: false,
                ..
            } if code == super::code::BAD_REQUEST
        ));

        let mut malformed_session = request("caller-session-bad");
        malformed_session.trace = Some(serde_json::Map::from_iter([(
            "browser_caller_session".to_owned(),
            json!({"provider": "gemini", "opaque_session_id": "wrong-provider"}),
        )]));
        let outcome = transport.dispatch_request(malformed_session).await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure {
                ref code,
                retryable: false,
                ..
            } if code == super::code::BAD_REQUEST
        ));
    }

    #[tokio::test]
    async fn runtime_generation_response_header_prevents_old_lease_from_accepting_new_process_result()
     {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "local-1",
            "result": {"served_by": "candidate"}
        });
        let (endpoint, _) =
            spawn_server_with_generation(200, response.to_string(), 0, Some("rust-candidate"))
                .await;
        let mut config = LocalMcpConfig::new("token", "sha256:test");
        config.endpoint = endpoint;
        config.runtime_generation = Some("rust-stable".to_owned());
        let transport = LocalMcpTransport::new(config).unwrap();
        let outcome = transport
            .dispatch_request(request("generation-mismatch"))
            .await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure {
                ref code,
                retryable: false,
                ref details,
                ..
            } if code == super::code::RUNTIME_GENERATION_MISMATCH
                && details == &Some(json!({
                    "expected_generation": "rust-stable",
                    "observed_generation": "rust-candidate",
                }))
        ));

        let response = json!({
            "jsonrpc": "2.0",
            "id": "local-1",
            "result": {"served_by": "stable"}
        });
        let (endpoint, _) =
            spawn_server_with_generation(200, response.to_string(), 0, Some("rust-stable")).await;
        let mut config = LocalMcpConfig::new("token", "sha256:test");
        config.endpoint = endpoint;
        config.runtime_generation = Some("rust-stable".to_owned());
        let transport = LocalMcpTransport::new(config).unwrap();
        assert_eq!(
            transport
                .dispatch_request(request("generation-match"))
                .await,
            RuntimeToolResult::Success {
                result: Some(json!({"served_by": "stable"})),
            }
        );
    }

    #[tokio::test]
    async fn jsonrpc_and_http_failures_are_sanitized() {
        let token = "token-never-returned";
        let response = json!({
            "jsonrpc": "2.0",
            "id": "local-1",
            "error": {"code": -32602, "message": format!("echo {token}"), "data": {"raw": token}}
        });
        let (endpoint, _) = spawn_server(500, response.to_string(), 0).await;
        let mut config = LocalMcpConfig::new(token, "sha256:test");
        config.endpoint = endpoint;
        let transport = LocalMcpTransport::new(config).unwrap();
        let outcome = transport.dispatch_request(request("r1")).await;
        match &outcome {
            RuntimeToolResult::Failure {
                code: got,
                retryable,
                details,
                ..
            } => {
                assert_eq!(got, code::JSONRPC_ERROR);
                assert!(!retryable);
                assert_eq!(details, &Some(json!({"rpc_code": -32602})));
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(!format!("{outcome:?}").contains(token));

        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {}});
        let (endpoint, _) = spawn_server(503, response.to_string(), 0).await;
        let outcome = transport_for(endpoint)
            .dispatch_request(request("r2"))
            .await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure { ref code, retryable: true, .. } if code == super::code::HTTP_ERROR
        ));
    }

    #[tokio::test]
    async fn timeout_and_cancel_are_request_scoped() {
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {}});
        let (endpoint, _) = spawn_server(200, response.to_string(), 200).await;
        let mut config = LocalMcpConfig::new("token", "sha256:test");
        config.endpoint = endpoint;
        config.default_timeout_ms = 20;
        config.max_timeout_ms = 20;
        let transport = LocalMcpTransport::new(config).unwrap();
        let mut req = request("timeout");
        req.timeout_ms = None;
        let outcome = transport.dispatch_request(req).await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure { ref code, retryable: true, .. } if code == super::code::TIMEOUT
        ));

        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {}});
        let (endpoint, _) = spawn_server(200, response.to_string(), 200).await;
        let transport = Arc::new(transport_for(endpoint));
        let dispatch_transport = Arc::clone(&transport);
        let task =
            tokio::spawn(
                async move { dispatch_transport.dispatch_request(request("cancel")).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        transport.cancel_request("cancel", "user cancelled").await;
        let outcome = task.await.unwrap();
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure { ref code, retryable: false, .. } if code == super::code::CANCELLED
        ));
        transport.cancel_request("cancel", "again").await;
    }

    #[tokio::test]
    async fn cancel_drops_the_inflight_http_future_and_closes_the_socket() {
        let (endpoint, request_rx, disconnect_rx) = spawn_disconnect_observer().await;
        let transport = Arc::new(transport_for(endpoint));
        let dispatch_transport = Arc::clone(&transport);
        let task = tokio::spawn(async move {
            dispatch_transport
                .dispatch_request(request("cancel-http"))
                .await
        });
        request_rx.await.unwrap();
        transport.cancel_request("cancel-http", "edge_cancel").await;
        let outcome = task.await.unwrap();
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure { ref code, retryable: false, .. }
                if code == super::code::CANCELLED
        ));
        tokio::time::timeout(std::time::Duration::from_millis(250), disconnect_rx)
            .await
            .expect("dropping the reqwest future should close the in-flight HTTP socket")
            .unwrap();
    }

    #[tokio::test]
    async fn duplicate_and_unrelated_cancel_do_not_disturb_the_original_dispatch() {
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {"ok": true}});
        let (endpoint, _) = spawn_server(200, response.to_string(), 80).await;
        let transport = Arc::new(transport_for(endpoint));
        let dispatch_transport = Arc::clone(&transport);
        let task = tokio::spawn(async move {
            dispatch_transport
                .dispatch_request(request("original"))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let duplicate = transport.dispatch_request(request("original")).await;
        assert!(matches!(
            duplicate,
            RuntimeToolResult::Failure { ref code, retryable: false, .. }
                if code == super::code::DUPLICATE_REQUEST
        ));
        transport.cancel_request("unrelated", "no-op").await;

        assert_eq!(
            task.await.unwrap(),
            RuntimeToolResult::Success {
                result: Some(json!({"ok": true}))
            }
        );
    }

    #[tokio::test]
    async fn response_budget_and_health_version_cache_are_bounded() {
        let large = "x".repeat(600);
        let response = json!({"jsonrpc": "2.0", "id": "local-1", "result": {"large": large}});
        let (endpoint, _) = spawn_server(200, response.to_string(), 0).await;
        let mut config = LocalMcpConfig::new("token", "sha256:test");
        config.endpoint = endpoint;
        config.max_frame_bytes = 256;
        let transport = LocalMcpTransport::new(config).unwrap();
        let outcome = transport.dispatch_request(request("r1")).await;
        assert!(matches!(
            outcome,
            RuntimeToolResult::Failure { ref code, retryable: false, .. } if code == super::code::RESPONSE_TOO_LARGE
        ));

        let response = json!({
            "jsonrpc": "2.0",
            "id": "local-1",
            "result": {
                "_meta": {"io.modelcontextprotocol/serverInfo": {"version": "0.4.0-test"}}
            }
        });
        let (endpoint, _) = spawn_server(200, response.to_string(), 0).await;
        let transport = transport_for(endpoint);
        assert!(transport.get_health().await.healthy);
        assert_eq!(transport.runtime_info().runtime_version, "0.4.0-test");
    }

    #[test]
    fn loopback_health_probe_bypasses_ambient_http_proxy() {
        struct ProxyEnvReset {
            http_proxy: Option<std::ffi::OsString>,
            http_proxy_lower: Option<std::ffi::OsString>,
            all_proxy: Option<std::ffi::OsString>,
            all_proxy_lower: Option<std::ffi::OsString>,
            no_proxy: Option<std::ffi::OsString>,
            no_proxy_lower: Option<std::ffi::OsString>,
        }
        impl Drop for ProxyEnvReset {
            fn drop(&mut self) {
                for (key, prev) in [
                    ("HTTP_PROXY", self.http_proxy.take()),
                    ("http_proxy", self.http_proxy_lower.take()),
                    ("ALL_PROXY", self.all_proxy.take()),
                    ("all_proxy", self.all_proxy_lower.take()),
                    ("NO_PROXY", self.no_proxy.take()),
                    ("no_proxy", self.no_proxy_lower.take()),
                ] {
                    match prev {
                        Some(val) => unsafe { std::env::set_var(key, val) },
                        None => unsafe { std::env::remove_var(key) },
                    }
                }
            }
        }

        let _env_guard = crate::test_env::lock();
        let _reset = ProxyEnvReset {
            http_proxy: std::env::var_os("HTTP_PROXY"),
            http_proxy_lower: std::env::var_os("http_proxy"),
            all_proxy: std::env::var_os("ALL_PROXY"),
            all_proxy_lower: std::env::var_os("all_proxy"),
            no_proxy: std::env::var_os("NO_PROXY"),
            no_proxy_lower: std::env::var_os("no_proxy"),
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let proxy_task = tokio::spawn(async move {
                if let Ok((mut stream, _)) = proxy_listener.accept().await {
                    let _ = stream.shutdown().await;
                }
            });

            unsafe {
                std::env::set_var("HTTP_PROXY", format!("http://{proxy_addr}"));
                std::env::set_var("http_proxy", format!("http://{proxy_addr}"));
                std::env::remove_var("NO_PROXY");
                std::env::remove_var("no_proxy");
            }

            let response = json!({
                "jsonrpc": "2.0",
                "id": "local-1",
                "result": {
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"version": "1.6.0-test"}}
                }
            });
            let (endpoint, _) = spawn_server(200, response.to_string(), 0).await;
            let transport = transport_for(endpoint);
            let health = transport.get_health().await;
            proxy_task.abort();
            assert!(
                health.healthy,
                "loopback MCP transport must bypass HTTP_PROXY, got {:?}",
                health.details
            );
        });
    }
}

#[cfg(test)]
mod webchat_any_provider_link_tests {
    use super::*;

    /// user remote connector | Given Edge forwards a provider `*` WebChat control grant | When the link builds the trusted grant header | Then the grant is accepted instead of failing the whole request
    #[test]
    fn user_connector_given_star_grant_when_link_builds_header_then_accepted() {
        let trace = json!({"webchat_control_grants": [
            {"endpoint_ref": "bep_a", "provider": "*", "account_ref": "*"},
            {"endpoint_ref": "bep_a", "provider": "chatgpt", "account_ref": "br_x"}
        ]});
        let header = LocalMcpTransport::webchat_control_grants_header(trace.as_object())
            .expect("star grant accepted");
        let text = header.expect("header present");
        assert!(text.contains("\"provider\":\"*\""), "{text}");
    }

    /// user remote connector | Given a grant with an invalid provider | When the link builds the trusted grant header | Then it still fails closed
    #[test]
    fn user_connector_given_invalid_provider_when_link_builds_header_then_rejected() {
        let trace = json!({"webchat_control_grants": [
            {"endpoint_ref": "bep_a", "provider": "Bad*", "account_ref": "*"}
        ]});
        assert!(LocalMcpTransport::webchat_control_grants_header(trace.as_object()).is_err());
    }

    /// user WebChat caller | Given the Edge marker says the caller browser is on another device | When the link builds the trusted dispatch header | Then it forwards exactly `true`, and it forwards nothing for the same-device/absent case
    #[test]
    fn user_webchat_caller_given_other_device_marker_when_link_builds_header_then_boolean_only() {
        let trace = json!({"caller_browser_on_other_device": true});
        let header = LocalMcpTransport::caller_browser_on_other_device_header(trace.as_object())
            .expect("boolean marker accepted");
        assert_eq!(header.as_deref(), Some("true"));

        let same_device = json!({"webchat_control_grants": [
            {"endpoint_ref": "bep_a", "provider": "chatgpt", "account_ref": "br_a"}
        ]});
        assert_eq!(
            LocalMcpTransport::caller_browser_on_other_device_header(same_device.as_object()),
            Ok(None),
            "absent means same-device or unknown"
        );
        assert_eq!(
            LocalMcpTransport::caller_browser_on_other_device_header(None),
            Ok(None)
        );
    }

    /// user remote connector | Given the marker carries anything but the boolean `true` | When the link builds the trusted dispatch header | Then the request fails closed instead of forwarding an identifier
    #[test]
    fn user_connector_given_non_boolean_marker_when_link_builds_header_then_rejected() {
        for marker in [
            json!("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            json!(false),
            json!(1),
            json!(null),
        ] {
            let trace = json!({"caller_browser_on_other_device": marker});
            assert!(
                LocalMcpTransport::caller_browser_on_other_device_header(trace.as_object())
                    .is_err(),
                "{marker} must be rejected"
            );
        }
    }

    /// user WebChat caller | Given Edge forwards valid relayed_source_turn digest metadata | When the link builds the trusted dispatch header | Then it normalizes and accepts the payload and rejects raw prompt text or unbounded TTL
    #[test]
    fn user_webchat_caller_given_relayed_source_turn_when_link_builds_header_then_validates_digest_and_ttl()
     {
        let valid_digest = "a".repeat(64);
        let trace = json!({
            "relayed_source_turn": {
                "owning_device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "session_ref": "br_remote_session_1",
                "user_text_sha256": valid_digest,
                "expected_generation": 7,
                "observed_at": 1_000,
                "expires_at": 601_000,
                "provider": "chatgpt"
            }
        });
        let header = LocalMcpTransport::relayed_source_turn_header(trace.as_object())
            .expect("valid relayed_source_turn accepted")
            .expect("header present");
        let parsed: Value = serde_json::from_str(&header).unwrap();
        assert_eq!(parsed["owning_device_id"], "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(parsed["session_ref"], "br_remote_session_1");
        assert_eq!(parsed["expected_generation"], 7);

        // Raw prompt text key or excessive TTL (> 24h) is rejected fail-closed
        let with_raw_text = json!({
            "relayed_source_turn": {
                "owning_device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "session_ref": "br_remote_session_1",
                "user_text_sha256": valid_digest,
                "user_text": "secret raw prompt text",
                "expected_generation": 7,
                "observed_at": 1_000,
                "expires_at": 601_000,
                "provider": "chatgpt"
            }
        });
        assert!(LocalMcpTransport::relayed_source_turn_header(with_raw_text.as_object()).is_err());

        let excessive_ttl = json!({
            "relayed_source_turn": {
                "owning_device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "session_ref": "br_remote_session_1",
                "user_text_sha256": valid_digest,
                "expected_generation": 7,
                "observed_at": 1_000,
                "expires_at": 1_000 + MAX_RELAYED_SOURCE_TURN_TTL_MS + 1,
                "provider": "chatgpt"
            }
        });
        assert!(LocalMcpTransport::relayed_source_turn_header(excessive_ttl.as_object()).is_err());
    }

    #[test]
    fn local_mcp_timeout_extends_only_capped_herdr_exec_requests() {
        let clamped_exec = clamp_request_timeout(
            Some(60_000.0),
            LOCAL_MCP_DEFAULT_TIMEOUT_MS,
            LOCAL_MCP_MAX_TIMEOUT_MS,
        );
        assert_eq!(
            apply_exec_settlement_grace("herdr_exec", clamped_exec),
            65_000
        );
        let clamped_short = clamp_request_timeout(
            Some(15_000.0),
            LOCAL_MCP_DEFAULT_TIMEOUT_MS,
            LOCAL_MCP_MAX_TIMEOUT_MS,
        );
        assert_eq!(
            apply_exec_settlement_grace("herdr_exec", clamped_short),
            15_000
        );
        let clamped_inspect = clamp_request_timeout(
            Some(60_000.0),
            LOCAL_MCP_DEFAULT_TIMEOUT_MS,
            LOCAL_MCP_MAX_TIMEOUT_MS,
        );
        assert_eq!(
            apply_exec_settlement_grace("herdr_inspect", clamped_inspect),
            60_000
        );
    }
}
