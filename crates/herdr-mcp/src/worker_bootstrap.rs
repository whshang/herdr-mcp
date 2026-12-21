use crate::locale::Locale;
use crate::paths::RuntimePaths;
use crate::release_trust;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::IsTerminal;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
const CLOUDFLARE_DEVICE_AUTH: &str = "https://dash.cloudflare.com/oauth2/device/auth";
const CLOUDFLARE_TOKEN: &str = "https://dash.cloudflare.com/oauth2/token";
const CLOUDFLARE_CLIENT_ID: &str = "54d11594-84e4-41aa-b438-e81b8fa78ee7";
const CLOUDFLARE_SCOPES: &str = "account:read user:read workers_scripts:write offline_access";
const EDGE_COMPATIBILITY_DATE: &str = "2024-09-23";
const EDGE_MAIN_MODULE: &str = "herdr-edge.mjs";
const EDGE_CRON: &str = "*/10 * * * *";
const EDGE_MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const EDGE_BUNDLE_MAX_BYTES: usize = 64 * 1024 * 1024;
const EDGE_ATTESTATION_MAX_BYTES: usize = 2 * 1024 * 1024;
const JOURNAL_SCHEMA: u32 = 1;
const JOURNAL_FILE: &str = "first-worker-v1.json";
const TEMP_OPERATOR_SECRET: &str = "STATIC_MCP_BEARER_SECRET";
const TEMP_OPERATOR_EXPIRY_SECRET: &str = "STATIC_MCP_BEARER_EXPIRES_AT_MS";
const PAIRING_PEPPER_SECRET: &str = "LINK_SHARED_SECRET";
/// Frozen runtime contract the v1.0.5 Edge publishes in
/// `currentRuntimeContract*` (that release's previous rollback baseline,
/// epoch 3). Current Link admission does not include it. Bootstrap may
/// recognize it only as "this script is a Herdr Worker"; recognition is not
/// proof the device registry is empty and does not admit a Link.
const V105_PUBLISHED_RUNTIME_EPOCH: u64 = 3;
const V105_PUBLISHED_RUNTIME_HASH: &str =
    "sha256:05350993b3e964ab28c8b586c3fdbffa5fa615025bc7f3e93eb6aa960c901fc5";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const PAIRING_PREFLIGHT_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const DEVICE_FLOW_MAX: Duration = Duration::from_secs(300);
const TEMP_OPERATOR_TTL: Duration = Duration::from_secs(10 * 60);
const CLOUDFLARE_DOH_HOST: &str = "cloudflare-dns.com";
const GOOGLE_DOH_HOST: &str = "dns.google";
const MANAGED_HOSTS_MARKER: &str = "# herdr-mcp workers.dev";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Classified,
    SubdomainReady,
    WorkerDeploying,
    WorkerDeployed,
    SecretsProvisioned,
    DeviceEnrolled,
    OperatorRemoved,
    OperationalReady,
}

impl Phase {
    /// Snake-case serde name, for read-only diagnostics that must not expose
    /// the internal enum.
    fn as_str(self) -> &'static str {
        match self {
            Self::Classified => "classified",
            Self::SubdomainReady => "subdomain_ready",
            Self::WorkerDeploying => "worker_deploying",
            Self::WorkerDeployed => "worker_deployed",
            Self::SecretsProvisioned => "secrets_provisioned",
            Self::DeviceEnrolled => "device_enrolled",
            Self::OperatorRemoved => "operator_removed",
            Self::OperationalReady => "operational_ready",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BootstrapJournal {
    schema: u32,
    phase: Phase,
    source_commit: String,
    runtime_version: String,
    account_id: String,
    worker_name: String,
    workers_dev_origin: Option<String>,
    canonical_device_id: Option<String>,
    expected_runtime_generation: Option<String>,
    updated_at_ms: u64,
    /// Set only after an authenticated empty-registry proof, when the existing
    /// script still has to be upgraded in place before enrollment. It never
    /// authorizes a second fleet or a Worker that already has pairing-secret
    /// material.
    #[serde(default)]
    recovery_upgrade: bool,
}

impl BootstrapJournal {
    fn new(
        source_commit: String,
        runtime_version: String,
        account_id: String,
        worker_name: String,
    ) -> Self {
        Self {
            schema: JOURNAL_SCHEMA,
            phase: Phase::Classified,
            source_commit,
            runtime_version,
            account_id,
            worker_name,
            workers_dev_origin: None,
            canonical_device_id: None,
            expected_runtime_generation: current_runtime_generation(),
            updated_at_ms: now_ms(),
            recovery_upgrade: false,
        }
    }

    fn advance(&mut self, phase: Phase) {
        if phase > self.phase {
            self.phase = phase;
        }
        self.updated_at_ms = now_ms();
    }
}

struct SecretBytes(Vec<u8>);

impl SecretBytes {
    fn from_string(value: String) -> Result<Self, String> {
        if value.trim().is_empty() {
            return Err("credential is empty".to_owned());
        }
        Ok(Self(value.into_bytes()))
    }

    fn expose(&self) -> Result<&str, String> {
        std::str::from_utf8(&self.0).map_err(|_| "credential is not UTF-8".to_owned())
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretBytes([REDACTED])")
    }
}

#[derive(Deserialize)]
struct DeviceFlowAuthorizationResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct DeviceFlowTokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct Account {
    id: String,
    name: String,
}

#[derive(Debug, Clone)]
struct Script {
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerDomain {
    service: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExistingWorkerStatus {
    pub edge_origin: String,
    pub worker_name: String,
    pub edge_version: String,
    pub target_version: String,
    /// The Worker was identified through the 0.4.x wrangler template's generic
    /// `EDGE_PROJECT = "herdr-edge"`; the script name came from its workers.dev
    /// origin. An in-place update rewrites EDGE_PROJECT to the script name.
    pub legacy_generic_project: bool,
    /// A legacy generic health identity is served through a custom domain, so
    /// the real Cloudflare script name must be proven through the account's
    /// custom-domain mapping before any mutation can be attempted.
    pub legacy_custom_domain: bool,
}

impl ExistingWorkerStatus {
    pub(crate) fn update_required(&self) -> bool {
        self.edge_version != self.target_version
    }

    pub(crate) fn public_view(&self) -> Value {
        json!({
            "configured": true,
            "edge_origin": self.edge_origin,
            "worker": self.worker_name,
            "edge_version": self.edge_version,
            "target_version": self.target_version,
            "update_required": self.update_required(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AmbiguousFleetReason {
    OccupiedName,
    FleetStateUnproven,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FleetClassification {
    FirstFleet,
    ResumeOwned,
    ExistingFleet {
        worker_name: String,
    },
    AmbiguousTarget {
        reason: AmbiguousFleetReason,
    },
    /// Missing local journal, but authenticated Cloudflare evidence shows this
    /// account's target Worker has no fleet pairing secret and its settings
    /// match an unenrolled workers.dev bootstrap. Registry emptiness is NOT
    /// decided here.
    RecoverableUnenrolled {
        worker_name: String,
    },
}

#[derive(Debug, Default)]
struct MutationGate {
    classification_complete: bool,
}

impl MutationGate {
    fn mark_classified(&mut self) {
        self.classification_complete = true;
    }

    fn require(&self, operation: &str) -> Result<(), String> {
        if self.classification_complete {
            Ok(())
        } else {
            Err(format!(
                "bootstrap invariant refused Cloudflare mutation '{operation}' before fleet classification"
            ))
        }
    }
}

#[derive(Debug, Clone)]
struct EdgeHttpClient {
    client: reqwest::blocking::Client,
}

impl EdgeHttpClient {
    fn direct() -> Result<Self, String> {
        Self::build(None, None)
    }

    fn via_proxy(proxy: &crate::link::proxy::ResolvedProxy) -> Result<Self, String> {
        Self::build(Some(proxy.url.as_str()), None)
    }

    fn direct_resolved(host: &str, ips: &[IpAddr]) -> Result<Self, String> {
        Self::build(None, Some((host, ips)))
    }

    fn cloudflare_dns() -> Result<Self, String> {
        Self::build(
            None,
            Some((CLOUDFLARE_DOH_HOST, &cloudflare_doh_bootstrap_ips())),
        )
    }

    fn google_dns() -> Result<Self, String> {
        Self::build(None, Some((GOOGLE_DOH_HOST, &google_doh_bootstrap_ips())))
    }

    fn via_socks_resolved(
        proxy: &crate::link::proxy::ResolvedProxy,
        host: &str,
        ips: &[IpAddr],
    ) -> Result<Self, String> {
        let proxy_url = local_dns_socks_proxy_url(proxy)?;
        Self::build(Some(&proxy_url), Some((host, ips)))
    }

    fn build(
        proxy_url: Option<&str>,
        resolved_host: Option<(&str, &[IpAddr])>,
    ) -> Result<Self, String> {
        let client =
            build_edge_reqwest_client(proxy_url, resolved_host, &EdgeClientProfile::standard())?;
        Ok(Self { client })
    }
}

fn local_dns_socks_proxy_url(proxy: &crate::link::proxy::ResolvedProxy) -> Result<String, String> {
    let mut url = proxy
        .url
        .parse::<url::Url>()
        .map_err(|_| "cannot parse bootstrap SOCKS proxy URL".to_owned())?;
    if !matches!(url.scheme(), "socks5" | "socks5h") {
        return Err("trusted-DNS bootstrap fallback requires a SOCKS5 proxy".to_owned());
    }
    url.set_scheme("socks5")
        .map_err(|_| "cannot configure local-DNS SOCKS5 proxy".to_owned())?;
    Ok(url.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgePreflightFailureKind {
    /// Network unreachable before any TLS/HTTP exchange with Edge completed:
    /// connect timeout, connection refused, host/network unreachable, or DNS failure.
    UnreachableBeforeSend,
    /// TLS certificate verification or handshake failure. Never fall back to relay.
    TlsFailure,
    /// Edge responded with HTTP 3xx/4xx/5xx or failed health validation. Never fall back to relay.
    HttpOrValidation,
    /// Other client/transport error not proven to have failed before sending.
    OtherTransport,
}

#[derive(Debug, Clone)]
pub(crate) struct EdgePreflightError {
    pub(crate) kind: EdgePreflightFailureKind,
    pub(crate) message: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PairingClientOptions {
    pub(crate) connect_timeout: Duration,
    pub(crate) request_timeout: Duration,
    pub(crate) allow_system_fallbacks: bool,
    #[cfg(test)]
    pub(crate) extra_root_ca_pem: Option<Vec<u8>>,
    #[cfg(test)]
    pub(crate) dns_overrides: Vec<(String, Vec<SocketAddr>)>,
    #[cfg(test)]
    pub(crate) test_proxy_url: Option<String>,
}

impl PairingClientOptions {
    pub(crate) fn production() -> Self {
        Self {
            connect_timeout: PAIRING_PREFLIGHT_CONNECT_TIMEOUT,
            request_timeout: HTTP_TIMEOUT,
            allow_system_fallbacks: true,
            #[cfg(test)]
            extra_root_ca_pem: None,
            #[cfg(test)]
            dns_overrides: Vec::new(),
            #[cfg(test)]
            test_proxy_url: None,
        }
    }
}

struct EdgeClientProfile<'a> {
    connect_timeout: Option<Duration>,
    request_timeout: Duration,
    disable_redirects: bool,
    allow_system_fallbacks: bool,
    proxy_error_label: &'static str,
    client_error_label: &'static str,
    #[cfg(test)]
    extra_root_ca_pem: Option<&'a [u8]>,
    #[cfg(test)]
    dns_overrides: &'a [(String, Vec<SocketAddr>)],
    #[cfg(test)]
    test_proxy_url: Option<&'a str>,
    #[cfg(not(test))]
    _phantom: std::marker::PhantomData<&'a ()>,
}

impl<'a> EdgeClientProfile<'a> {
    fn standard() -> Self {
        Self {
            connect_timeout: None,
            request_timeout: HTTP_TIMEOUT,
            disable_redirects: false,
            allow_system_fallbacks: true,
            proxy_error_label: "bootstrap Edge",
            client_error_label: "bootstrap Edge",
            #[cfg(test)]
            extra_root_ca_pem: None,
            #[cfg(test)]
            dns_overrides: &[],
            #[cfg(test)]
            test_proxy_url: None,
            #[cfg(not(test))]
            _phantom: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    fn standard_with_test_overrides(options: &'a PairingClientOptions) -> Self {
        Self {
            connect_timeout: None,
            request_timeout: HTTP_TIMEOUT,
            disable_redirects: false,
            allow_system_fallbacks: options.allow_system_fallbacks,
            proxy_error_label: "bootstrap Edge",
            client_error_label: "bootstrap Edge",
            extra_root_ca_pem: options.extra_root_ca_pem.as_deref(),
            dns_overrides: &options.dns_overrides,
            test_proxy_url: options.test_proxy_url.as_deref(),
        }
    }

    fn pairing(options: &'a PairingClientOptions) -> Self {
        Self {
            connect_timeout: Some(options.connect_timeout),
            request_timeout: options.request_timeout,
            disable_redirects: true,
            allow_system_fallbacks: options.allow_system_fallbacks,
            proxy_error_label: "pairing Edge",
            client_error_label: "pairing HTTP",
            #[cfg(test)]
            extra_root_ca_pem: options.extra_root_ca_pem.as_deref(),
            #[cfg(test)]
            dns_overrides: &options.dns_overrides,
            #[cfg(test)]
            test_proxy_url: options.test_proxy_url.as_deref(),
            #[cfg(not(test))]
            _phantom: std::marker::PhantomData,
        }
    }
}

pub(crate) fn build_pairing_http_client(
    options: &PairingClientOptions,
) -> Result<reqwest::blocking::Client, String> {
    build_edge_reqwest_client(None, None, &EdgeClientProfile::pairing(options))
}

fn build_edge_reqwest_client(
    proxy_url: Option<&str>,
    resolved_host: Option<(&str, &[IpAddr])>,
    profile: &EdgeClientProfile<'_>,
) -> Result<reqwest::blocking::Client, String> {
    let mut builder = reqwest::blocking::Client::builder().timeout(profile.request_timeout);
    if let Some(connect_timeout) = profile.connect_timeout {
        builder = builder.connect_timeout(connect_timeout);
    }
    if profile.disable_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if proxy_url.is_none() {
        builder = builder.no_proxy();
    }
    if let Some(proxy_url) = proxy_url {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| {
            format!(
                "cannot configure {} proxy: {error}",
                profile.proxy_error_label
            )
        })?;
        builder = builder.proxy(proxy);
    }
    if let Some((host, ips)) = resolved_host {
        if ips.is_empty() {
            return Err("trusted DNS returned no usable Worker address".to_owned());
        }
        let addrs = ips
            .iter()
            .copied()
            .map(|ip| SocketAddr::new(ip, 443))
            .collect::<Vec<_>>();
        builder = builder.resolve_to_addrs(host, &addrs);
    }
    #[cfg(test)]
    {
        if let Some(ca_pem) = profile.extra_root_ca_pem {
            let cert = reqwest::Certificate::from_pem(ca_pem)
                .map_err(|error| format!("cannot load test root CA certificate: {error}"))?;
            builder = builder.add_root_certificate(cert);
        }
        for (host, addrs) in profile.dns_overrides {
            builder = builder.resolve_to_addrs(host, addrs);
        }
    }
    builder.build().map_err(|error| {
        format!(
            "cannot create {} client: {error}",
            profile.client_error_label
        )
    })
}

fn error_chain_has_tls_failure(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if source.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        if let Some(io_err) = source.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_err.get_ref()
            && inner.downcast_ref::<rustls::Error>().is_some()
        {
            return true;
        }
        let message = source.to_string().to_ascii_lowercase();
        if message.contains("invalid peer certificate")
            || message.contains("unknownissuer")
            || message.contains("unknown issuer")
            || message.contains("notvalidforname")
            || message.contains("not valid for name")
            || message.contains("certificate")
            || message.contains("tls handshake")
            || message.contains("received fatal alert")
            || message.contains("invalid tls")
        {
            return true;
        }
        current = source.source();
    }
    false
}

pub(crate) fn classify_reqwest_error(error: &reqwest::Error) -> EdgePreflightFailureKind {
    if error_chain_has_tls_failure(error) {
        return EdgePreflightFailureKind::TlsFailure;
    }
    if error.is_connect() {
        if error.is_timeout() {
            return EdgePreflightFailureKind::UnreachableBeforeSend;
        }
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(source) = current {
            if let Some(io_err) = source.downcast_ref::<std::io::Error>() {
                match io_err.kind() {
                    std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::AddrNotAvailable
                    | std::io::ErrorKind::TimedOut => {
                        return EdgePreflightFailureKind::UnreachableBeforeSend;
                    }
                    _ => {}
                }
            }
            let message = source.to_string().to_ascii_lowercase();
            if message.contains("dns error")
                || message.contains("failed to lookup address")
                || message.contains("name or service not known")
                || message.contains("nodename nor servname")
                || message.contains("no such host")
                || message.contains("temporary failure in name resolution")
            {
                return EdgePreflightFailureKind::UnreachableBeforeSend;
            }
            current = source.source();
        }
    }
    EdgePreflightFailureKind::OtherTransport
}

#[derive(Debug)]
enum EdgeHealthProbeError {
    Transport(String),
    Validation(String),
}

impl EdgeHealthProbeError {
    fn may_retry_via_proxy(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    fn into_message(self) -> String {
        match self {
            Self::Transport(message) | Self::Validation(message) => message,
        }
    }
}

struct Cloudflare<'a> {
    client: reqwest::blocking::Client,
    token: &'a SecretBytes,
}

impl<'a> Cloudflare<'a> {
    fn new(token: &'a SecretBytes) -> Result<Self, String> {
        let client = crate::link::proxy::apply_blocking_outbound_proxy(
            reqwest::blocking::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::limited(4)),
        )
        .build()
        .map_err(|error| format!("cannot create Cloudflare HTTP client: {error}"))?;
        Ok(Self { client, token })
    }

    fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(reqwest::StatusCode, Value), String> {
        let url = format!("{CLOUDFLARE_API}/{path}");
        let mut request = self
            .client
            .request(method, &url)
            .bearer_auth(self.token.expose()?);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().map_err(|error| {
            sanitize_error(&format!("Cloudflare request failed: {error}"), self.token)
        })?;
        let status = response.status();
        let payload: Value = response
            .json()
            .map_err(|_| format!("Cloudflare returned non-JSON HTTP {}", status.as_u16()))?;
        Ok((status, payload))
    }

    fn result(&self, status: reqwest::StatusCode, payload: Value) -> Result<Value, String> {
        let success = payload
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(status.is_success());
        if !status.is_success() || !success {
            let summary = cloudflare_error_summary(&payload);
            return Err(sanitize_error(
                &format!("Cloudflare API HTTP {}: {summary}", status.as_u16()),
                self.token,
            ));
        }
        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let (status, payload) = self.send(method, path, body)?;
        self.result(status, payload)
    }

    fn accounts(&self) -> Result<Vec<Account>, String> {
        let result = self.request(reqwest::Method::GET, "accounts?per_page=100", None)?;
        let array = result
            .as_array()
            .ok_or_else(|| "Cloudflare account list returned an invalid result".to_owned())?;
        let mut accounts = Vec::new();
        for item in array {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unnamed account");
            if valid_account_id(id) {
                accounts.push(Account {
                    id: id.to_owned(),
                    name: name.to_owned(),
                });
            }
        }
        Ok(accounts)
    }

    fn scripts(&self, account_id: &str) -> Result<Vec<Script>, String> {
        let result = self.request(
            reqwest::Method::GET,
            &format!("accounts/{account_id}/workers/scripts"),
            None,
        )?;
        let array = result
            .as_array()
            .ok_or_else(|| "Cloudflare Worker inventory returned an invalid result".to_owned())?;
        let mut scripts = Vec::new();
        for item in array {
            if let Some(name) = item
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
            {
                scripts.push(Script {
                    name: name.to_owned(),
                });
            }
        }
        Ok(scripts)
    }

    fn worker_domains_for_hostname(
        &self,
        account_id: &str,
        hostname: &str,
    ) -> Result<Vec<WorkerDomain>, String> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hostname", hostname)
            .finish();
        let result = self.request(
            reqwest::Method::GET,
            &format!("accounts/{account_id}/workers/domains?{query}"),
            None,
        )?;
        let array = result.as_array().ok_or_else(|| {
            "Cloudflare Worker custom-domain inventory returned an invalid result".to_owned()
        })?;
        let mut domains = Vec::new();
        for item in array {
            let Some(row_hostname) = item.get("hostname").and_then(Value::as_str) else {
                continue;
            };
            if row_hostname != hostname {
                continue;
            }
            let service = item
                .get("service")
                .and_then(Value::as_str)
                .filter(|value| valid_worker_name(value))
                .ok_or_else(|| {
                    "Cloudflare Worker custom-domain mapping has no valid service identity; no mutation was attempted"
                        .to_owned()
                })?;
            domains.push(WorkerDomain {
                service: service.to_owned(),
            });
        }
        Ok(domains)
    }

    fn script_settings(&self, account_id: &str, worker_name: &str) -> Result<Value, String> {
        self.request(
            reqwest::Method::GET,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/settings"),
            None,
        )
    }

    fn workers_subdomain(&self, account_id: &str) -> Result<Option<String>, String> {
        let (status, payload) = self.send(
            reqwest::Method::GET,
            &format!("accounts/{account_id}/workers/subdomain"),
            None,
        )?;
        if workers_subdomain_is_absent(status, &payload) {
            return Ok(None);
        }
        let result = self.result(status, payload)?;
        Ok(result
            .get("subdomain")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned))
    }

    fn create_workers_subdomain(
        &self,
        gate: &MutationGate,
        account_id: &str,
        candidate: &str,
    ) -> Result<String, String> {
        gate.require("create workers.dev subdomain")?;
        self.request(
            reqwest::Method::PUT,
            &format!("accounts/{account_id}/workers/subdomain"),
            Some(&json!({ "subdomain": candidate })),
        )?;
        self.workers_subdomain(account_id)?.ok_or_else(|| {
            "Cloudflare subdomain creation returned no verified subdomain".to_owned()
        })
    }

    fn upload_worker(
        &self,
        gate: &MutationGate,
        account_id: &str,
        worker_name: &str,
        bundle: &[u8],
        metadata: &Value,
        strict_binding_inherit: bool,
    ) -> Result<(), String> {
        gate.require("deploy Worker")?;
        let module = reqwest::blocking::multipart::Part::bytes(bundle.to_vec())
            .file_name(EDGE_MAIN_MODULE)
            .mime_str("application/javascript+module")
            .map_err(|error| format!("cannot encode Edge module upload: {error}"))?;
        let form = reqwest::blocking::multipart::Form::new()
            .text("metadata", metadata.to_string())
            .part(EDGE_MAIN_MODULE.to_owned(), module);
        let url = worker_upload_url(account_id, worker_name, strict_binding_inherit);
        let response = self
            .client
            .put(url)
            .bearer_auth(self.token.expose()?)
            .multipart(form)
            .send()
            .map_err(|error| {
                sanitize_error(
                    &format!("Cloudflare Worker upload failed: {error}"),
                    self.token,
                )
            })?;
        let status = response.status();
        let payload: Value = response.json().map_err(|_| {
            format!(
                "Cloudflare Worker upload returned non-JSON HTTP {}",
                status.as_u16()
            )
        })?;
        let success = payload
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(status.is_success());
        if !status.is_success() || !success {
            return Err(sanitize_error(
                &format!(
                    "Cloudflare Worker upload HTTP {}: {}",
                    status.as_u16(),
                    cloudflare_error_summary(&payload)
                ),
                self.token,
            ));
        }
        Ok(())
    }

    fn enable_worker_subdomain(
        &self,
        gate: &MutationGate,
        account_id: &str,
        worker_name: &str,
    ) -> Result<(), String> {
        gate.require("enable Worker workers.dev subdomain")?;
        let result = self.request(
            reqwest::Method::POST,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/subdomain"),
            Some(&json!({ "enabled": true, "previews_enabled": false })),
        )?;
        if result.get("enabled").and_then(Value::as_bool) != Some(true) {
            return Err(
                "Cloudflare did not confirm the Worker workers.dev subdomain as enabled".to_owned(),
            );
        }
        Ok(())
    }

    fn set_worker_schedule(
        &self,
        gate: &MutationGate,
        account_id: &str,
        worker_name: &str,
    ) -> Result<(), String> {
        gate.require("configure Worker cron")?;
        self.request(
            reqwest::Method::PUT,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/schedules"),
            Some(&json!([{ "cron": EDGE_CRON }])),
        )?;
        Ok(())
    }

    fn put_secret(
        &self,
        gate: &MutationGate,
        account_id: &str,
        worker_name: &str,
        name: &str,
        value: &SecretBytes,
    ) -> Result<(), String> {
        gate.require(&format!("put Worker secret {name}"))?;
        self.request(
            reqwest::Method::PUT,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/secrets"),
            Some(&json!({
                "name": name,
                "text": value.expose()?,
                "type": "secret_text",
            })),
        )?;
        Ok(())
    }

    fn list_secret_names(
        &self,
        account_id: &str,
        worker_name: &str,
    ) -> Result<Vec<String>, String> {
        let result = self.request(
            reqwest::Method::GET,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/secrets"),
            None,
        )?;
        let array = result.as_array().ok_or_else(|| {
            "Cloudflare Worker secret inventory returned an invalid result".to_owned()
        })?;
        Ok(array
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }

    fn delete_secret(
        &self,
        gate: &MutationGate,
        account_id: &str,
        worker_name: &str,
        name: &str,
    ) -> Result<(), String> {
        gate.require(&format!("delete Worker secret {name}"))?;
        self.request(
            reqwest::Method::DELETE,
            &format!("accounts/{account_id}/workers/scripts/{worker_name}/secrets/{name}?url_encoded=true"),
            None,
        )?;
        Ok(())
    }
}

fn worker_upload_url(account_id: &str, worker_name: &str, strict_binding_inherit: bool) -> String {
    let mut url = format!("{CLOUDFLARE_API}/accounts/{account_id}/workers/scripts/{worker_name}");
    if strict_binding_inherit {
        url.push_str("?bindings_inherit=strict");
    }
    url
}

pub fn run(paths: &RuntimePaths, language: Locale) -> Result<ExitCode, String> {
    if !bootstrap_platform_supported(std::env::consts::OS) {
        return Err(render_bootstrap_failure(
            "worker bootstrap is unsupported on this platform",
            paths,
            None,
            None,
            &BootstrapRunContext {
                selected_account_id: None,
                release: None,
                runtime_version: "",
            },
            language,
        ));
    }
    if paths.instance.is_named() {
        return Err(render_bootstrap_failure(
            "worker bootstrap is available only on the default Herdr instance",
            paths,
            None,
            None,
            &BootstrapRunContext {
                selected_account_id: None,
                release: None,
                runtime_version: "",
            },
            language,
        ));
    }
    // The Cloudflare account this run actually selected (if it got that far).
    // A failure before account selection cannot prove the journal's account is
    // the current one, so it must not claim recovery.
    let selected_account = std::cell::RefCell::new(None::<String>);
    run_inner(paths, language, &selected_account).map_err(|error| {
        // #865 S3: the classification is read from durable local state, never
        // from the error text, and never changes a mutation decision.
        let release = crate::runtime_meta::compiled_source_commit();
        render_bootstrap_failure(
            &error,
            paths,
            read_journal(&journal_path(paths)).ok().flatten().as_ref(),
            crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)
                .ok()
                .as_ref(),
            &BootstrapRunContext {
                selected_account_id: selected_account.borrow().as_deref(),
                release,
                runtime_version: crate::runtime_meta::runtime_version(),
            },
            language,
        )
    })
}

/// What this bootstrap run itself established (as opposed to what the local
/// journal claims): the account it actually selected and the release it runs.
struct BootstrapRunContext<'a> {
    selected_account_id: Option<&'a str>,
    release: Option<&'a str>,
    runtime_version: &'a str,
}

/// Local, read-only evidence that decides whether a bootstrap failure is
/// recoverable on this machine. `selected_account_id` is the Cloudflare account
/// this run actually proved/selected (never guessed from the journal).
struct BootstrapLocalEvidence {
    selected_account_id: Option<String>,
    expected_worker_name: Option<String>,
    local_credential_available: bool,
}

/// #865 S3: a bootstrap failure gets a next-step line that states whether
/// rerunning the same command on this machine is safe.
///
/// Recovery is only claimed when the durable first-device state really exists:
/// a complete journal for **this** release, and a local config bound to the same
/// device and public origin. Anything else (no journal, journal without a
/// canonical device id, a different release/account/Worker, a mismatched or
/// missing local binding) is a fail-closed refusal where rerunning unchanged
/// cannot succeed.
fn render_bootstrap_failure(
    message: &str,
    paths: &RuntimePaths,
    journal: Option<&BootstrapJournal>,
    config: Option<&crate::config::Config>,
    run: &BootstrapRunContext<'_>,
    language: Locale,
) -> String {
    let evidence = BootstrapLocalEvidence {
        selected_account_id: run.selected_account_id.map(str::to_owned),
        expected_worker_name: local_worker_name(),
        local_credential_available: local_device_credential_available(paths, journal),
    };
    render_bootstrap_failure_with(message, journal, config, &evidence, run, language)
}

/// The rendering half of [`render_bootstrap_failure`], with the local evidence
/// (selected account, this computer's Worker name, and whether the credential
/// store still holds the device credential) passed in so the classification
/// itself is directly testable.
fn render_bootstrap_failure_with(
    message: &str,
    journal: Option<&BootstrapJournal>,
    config: Option<&crate::config::Config>,
    evidence: &BootstrapLocalEvidence,
    run: &BootstrapRunContext<'_>,
    language: Locale,
) -> String {
    let durable = durable_first_device_state(journal, config, evidence, run);
    let next_step = if durable {
        language.text(
            "Next step: this computer's first-device journal and credential are already saved. Keep ~/.config/herdr-mcp/bootstrap/ and the device credential, resolve the local error above, then rerun `herdr-mcp worker bootstrap` on this same computer and OS account. Do not delete the journal or edit the secrets.",
            "下一步：本机首台设备的 journal 与凭据已保存。请保留 ~/.config/herdr-mcp/bootstrap/ 与设备凭据，排除上面的本地错误后，在本机、同一 OS 账号下重跑 `herdr-mcp worker bootstrap`。不要删除 journal，也不要修改密钥。",
            "次の手順：このコンピュータの最初のデバイス用 journal と資格情報は保存済みです。~/.config/herdr-mcp/bootstrap/ とデバイス資格情報を保持し、上記のローカルエラーを解消したうえで、同じコンピュータ・同じ OS アカウントで `herdr-mcp worker bootstrap` を再実行してください。journal を削除したり、シークレットを書き換えたりしないでください。",
        )
    } else {
        language.text(
            "This is a fail-closed refusal, not a transient local error: rerunning `herdr-mcp worker bootstrap` without changing the cause will refuse again. Do not delete the journal, rewrite secrets, or bypass the check. Resolve the reason above; if the local journal belongs to another release, finish or roll back that upgrade first.",
            "这是 fail-closed 拒绝，不是可恢复的本地错误：不改变原因地重跑 `herdr-mcp worker bootstrap` 仍会被拒绝。不要删除 journal、改写密钥或绕过检查。请先按上面的原因处理；若本地 journal 属于其他 release，请先完成或回滚该升级。",
            "これは fail-closed の拒否であり、一時的なローカルエラーではありません。原因を変えずに `herdr-mcp worker bootstrap` を再実行しても再び拒否されます。journal を削除したり、シークレットを書き換えたり、チェックを迂回したりしないでください。上記の原因を解消してください。ローカルの journal が別リリースのものである場合は、そのアップグレードを完了またはロールバックしてください。",
        )
    };
    format!("{message}\n\n{next_step}")
}

fn durable_first_device_state(
    journal: Option<&BootstrapJournal>,
    config: Option<&crate::config::Config>,
    evidence: &BootstrapLocalEvidence,
    run: &BootstrapRunContext<'_>,
) -> bool {
    let (Some(journal), Some(config)) = (journal, config) else {
        return false;
    };
    let Some(device) = journal.canonical_device_id.as_deref() else {
        return false;
    };
    if journal.phase < Phase::SecretsProvisioned || journal.phase >= Phase::OperationalReady {
        return false;
    }
    let same_release = run
        .release
        .is_some_and(|commit| commit == journal.source_commit)
        && run.runtime_version == journal.runtime_version;
    // The recovery path re-proves the Cloudflare account/Worker before any
    // mutation. Nothing local can prove the account externally, so it must at
    // least be recorded, and the Worker must still be this computer's Worker;
    // an empty or switched identity is treated as a fail-closed refusal.
    //
    // The account comparison mirrors `validate_journal(..., &account.id, ...)`:
    // it must be the account this run actually selected. A failure before that
    // selection, or a different account, is a fail-closed refusal.
    let identity_recorded = !journal.account_id.trim().is_empty()
        && !journal.worker_name.trim().is_empty()
        && evidence.selected_account_id.as_deref() == Some(journal.account_id.as_str())
        && evidence.expected_worker_name.as_deref() == Some(journal.worker_name.as_str());
    same_release
        && identity_recorded
        && config.edge_device_id.as_deref() == Some(device)
        && same_bootstrap_origin(
            config.edge_public_origin.as_deref(),
            journal.workers_dev_origin.as_deref(),
        )
        // The real retry authenticates with this credential; without it the
        // rerun cannot succeed, so the hint must not claim recovery. Only the
        // availability is checked here; the secret is never read into output.
        && evidence.local_credential_available
}

fn local_worker_name() -> Option<String> {
    worker_name().ok()
}

/// Whether the credential store still holds this device's bootstrap credential
/// (`stored_bootstrap_credential` performs the same existence/validity check the
/// real retry does). Errors are collapsed to `false`: the secret is never
/// rendered, and an unavailable credential is a fail-closed refusal.
fn local_device_credential_available(
    paths: &RuntimePaths,
    journal: Option<&BootstrapJournal>,
) -> bool {
    let Some(journal) = journal else {
        return false;
    };
    let (Some(origin), Some(device)) = (
        journal.workers_dev_origin.as_deref(),
        journal.canonical_device_id.as_deref(),
    ) else {
        return false;
    };
    crate::worker::stored_bootstrap_credential(paths, origin, device).is_ok()
}

fn bootstrap_platform_supported(os: &str) -> bool {
    matches!(os, "macos" | "linux" | "windows")
}

pub(crate) fn existing_worker_status(
    paths: &RuntimePaths,
    target_version: &str,
) -> Result<Option<ExistingWorkerStatus>, String> {
    let config = crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let Some(edge_origin) = configured_or_link_edge_origin(&config, paths)? else {
        return Ok(None);
    };
    let client = client_for_edge_origin(&edge_origin)?;
    let response = client
        .get(format!("{edge_origin}/health"))
        .send()
        .map_err(|error| format!("cannot read current Worker health: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "current Worker health returned HTTP {}",
            status.as_u16()
        ));
    }
    let payload: Value = response
        .json()
        .map_err(|_| "current Worker health returned invalid JSON".to_owned())?;
    validate_edge_transport_payload(&payload, &edge_origin)?;
    let identity = resolve_worker_service_identity(&payload, &edge_origin)?;
    let worker_name = identity.script_name;
    let edge_version = payload
        .get("edgeVersion")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.len() <= 128)
        .ok_or_else(|| "current Worker health returned no Edge release version".to_owned())?
        .to_owned();
    Ok(Some(ExistingWorkerStatus {
        edge_origin,
        worker_name,
        edge_version,
        target_version: target_version.to_owned(),
        legacy_generic_project: identity.legacy_generic_project,
        legacy_custom_domain: identity.legacy_custom_domain,
    }))
}

/// The Worker origin this computer uses. 1.x records it as
/// `edge.public_origin`; pre-1.0 installs deployed from the wrangler template
/// may record it only as the production Link's `HERDR_EDGE_URL`. Returning
/// `None` makes `worker update` report `edge_not_configured`, so an origin that
/// is present only in the Link must never be treated as "no Worker": the major
/// upgrade bridge would otherwise report success while the old Worker, which
/// rejects the 1.x Link, is left in place.
fn configured_or_link_edge_origin(
    config: &crate::config::Config,
    paths: &RuntimePaths,
) -> Result<Option<String>, String> {
    if let Some(origin) = config.edge_public_origin.clone() {
        return Ok(Some(origin));
    }
    if paths.instance.is_named() {
        return Ok(None);
    }
    Ok(crate::worker::production_link_identity()?.and_then(|identity| identity.edge_origin))
}

pub(crate) fn update_current_worker(paths: &RuntimePaths) -> Result<Value, String> {
    let channel = crate::runtime_meta::runtime_channel();
    let has_dev_bundle_override = std::env::var_os("HERDR_MCP_EDGE_BUNDLE_PATH").is_some();
    if !worker_update_channel_allowed(channel, has_dev_bundle_override) {
        return Err(
            "worker update requires an installed PROD release runtime; an exact DEV/UAT candidate may run it only with an explicit HERDR_MCP_EDGE_BUNDLE_PATH from the same qualified artifact"
                .to_owned(),
        );
    }
    let source_commit = crate::runtime_meta::compiled_source_commit()
        .filter(|value| valid_source_commit(value))
        .ok_or_else(|| "worker update requires an exact release source commit".to_owned())?;
    update_existing_worker_for_release(paths, source_commit, crate::runtime_meta::runtime_version())
}

fn worker_update_channel_allowed(channel: &str, has_dev_bundle_override: bool) -> bool {
    channel == "prod" || (channel == "dev" && has_dev_bundle_override)
}

pub(crate) fn update_existing_worker_for_release(
    paths: &RuntimePaths,
    source_commit: &str,
    target_version: &str,
) -> Result<Value, String> {
    if paths.instance.is_named() {
        return Err("worker update is available only on the default Herdr instance".to_owned());
    }
    if !valid_source_commit(source_commit) {
        return Err("worker update requires an exact release source commit".to_owned());
    }
    let config = crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    // An enrolled device id proves fleet membership directly. A pre-1.0
    // single-device install (deployed from the wrangler template) never
    // enrolled one; it may still update its own Worker when its production Link
    // runs as that Worker's legacy default workstation. That claim is re-proved
    // against the live Cloudflare settings below before any mutation.
    let legacy_default_workstation = if config.edge_device_id.is_some() {
        None
    } else {
        let workstation = crate::worker::production_link_identity()?
            .and_then(|identity| identity.workstation_id)
            .ok_or_else(|| {
                "worker update requires this computer to be enrolled in the existing fleet, or to run that Worker's legacy default-workstation production Link"
                    .to_owned()
            })?;
        Some(workstation)
    };
    let Some(mut current) = existing_worker_status(paths, target_version)? else {
        return Ok(json!({
            "ok": true,
            "code": "worker_update_skipped",
            "changed": false,
            "reason": "edge_not_configured",
        }));
    };
    if !current.update_required() {
        return Ok(json!({
            "ok": true,
            "code": "worker_update_current",
            "changed": false,
            "worker": current.worker_name,
            "edge_origin": current.edge_origin,
            "version": target_version,
        }));
    }
    ensure_worker_version_can_advance(&current.edge_version, target_version)?;

    // Download and attest before asking for Cloudflare authority. A bad release
    // artifact therefore cannot turn into a control-plane mutation attempt.
    let bundle = prepare_edge_bundle(source_commit, target_version)?;
    let (token, refresh_token) = acquire_cloudflare_credential()?;
    let cloudflare = Cloudflare::new(&token)?;
    let account = if current.legacy_custom_domain {
        let (account, worker_name) =
            select_legacy_custom_domain_worker(&cloudflare, &current.edge_origin)?;
        current.worker_name = worker_name;
        account
    } else {
        select_existing_worker_account(&cloudflare, &current.worker_name)?
    };
    let scripts = cloudflare.scripts(&account.id)?;
    if !scripts
        .iter()
        .any(|script| script.name == current.worker_name)
    {
        return Err(format!(
            "the resolved Cloudflare account does not contain the health-proven Herdr Worker '{}'; no mutation was attempted",
            current.worker_name
        ));
    }
    let settings = cloudflare.script_settings(&account.id, &current.worker_name)?;
    // The configured edge origin is canonical whenever it is not itself a
    // workers.dev origin. In that case a pre-1.0 deployment may still hold its
    // canonical workers.dev OAuth identity, which we prove against the live
    // Cloudflare account/script before carrying it as a bounded alias.
    let legacy_oauth_issuer =
        if expected_worker_service_from_origin(&current.edge_origin)?.is_none() {
            legacy_custom_domain_oauth_issuer(
                &cloudflare,
                &account.id,
                &current.worker_name,
                &current.edge_origin,
                &settings,
            )?
        } else {
            None
        };
    validate_existing_worker_settings(
        &settings,
        &current.worker_name,
        &current.edge_origin,
        &current.edge_version,
        &LegacyWorkerExpectation {
            generic_project: current.legacy_generic_project,
            enrolled_fleet_member: config.edge_device_id.is_some(),
            default_workstation_id: legacy_default_workstation.as_deref(),
            oauth_issuer: legacy_oauth_issuer.as_deref(),
        },
    )?;
    let secret_names = cloudflare.list_secret_names(&account.id, &current.worker_name)?;
    let metadata = worker_update_metadata(
        &current.worker_name,
        &current.edge_origin,
        legacy_oauth_issuer.as_deref(),
        target_version,
        &settings,
        &secret_names,
    )?;
    let mut gate = MutationGate::default();
    gate.mark_classified();
    cloudflare.upload_worker(
        &gate,
        &account.id,
        &current.worker_name,
        &bundle.bytes,
        &metadata,
        true,
    )?;
    drop(refresh_token);
    drop(token);

    // Cloudflare may acknowledge the script upload before every edge location
    // serves the new deployment. Never replay the mutation. Instead, poll the
    // read-only fleet identity for a bounded interval and require it to remain
    // the exact same Worker/origin while its version converges. Once the target
    // version is visible, run the ordinary strict health admission as the final
    // post-update proof.
    wait_for_worker_update_convergence(paths, &current, target_version)?;
    Ok(json!({
        "ok": true,
        "code": "worker_update_succeeded",
        "changed": true,
        "worker": current.worker_name,
        "edge_origin": current.edge_origin,
        "previous_version": current.edge_version,
        "version": target_version,
        "connector_readd_required": false,
    }))
}

fn worker_update_readback_converged(
    previous: &ExistingWorkerStatus,
    observed: &ExistingWorkerStatus,
    target_version: &str,
) -> Result<bool, String> {
    if observed.edge_origin != previous.edge_origin {
        return Err(
            "Worker update readback changed Worker/public origin identity; refusing to continue"
                .to_owned(),
        );
    }
    if observed.edge_version == target_version {
        if observed.worker_name != previous.worker_name {
            return Err(
                "Worker update readback changed Worker/public origin identity; refusing to continue"
                    .to_owned(),
            );
        }
        return Ok(true);
    }
    if observed.edge_version == previous.edge_version {
        let same_worker = observed.worker_name == previous.worker_name
            || (previous.legacy_custom_domain
                && observed.legacy_custom_domain
                && observed.legacy_generic_project
                && observed.worker_name == LEGACY_GENERIC_WORKER_SERVICE);
        if !same_worker {
            return Err(
                "Worker update readback changed Worker/public origin identity; refusing to continue"
                    .to_owned(),
            );
        }
        return Ok(false);
    }
    Err(format!(
        "Worker update readback observed unexpected Edge version {}; expected stale {} or target {}",
        observed.edge_version, previous.edge_version, target_version
    ))
}

fn wait_for_worker_update_convergence(
    paths: &RuntimePaths,
    previous: &ExistingWorkerStatus,
    target_version: &str,
) -> Result<(), String> {
    let delays = [
        Duration::ZERO,
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
    ];
    for (attempt, delay) in delays.into_iter().enumerate() {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let observed = existing_worker_status(paths, target_version)?;
        let Some(observed) = observed else {
            return Err(
                "Worker update readback lost the configured public Worker identity".to_owned(),
            );
        };
        if worker_update_readback_converged(previous, &observed, target_version)? {
            verify_health(
                &observed.edge_origin,
                &observed.worker_name,
                Some(target_version),
            )?;
            return Ok(());
        }
        if attempt + 1 == delays.len() {
            break;
        }
    }
    Err(format!(
        "Worker update was accepted by Cloudflare but the public Edge did not converge from version {} to {} within the bounded readback window; no upload retry was attempted",
        previous.edge_version, target_version
    ))
}

fn ensure_worker_version_can_advance(current: &str, target: &str) -> Result<(), String> {
    let current = Version::parse(current)
        .map_err(|_| "current Worker edgeVersion is not valid semver; refusing an unproven in-place replacement".to_owned())?;
    let target = Version::parse(target)
        .map_err(|_| "target Worker release version is not valid semver".to_owned())?;
    if current > target {
        return Err(format!(
            "current Worker version {current} is newer than target {target}; refusing Edge downgrade"
        ));
    }
    Ok(())
}

fn same_bootstrap_origin(left: Option<&str>, right: Option<&str>) -> bool {
    let normalize = |value: Option<&str>| -> Option<String> {
        let mut config = crate::config::Config::default();
        config.set_edge_public_origin(value?).ok()?;
        config.edge_public_origin
    };
    match (normalize(left), normalize(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnrollmentStep {
    ResumeEnrollment,
    VerifyEnrolled,
    FreshPairing,
}

/// Which enrollment action a rerun must take for the journaled state. A journal
/// still at secrets_provisioned (or earlier) without a canonical device is the
/// normal retryable state of an interrupted first-pairing creation: select
/// FreshPairing and let the server-side empty-fleet fence adjudicate.
fn enrollment_step(journal: &BootstrapJournal) -> EnrollmentStep {
    if journal.phase >= Phase::DeviceEnrolled {
        EnrollmentStep::VerifyEnrolled
    } else if journal.canonical_device_id.is_some() {
        EnrollmentStep::ResumeEnrollment
    } else {
        EnrollmentStep::FreshPairing
    }
}

/// After a fresh first pairing fails to adopt, release the journal binding only
/// when Edge confirmed the unheld device was revoked: nobody can ever hold its
/// secret, and revoked rows no longer count as fleet, so the rerun can pair
/// again. Any unconfirmed revoke keeps the binding and stays fail-closed.
fn release_revoked_fresh_binding(
    journal: &mut BootstrapJournal,
    failure: &crate::worker::BootstrapAdoptFailure,
) -> bool {
    if !failure.device_revoked || journal.phase >= Phase::DeviceEnrolled {
        return false;
    }
    journal.canonical_device_id = None;
    true
}

fn fresh_adopt_failure_message(
    failure: crate::worker::BootstrapAdoptFailure,
    released: bool,
) -> String {
    if released {
        format!(
            "{}; the unheld device was revoked and the bootstrap journal binding was released, so rerun worker bootstrap to pair again",
            failure.message
        )
    } else {
        failure.message
    }
}

fn validate_local_bootstrap_binding(
    journal: Option<&BootstrapJournal>,
    config: &crate::config::Config,
    language: Locale,
) -> Result<(), String> {
    match journal.and_then(|value| value.canonical_device_id.as_deref()) {
        Some(device) => {
            let journal = journal.unwrap();
            // A journaled device with an absent or partial local binding is the
            // recoverable hole left by a failed first-Worker enrollment: the resume
            // path re-adopts and heals it. A *conflicting* binding means another
            // device/origin owns this machine and must keep failing closed.
            let config_device_conflicts = config
                .edge_device_id
                .as_deref()
                .is_some_and(|local| local != device);
            let config_origin_conflicts =
                config.edge_public_origin.as_deref().is_some_and(|local| {
                    !same_bootstrap_origin(Some(local), journal.workers_dev_origin.as_deref())
                });
            if journal.phase < Phase::SecretsProvisioned
                || journal.phase >= Phase::OperationalReady
                || journal.workers_dev_origin.as_deref().is_none()
                || config_device_conflicts
                || config_origin_conflicts
            {
                return Err("bootstrap journal and local device binding are incomplete or do not match; refusing recovery".to_owned());
            }
        }
        None if config.edge_device_id.is_some() => {
            return Err("this computer is already enrolled or has an incomplete bootstrap journal; refusing first-Worker enrollment".to_owned());
        }
        None if journal.is_some_and(|value| value.phase >= Phase::DeviceEnrolled) => {
            // Device enrollment was recorded but the canonical device id is
            // missing: that is genuine journal corruption and stays fail-closed.
            return Err(crate::bootstrap_recovery::refusal(
                crate::bootstrap_recovery::RecoveryReason::MissingCanonicalDevice,
                language,
            ));
        }
        None => {}
    }
    Ok(())
}

fn resume_persisted_bootstrap<L, V, A>(load: L, verify: V, activate: A) -> Result<(), String>
where
    L: FnOnce() -> Result<crate::worker::EnrolledCredential, String>,
    V: FnOnce(&crate::worker::EnrolledCredential) -> Result<(), String>,
    A: FnOnce(&crate::worker::EnrolledCredential) -> Result<(), String>,
{
    let enrolled = load()?;
    verify(&enrolled)?;
    activate(&enrolled)
}

fn run_inner(
    paths: &RuntimePaths,
    language: Locale,
    selected_account: &std::cell::RefCell<Option<String>>,
) -> Result<ExitCode, String> {
    let source_commit = crate::runtime_meta::compiled_source_commit()
        .filter(|value| valid_source_commit(value))
        .ok_or_else(|| {
            "worker bootstrap requires a release runtime with an exact source commit".to_owned()
        })?
        .to_owned();
    let runtime_version = crate::runtime_meta::runtime_version().to_owned();
    let journal_path = journal_path(paths);
    let existing_journal = read_journal(&journal_path)?;

    let local_config =
        crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    validate_local_bootstrap_binding(existing_journal.as_ref(), &local_config, language)?;

    println!(
        "{}",
        language.text(
            "Herdr first Worker bootstrap",
            "Herdr 首个 Worker 初始化",
            "Herdr 最初の Worker セットアップ",
        )
    );
    println!(
        "{}",
        language.text(
            "[1/7] Check — local first-device state is eligible.",
            "[1/7] 检查 — 本机符合首台设备初始化条件。",
            "[1/7] 確認 — このコンピュータは最初のデバイスとして初期化できます。",
        )
    );
    let (token, refresh_token) = acquire_cloudflare_credential_for_locale(language)?;
    let cloudflare = Cloudflare::new(&token)?;
    println!(
        "{}",
        language.text(
            "[2/7] Cloudflare — temporary authorization acquired; it will not be persisted.",
            "[2/7] Cloudflare — 已取得临时授权，不会持久保存。",
            "[2/7] Cloudflare — 一時的な認可を取得しました。永続保存はしません。",
        )
    );

    let account = select_account_for_locale(&cloudflare, language)?;
    *selected_account.borrow_mut() = Some(account.id.clone());
    println!(
        "{} {} ({}).",
        language.text(
            "[3/7] Account — using",
            "[3/7] 账户 — 使用",
            "[3/7] Account — 使用"
        ),
        account.name,
        short_id(&account.id)
    );
    let scripts = cloudflare.scripts(&account.id)?;
    let existing_subdomain = cloudflare.workers_subdomain(&account.id)?;
    let worker_name = worker_name()?;
    let observation = observe_bootstrap_scripts(
        &cloudflare,
        &account.id,
        &scripts,
        existing_subdomain.as_deref(),
        &worker_name,
        existing_journal.as_ref(),
    );
    let classification = classify_fleet(
        &observation.scripts,
        existing_subdomain.is_some(),
        &worker_name,
        existing_journal.as_ref(),
    )?;
    let mut gate = MutationGate::default();
    gate.mark_classified();

    let recovery_upgrade = match &classification {
        FleetClassification::ExistingFleet { .. } => {
            return Err(crate::bootstrap_recovery::refusal(
                crate::bootstrap_recovery::RecoveryReason::ExistingFleetMaterial,
                language,
            ));
        }
        FleetClassification::AmbiguousTarget {
            reason: AmbiguousFleetReason::OccupiedName,
        } => {
            return Err(format!(
                "Cloudflare Worker name '{worker_name}' is already occupied but could not be proven to belong to this resumable Herdr bootstrap; no mutation was attempted"
            ));
        }
        FleetClassification::AmbiguousTarget {
            reason: AmbiguousFleetReason::FleetStateUnproven,
        } => {
            return Err(format!(
                "Herdr Worker '{worker_name}' responded, but this computer has no usable bootstrap journal and authenticated Cloudflare evidence did not prove an empty unenrolled fleet. No Worker script, secret, pairing material, or enrollment change was attempted"
            ));
        }
        FleetClassification::FirstFleet | FleetClassification::ResumeOwned => None,
        FleetClassification::RecoverableUnenrolled { worker_name } => {
            let Some(subdomain) = existing_subdomain.as_deref() else {
                return Err(
                    "first-device recovery refused because the workers.dev subdomain is not proven; no mutation was attempted"
                        .to_owned(),
                );
            };
            let Some(edge_http) = observation.target_client.as_ref() else {
                return Err(
                    "first-device recovery refused because the Worker health channel is not available; no mutation was attempted"
                        .to_owned(),
                );
            };
            if let Some(journal) = existing_journal.as_ref() {
                validate_journal(
                    journal,
                    &source_commit,
                    &runtime_version,
                    &account.id,
                    worker_name,
                )
                .map_err(|_| {
                    crate::bootstrap_recovery::refusal(
                        crate::bootstrap_recovery::RecoveryReason::StaleJournal,
                        language,
                    )
                })?;
            }
            println!(
                "{}",
                language.text(
                    "Authenticated Cloudflare evidence allows a first-device check. Reading the device registry before any enrollment.",
                    "Cloudflare 认证证据允许按首台设备核对。登记前会先读取设备登记表。",
                    "認証済みの Cloudflare 証拠により、初回デバイスとして確認できます。登録の前にデバイス台帳を読み取ります。",
                )
            );
            let edge_origin = format!("https://{worker_name}.{subdomain}.workers.dev");
            prove_unenrolled_registry_empty(
                &cloudflare,
                &gate,
                &account.id,
                worker_name,
                edge_http,
                &edge_origin,
            )?;
            let upgrade_script = observation
                .scripts
                .iter()
                .find(|script| script.name == *worker_name)
                .map(|script| {
                    script.health != HealthRecognition::LinkAdmitted
                        || script.edge_version.as_deref() != Some(runtime_version.as_str())
                })
                .unwrap_or(true);
            Some(upgrade_script)
        }
    };

    let mut journal = match existing_journal {
        Some(journal) => {
            validate_journal(
                &journal,
                &source_commit,
                &runtime_version,
                &account.id,
                &worker_name,
            )
            .map_err(|_| {
                crate::bootstrap_recovery::refusal(
                    crate::bootstrap_recovery::RecoveryReason::StaleJournal,
                    language,
                )
            })?;
            journal
        }
        None => BootstrapJournal::new(
            source_commit.clone(),
            runtime_version.clone(),
            account.id.clone(),
            worker_name.clone(),
        ),
    };
    if let Some(upgrade_script) = recovery_upgrade {
        journal.recovery_upgrade = upgrade_script;
        journal.advance(if upgrade_script {
            Phase::WorkerDeploying
        } else {
            Phase::WorkerDeployed
        });
    }
    write_journal(&journal_path, &journal)?;
    // A journal at secrets_provisioned without a canonical device is the normal
    // retryable state left by an interrupted first-pairing creation, not
    // corruption: enrollment never happened, so rerunning must continue into
    // pairing creation. The server-side require_empty_fleet fence atomically
    // rejects any real non-empty fleet, so no client gate is needed here.

    let subdomain = match existing_subdomain {
        Some(value) => value,
        None => {
            let candidate = subdomain_candidate(&account.id);
            let value = cloudflare.create_workers_subdomain(&gate, &account.id, &candidate)?;
            println!("{}", language.text(
                "Cloudflare account workers.dev subdomain created and read back.",
                "Cloudflare 账户的 workers.dev 子域已创建并读回验证。",
                "Cloudflare account の workers.dev サブドメインを作成し、読み戻して確認しました。",
            ));
            value
        }
    };
    let edge_origin = format!("https://{worker_name}.{subdomain}.workers.dev");
    if journal.canonical_device_id.is_some()
        && !same_bootstrap_origin(journal.workers_dev_origin.as_deref(), Some(&edge_origin))
    {
        return Err(
            "bootstrap journal origin does not match the Cloudflare Worker; refusing recovery"
                .to_owned(),
        );
    }
    journal.workers_dev_origin = Some(edge_origin.clone());
    journal.advance(Phase::SubdomainReady);
    write_journal(&journal_path, &journal)?;

    let script_exists = scripts.iter().any(|script| script.name == worker_name);
    let edge_http = if !script_exists || journal.phase < Phase::WorkerDeployed {
        journal.advance(Phase::WorkerDeploying);
        write_journal(&journal_path, &journal)?;
        let bundle = prepare_edge_bundle(&source_commit, &runtime_version)?;
        let (metadata, strict_inherit) = if journal.recovery_upgrade && script_exists {
            let secret_names = cloudflare.list_secret_names(&account.id, &worker_name)?;
            if !recovery_upgrade_secret_names_allowed(&secret_names) {
                return Err(
                    "first-device recovery cannot upgrade this Worker because authenticated secret inventory shows fleet material or an unrecognized secret. No script upload was attempted"
                        .to_owned(),
                );
            }
            let settings = cloudflare.script_settings(&account.id, &worker_name)?;
            let metadata = worker_update_metadata(
                &worker_name,
                &edge_origin,
                None,
                &runtime_version,
                &settings,
                &secret_names,
            )?;
            (metadata, true)
        } else {
            (
                worker_upload_metadata(
                    &worker_name,
                    &edge_origin,
                    &runtime_version,
                    !script_exists,
                )?,
                false,
            )
        };
        cloudflare.upload_worker(
            &gate,
            &account.id,
            &worker_name,
            &bundle.bytes,
            &metadata,
            strict_inherit,
        )?;
        cloudflare.enable_worker_subdomain(&gate, &account.id, &worker_name)?;
        cloudflare.set_worker_schedule(&gate, &account.id, &worker_name)?;
        let edge_http = verify_health(&edge_origin, &worker_name, Some(&runtime_version))?;
        journal.advance(Phase::WorkerDeployed);
        write_journal(&journal_path, &journal)?;
        edge_http
    } else {
        let edge_http = verify_health(&edge_origin, &worker_name, None)?;
        println!(
            "{}",
            language.text(
                "Existing Herdr Worker verified; resuming configuration.",
                "已验证现有 Herdr Worker，继续配置。",
                "既存の Herdr Worker を確認しました。設定を続行します。",
            )
        );
        edge_http
    };
    println!(
        "{} {edge_origin}.",
        language.text(
            "[4/7] Worker — release-matched Worker is healthy at",
            "[4/7] Worker — 与 Release 匹配的 Worker 已健康运行于",
            "[4/7] Worker — Release と一致する Worker は正常です：",
        )
    );

    match enrollment_step(&journal) {
        EnrollmentStep::ResumeEnrollment => {
            let device_id = journal.canonical_device_id.as_deref().unwrap();
            resume_persisted_bootstrap(
                || crate::worker::stored_bootstrap_credential(paths, &edge_origin, device_id),
                |enrolled| verify_device_fleet_admin(&edge_http, &edge_origin, enrolled),
                |enrolled| {
                    let code = crate::worker::adopt_bootstrap_enrollment(
                        paths,
                        &edge_origin,
                        enrolled.clone(),
                    )
                    .map_err(|failure| failure.message)?;
                    if code != ExitCode::SUCCESS {
                        return Err(
                            "local canonical-device activation did not complete successfully"
                                .to_owned(),
                        );
                    }
                    Ok(())
                },
            )?;
            journal.advance(Phase::DeviceEnrolled);
            write_journal(&journal_path, &journal)?;
        }
        EnrollmentStep::VerifyEnrolled => {
            let device_id = journal
                .canonical_device_id
                .as_deref()
                .ok_or_else(|| "bootstrap journal is missing its canonical device".to_owned())?;
            let enrolled =
                crate::worker::stored_bootstrap_credential(paths, &edge_origin, device_id)?;
            verify_device_fleet_admin(&edge_http, &edge_origin, &enrolled)?;
            let binding_incomplete = local_config.edge_device_id.as_deref() != Some(device_id)
                || !same_bootstrap_origin(
                    local_config.edge_public_origin.as_deref(),
                    journal.workers_dev_origin.as_deref(),
                );
            if binding_incomplete {
                let code = crate::worker::adopt_bootstrap_enrollment(
                    paths,
                    &edge_origin,
                    enrolled.clone(),
                )
                .map_err(|failure| failure.message)?;
                if code != ExitCode::SUCCESS {
                    return Err(
                        "local canonical-device activation did not complete successfully"
                            .to_owned(),
                    );
                }
            }
        }
        EnrollmentStep::FreshPairing => {
            let pepper = random_secret(32)?;
            let operator = random_secret(32)?;
            let operator_expiry =
                SecretBytes::from_string(temporary_operator_expiry_ms().to_string())?;
            cloudflare.put_secret(
                &gate,
                &account.id,
                &worker_name,
                PAIRING_PEPPER_SECRET,
                &pepper,
            )?;
            cloudflare.put_secret(
                &gate,
                &account.id,
                &worker_name,
                TEMP_OPERATOR_EXPIRY_SECRET,
                &operator_expiry,
            )?;
            cloudflare.put_secret(
                &gate,
                &account.id,
                &worker_name,
                TEMP_OPERATOR_SECRET,
                &operator,
            )?;
            let names = cloudflare.list_secret_names(&account.id, &worker_name)?;
            if !names.iter().any(|name| name == PAIRING_PEPPER_SECRET)
                || !names.iter().any(|name| name == TEMP_OPERATOR_EXPIRY_SECRET)
                || !names.iter().any(|name| name == TEMP_OPERATOR_SECRET)
            {
                return Err(
                    "Worker secret provisioning could not be verified; bootstrap remains resumable"
                        .to_owned(),
                );
            }
            journal.advance(Phase::SecretsProvisioned);
            write_journal(&journal_path, &journal)?;

            let current_devices = edge_devices_with_operator(&edge_http, &edge_origin, &operator)?;
            if !current_devices.is_empty() {
                return Err("first-fleet enrollment refused because the Worker device registry is no longer empty; switch to the existing-Worker pairing flow".to_owned());
            }
            let name = crate::device_name::system_device_display_name();
            let enrolled = create_and_consume_first_pairing(
                &edge_http,
                &edge_origin,
                &operator,
                name.as_deref(),
            )?;
            verify_device_fleet_admin(&edge_http, &edge_origin, &enrolled)?;
            // Record the intended device before binding it locally. If this write or
            // the process fails, an incomplete binding is never treated as an empty fleet.
            journal.canonical_device_id = Some(enrolled.device_id.clone());
            write_journal(&journal_path, &journal)?;
            let code = match crate::worker::adopt_bootstrap_enrollment(
                paths,
                &edge_origin,
                enrolled.clone(),
            ) {
                Ok(code) => code,
                Err(failure) => {
                    let released = release_revoked_fresh_binding(&mut journal, &failure);
                    if released {
                        write_journal(&journal_path, &journal)?;
                    }
                    return Err(fresh_adopt_failure_message(failure, released));
                }
            };
            if code != ExitCode::SUCCESS {
                return Err(
                    "local canonical-device activation did not complete successfully".to_owned(),
                );
            }
            // The identity was journaled before local credential/config persistence.
            journal.advance(Phase::DeviceEnrolled);
            write_journal(&journal_path, &journal)?;
        }
    }
    println!(
        "{}",
        language.text(
            "[5/7] Computer — canonical device enrollment is active.",
            "[5/7] 电脑 — canonical device enrollment 已生效。",
            "[5/7] コンピュータ — canonical device enrollment が有効です。",
        )
    );

    remove_temporary_operator(
        |name| cloudflare.delete_secret(&gate, &account.id, &worker_name, name),
        || cloudflare.list_secret_names(&account.id, &worker_name),
    )?;
    journal.advance(Phase::OperatorRemoved);
    write_journal(&journal_path, &journal)?;

    drop(cloudflare);
    drop(refresh_token);
    drop(token);

    verify_public_oauth(&edge_http, &edge_origin)?;
    verify_current_device_inventory(paths, journal.canonical_device_id.as_deref(), &edge_http)?;
    let link = crate::link::status_report()?;
    if link.get("operational_ready").and_then(Value::as_bool) != Some(true) {
        let safe = crate::status::sanitize_probe_token(&link.to_string());
        return Err(format!(
            "bootstrap reached Link reconciliation but `herdr-mcp link status` did not report operational_ready=true: {safe}"
        ));
    }
    journal.advance(Phase::OperationalReady);
    write_journal(&journal_path, &journal)?;
    println!(
        "{}",
        language.text(
            "[6/7] Connection — `herdr-mcp link status` reports operational_ready=true.",
            "[6/7] 连接 — `herdr-mcp link status` 已报告 operational_ready=true。",
            "[6/7] 接続 — `herdr-mcp link status` が operational_ready=true を返しました。",
        )
    );
    println!(
        "{} {edge_origin}/mcp",
        language.text(
            "[7/7] Done — MCP URL:",
            "[7/7] 完成 — MCP URL：",
            "[7/7] 完了 — MCP URL:",
        )
    );
    println!("{}", language.text(
        "Next in ChatGPT: enable Developer mode for Plugins, then open Plugins → Browse plugins and add a custom plugin named `herdr`.",
        "下一步在 ChatGPT 中：开启插件 Developer mode，进入“插件 → 浏览插件”，添加名为 `herdr` 的自定义插件。",
        "次に ChatGPT で Plugins の Developer mode を有効にし、Plugins → Browse plugins から `herdr` という名前のカスタムプラグインを追加してください。",
    ));
    println!(
        "{} {edge_origin}/mcp",
        language.text(
            "Paste this complete MCP address, including `/mcp`:",
            "粘贴这个完整 MCP 地址，必须包含 `/mcp`：",
            "`/mcp` を含む完全な MCP アドレスを貼り付けてください：",
        )
    );
    println!("{}", language.text(
        "After OAuth approval, create or open a ChatGPT Project. In the first message of each new chat, use the + button to reference `herdr` so the plugin is enabled for that conversation.",
        "OAuth 完成后，请创建或打开 ChatGPT Project。每个新会话的第一条消息都用 + 按钮引用 `herdr`，确保该会话启用插件。",
        "OAuth 承認後、ChatGPT Project を作成または開いてください。各新規チャットの最初のメッセージで + ボタンから `herdr` を参照し、その会話でプラグインを有効にしてください。",
    ));
    println!(
        "{} https://dash.cloudflare.com/profile/api-tokens",
        language.text(
            "Cloudflare credential management:",
            "Cloudflare 凭据管理：",
            "Cloudflare 資格情報の管理：",
        )
    );
    println!(
        "{}",
        language.text(
            "If a Cloudflare credential appeared in any conversation or terminal, revoke it now.",
            "如果任何 Cloudflare 凭据曾出现在对话或终端中，请立即撤销。",
            "Cloudflare 資格情報が会話やターミナルに表示された場合は、今すぐ revoke してください。",
        )
    );
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthRecognition {
    Unrecognized,
    LinkAdmitted,
    HistoricalV105Published,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SecretInventory {
    NotRead,
    Unreadable,
    Names(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretDisposition {
    Unproven,
    FleetMaterial,
    Empty,
    ProbeCredentialOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistryProof {
    Empty,
    NotEmpty,
    Unproven,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedScript {
    name: String,
    health: HealthRecognition,
    edge_version: Option<String>,
    secrets: SecretInventory,
    bootstrap_identity_proven: bool,
    health_matches_journal_version: bool,
}

struct BootstrapObservation {
    scripts: Vec<ObservedScript>,
    target_client: Option<EdgeHttpClient>,
}

fn classify_fleet(
    scripts: &[ObservedScript],
    subdomain_known: bool,
    target_worker: &str,
    journal: Option<&BootstrapJournal>,
) -> Result<FleetClassification, String> {
    let target_exists = scripts.iter().any(|script| script.name == target_worker);
    let journal_matches = journal
        .map(|value| value.worker_name == target_worker)
        .unwrap_or(false);
    let journal_proves_deployed = journal
        .map(|value| value.phase >= Phase::WorkerDeployed)
        .unwrap_or(false);
    let observed_matching_health = scripts
        .iter()
        .find(|script| script.name == target_worker)
        .map(|script| script.health_matches_journal_version)
        .unwrap_or(false);
    let journal_recovery_upgrade = journal
        .map(|value| {
            value.worker_name == target_worker
                && value.recovery_upgrade
                && value.phase >= Phase::WorkerDeploying
                && value.phase < Phase::DeviceEnrolled
        })
        .unwrap_or(false);
    if target_exists
        && (journal_recovery_upgrade
            || resumable_target_observation(
                journal_matches,
                journal_proves_deployed,
                observed_matching_health,
            ))
    {
        return Ok(FleetClassification::ResumeOwned);
    }

    let mut recovery: Option<String> = None;
    let mut unproven_herdr = false;
    for script in scripts
        .iter()
        .filter(|script| script.name.starts_with("herdr-edge"))
    {
        if !subdomain_known {
            return Ok(if script.name == target_worker {
                FleetClassification::AmbiguousTarget {
                    reason: AmbiguousFleetReason::OccupiedName,
                }
            } else {
                FleetClassification::ExistingFleet {
                    worker_name: script.name.clone(),
                }
            });
        }
        if script.health == HealthRecognition::Unrecognized {
            // Another Herdr-named script whose health could not be classified
            // still blocks first-device recovery. A public 200 is not required
            // to treat that script as unresolved fleet state.
            if script.name != target_worker {
                unproven_herdr = true;
            }
            continue;
        }
        match secret_disposition(&script.secrets) {
            SecretDisposition::FleetMaterial => {
                return Ok(FleetClassification::ExistingFleet {
                    worker_name: script.name.clone(),
                });
            }
            SecretDisposition::Empty | SecretDisposition::ProbeCredentialOnly
                if script.name == target_worker && script.bootstrap_identity_proven =>
            {
                recovery = Some(script.name.clone());
            }
            SecretDisposition::Empty
            | SecretDisposition::ProbeCredentialOnly
            | SecretDisposition::Unproven => {
                unproven_herdr = true;
            }
        }
    }
    if recovery.is_some() && !unproven_herdr {
        return Ok(FleetClassification::RecoverableUnenrolled {
            worker_name: target_worker.to_owned(),
        });
    }
    if unproven_herdr {
        return Ok(FleetClassification::AmbiguousTarget {
            reason: AmbiguousFleetReason::FleetStateUnproven,
        });
    }
    if target_exists {
        return Ok(FleetClassification::AmbiguousTarget {
            reason: AmbiguousFleetReason::OccupiedName,
        });
    }
    Ok(FleetClassification::FirstFleet)
}

fn secret_disposition(inventory: &SecretInventory) -> SecretDisposition {
    let SecretInventory::Names(names) = inventory else {
        return SecretDisposition::Unproven;
    };
    if names.iter().any(|name| name == PAIRING_PEPPER_SECRET) {
        return SecretDisposition::FleetMaterial;
    }
    if names.is_empty() {
        return SecretDisposition::Empty;
    }
    if names.iter().all(|name| is_probe_operator_secret(name)) {
        return SecretDisposition::ProbeCredentialOnly;
    }
    SecretDisposition::Unproven
}

fn is_probe_operator_secret(name: &str) -> bool {
    name == TEMP_OPERATOR_SECRET || name == TEMP_OPERATOR_EXPIRY_SECRET
}

fn recovery_upgrade_secret_names_allowed(names: &[String]) -> bool {
    names.iter().all(|name| is_probe_operator_secret(name))
}

fn recovery_mutation_stage(proof: RegistryProof, upgrade_required: bool) -> &'static str {
    match proof {
        RegistryProof::Empty if upgrade_required => "strict-inherit-upgrade",
        RegistryProof::Empty => "enroll-existing-script",
        RegistryProof::NotEmpty | RegistryProof::Unproven => "operator-probe-only",
    }
}

fn registry_proof(device_count: Result<usize, ()>) -> RegistryProof {
    match device_count {
        Ok(0) => RegistryProof::Empty,
        Ok(_) => RegistryProof::NotEmpty,
        Err(()) => RegistryProof::Unproven,
    }
}

fn recognize_published_health(payload: &Value, worker_name: &str) -> HealthRecognition {
    if payload.get("ok").and_then(Value::as_bool) != Some(true)
        || payload.get("service").and_then(Value::as_str) != Some(worker_name)
    {
        return HealthRecognition::Unrecognized;
    }
    let Ok(contract) = crate::link::edge_contract::parse_edge_health_contract(&payload.to_string())
    else {
        return HealthRecognition::Unrecognized;
    };
    if crate::link::edge_contract::rust_link_admits_edge_health_contract(&contract) {
        return HealthRecognition::LinkAdmitted;
    }
    if contract.contract_epoch == V105_PUBLISHED_RUNTIME_EPOCH
        && contract.contract_hash == V105_PUBLISHED_RUNTIME_HASH
    {
        return HealthRecognition::HistoricalV105Published;
    }
    HealthRecognition::Unrecognized
}

fn proven_unenrolled_bootstrap_identity(
    settings: &Value,
    worker_name: &str,
    edge_origin: &str,
    edge_version: Option<&str>,
) -> bool {
    let Some(edge_version) = edge_version.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(bindings) = settings.get("bindings").and_then(Value::as_array) else {
        return false;
    };
    let plain = |name: &str| optional_plain_text_binding_value(bindings, name);
    let Ok(Some(edge_env)) = plain("EDGE_ENV") else {
        return false;
    };
    let Ok(Some(project)) = plain("EDGE_PROJECT") else {
        return false;
    };
    let Ok(Some(version)) = plain("EDGE_VERSION") else {
        return false;
    };
    let Ok(Some(issuer)) = plain("OAUTH_ISSUER") else {
        return false;
    };
    let Ok(workstation) = plain("DEFAULT_WORKSTATION_ID") else {
        return false;
    };
    let Ok(legacy_issuer) = plain("OAUTH_LEGACY_ISSUER") else {
        return false;
    };
    if workstation.is_some() || legacy_issuer.is_some() {
        return false;
    }
    if edge_env != "prod"
        || project != worker_name
        || version != edge_version
        || issuer != edge_origin
    {
        return false;
    }
    ["WORKSTATION_DO", "OAUTH_STORE_DO", "DEVICE_REGISTRY_DO"]
        .into_iter()
        .all(|name| {
            bindings.iter().any(|binding| {
                binding.get("type").and_then(Value::as_str) == Some("durable_object_namespace")
                    && binding.get("name").and_then(Value::as_str) == Some(name)
            })
        })
}

fn observe_bootstrap_scripts(
    cloudflare: &Cloudflare<'_>,
    account_id: &str,
    scripts: &[Script],
    subdomain: Option<&str>,
    target_worker: &str,
    journal: Option<&BootstrapJournal>,
) -> BootstrapObservation {
    let mut observed = Vec::with_capacity(scripts.len());
    let mut target_client = None;
    for script in scripts {
        let Some(subdomain) = subdomain.filter(|_| script.name.starts_with("herdr-edge")) else {
            observed.push(ObservedScript {
                name: script.name.clone(),
                health: HealthRecognition::Unrecognized,
                edge_version: None,
                secrets: SecretInventory::NotRead,
                bootstrap_identity_proven: false,
                health_matches_journal_version: false,
            });
            continue;
        };
        let origin = format!("https://{}.{subdomain}.workers.dev", script.name);
        let (health, edge_version, client) = load_worker_health(&origin, &script.name);
        let mut health_matches_journal_version = journal
            .filter(|value| {
                value.worker_name == script.name && value.phase >= Phase::WorkerDeploying
            })
            .is_some_and(|value| {
                health == HealthRecognition::LinkAdmitted
                    && edge_version.as_deref() == Some(value.runtime_version.as_str())
            });
        if !health_matches_journal_version
            && journal.is_some_and(|value| {
                value.worker_name == script.name && value.phase >= Phase::WorkerDeploying
            })
        {
            let runtime_version = journal
                .map(|value| value.runtime_version.as_str())
                .unwrap_or_default();
            health_matches_journal_version =
                verify_health(&origin, &script.name, Some(runtime_version)).is_ok();
        }
        let (secrets, bootstrap_identity_proven) = if health == HealthRecognition::Unrecognized {
            (SecretInventory::NotRead, false)
        } else {
            let secrets = match cloudflare.list_secret_names(account_id, &script.name) {
                Ok(names) => SecretInventory::Names(names),
                Err(_) => SecretInventory::Unreadable,
            };
            let identity = script.name == target_worker
                && matches!(
                    secret_disposition(&secrets),
                    SecretDisposition::Empty | SecretDisposition::ProbeCredentialOnly
                )
                && match cloudflare.script_settings(account_id, &script.name) {
                    Ok(settings) => proven_unenrolled_bootstrap_identity(
                        &settings,
                        &script.name,
                        &origin,
                        edge_version.as_deref(),
                    ),
                    Err(_) => false,
                };
            (secrets, identity)
        };
        if script.name == target_worker && client.is_some() {
            target_client = client;
        }
        observed.push(ObservedScript {
            name: script.name.clone(),
            health,
            edge_version,
            secrets,
            bootstrap_identity_proven,
            health_matches_journal_version,
        });
    }
    BootstrapObservation {
        scripts: observed,
        target_client,
    }
}

fn load_worker_health(
    origin: &str,
    worker_name: &str,
) -> (HealthRecognition, Option<String>, Option<EdgeHttpClient>) {
    let Ok(direct) = EdgeHttpClient::direct() else {
        return (HealthRecognition::Unrecognized, None, None);
    };
    match fetch_health_json(&direct, origin) {
        Ok(payload) => health_view_from_payload(payload, worker_name, direct),
        Err(error) if error.may_retry_via_proxy() => match verify_health(origin, worker_name, None)
        {
            Ok(client) => match fetch_health_json(&client, origin) {
                Ok(payload) => health_view_from_payload(payload, worker_name, client),
                Err(_) => (HealthRecognition::LinkAdmitted, None, Some(client)),
            },
            Err(_) => (HealthRecognition::Unrecognized, None, None),
        },
        Err(_) => (HealthRecognition::Unrecognized, None, None),
    }
}

fn health_view_from_payload(
    payload: Value,
    worker_name: &str,
    client: EdgeHttpClient,
) -> (HealthRecognition, Option<String>, Option<EdgeHttpClient>) {
    let version = payload
        .get("edgeVersion")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let recognition = recognize_published_health(&payload, worker_name);
    let client = if recognition == HealthRecognition::Unrecognized {
        None
    } else {
        Some(client)
    };
    (recognition, version, client)
}

enum ProbeRollback {
    Removed,
    StillPresent(String),
}

fn probe_rollback_sentence(rollback: &ProbeRollback) -> String {
    match rollback {
        ProbeRollback::Removed => "The temporary operator credential was removed.".to_owned(),
        ProbeRollback::StillPresent(error) => format!(
            "The temporary operator credential could not be removed; bootstrap is NOT complete and the bounded TTL remains the safety fence: {error}"
        ),
    }
}

fn rollback_probe_operator(
    cloudflare: &Cloudflare<'_>,
    gate: &MutationGate,
    account_id: &str,
    worker_name: &str,
) -> ProbeRollback {
    match remove_temporary_operator(
        |name| cloudflare.delete_secret(gate, account_id, worker_name, name),
        || cloudflare.list_secret_names(account_id, worker_name),
    ) {
        Ok(()) => ProbeRollback::Removed,
        Err(error) => ProbeRollback::StillPresent(error),
    }
}

fn prove_unenrolled_registry_empty(
    cloudflare: &Cloudflare<'_>,
    gate: &MutationGate,
    account_id: &str,
    worker_name: &str,
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
) -> Result<(), String> {
    let operator = random_secret(32)?;
    let expiry = SecretBytes::from_string(temporary_operator_expiry_ms().to_string())?;
    if let Err(error) = cloudflare.put_secret(
        gate,
        account_id,
        worker_name,
        TEMP_OPERATOR_EXPIRY_SECRET,
        &expiry,
    ) {
        let rollback = rollback_probe_operator(cloudflare, gate, account_id, worker_name);
        return Err(format!(
            "first-device recovery could not install a temporary operator expiry. {} {}",
            probe_rollback_sentence(&rollback),
            sanitize_error(&error, &operator)
        ));
    }
    if let Err(error) = cloudflare.put_secret(
        gate,
        account_id,
        worker_name,
        TEMP_OPERATOR_SECRET,
        &operator,
    ) {
        let rollback = rollback_probe_operator(cloudflare, gate, account_id, worker_name);
        return Err(format!(
            "first-device recovery could not install a temporary operator credential. {} {}",
            probe_rollback_sentence(&rollback),
            sanitize_error(&error, &operator)
        ));
    }
    let devices = edge_devices_with_operator(edge_http, edge_origin, &operator);
    let proof = match &devices {
        Ok(devices) => registry_proof(Ok(devices.len())),
        Err(_) => registry_proof(Err(())),
    };
    if proof == RegistryProof::Empty {
        debug_assert_ne!(
            recovery_mutation_stage(proof, true),
            "operator-probe-only",
            "empty registry must be allowed to continue"
        );
        return Ok(());
    }
    debug_assert_eq!(
        recovery_mutation_stage(proof, true),
        "operator-probe-only",
        "an unproven registry must not upgrade or enroll"
    );
    let rollback = rollback_probe_operator(cloudflare, gate, account_id, worker_name);
    let reason = match devices {
        Ok(_) => "the Worker device registry is not empty".to_owned(),
        Err(error) => format!("the Worker device registry could not be read ({error})"),
    };
    let guidance = if proof == RegistryProof::NotEmpty {
        " On an enrolled computer run `herdr-mcp worker pair`, then run `herdr-mcp worker connect <pairing-address>` here."
    } else {
        " No enrollment was attempted."
    };
    Err(format!(
        "first-device recovery stopped because {reason}. {} No pairing secret was written and the Worker script was not changed.{guidance}",
        probe_rollback_sentence(&rollback)
    ))
}

fn acquire_cloudflare_credential() -> Result<(SecretBytes, Option<SecretBytes>), String> {
    acquire_cloudflare_credential_for_locale(Locale::En)
}

fn acquire_cloudflare_credential_for_locale(
    language: Locale,
) -> Result<(SecretBytes, Option<SecretBytes>), String> {
    if let Ok(value) = std::env::var("CLOUDFLARE_API_TOKEN") {
        if !verify_api_token_shape(&value) {
            return Err("CLOUDFLARE_API_TOKEN has an invalid shape".to_owned());
        }
        let token = SecretBytes::from_string(value)?;
        verify_api_token(&token)?;
        return Ok((token, None));
    }
    match acquire_device_flow(language) {
        Ok(tokens) => Ok(tokens),
        Err(device_error) => {
            if !stdin_is_tty() {
                return Err(format!(
                    "Cloudflare device authorization failed: {device_error}. Set CLOUDFLARE_API_TOKEN in the current process to use the API-token fallback"
                ));
            }
            eprintln!(
                "{}: {device_error}",
                language.text(
                    "Cloudflare device authorization could not complete",
                    "Cloudflare 设备授权未能完成",
                    "Cloudflare デバイス認可を完了できませんでした",
                )
            );
            eprintln!("{}", language.text(
                "API-token fallback permissions: Workers Scripts -> Edit; Account Settings -> Read.",
                "API Token 备用权限：Workers Scripts -> Edit；Account Settings -> Read。",
                "API Token fallback の権限: Workers Scripts -> Edit; Account Settings -> Read。",
            ));
            let value = read_hidden_line(language.text(
                "Paste temporary Cloudflare API token (input hidden): ",
                "粘贴临时 Cloudflare API Token（输入内容隐藏）：",
                "一時的な Cloudflare API Token を貼り付けてください（入力は非表示）：",
            ))?;
            if !verify_api_token_shape(&value) {
                return Err("Cloudflare API token has an invalid shape".to_owned());
            }
            let token = SecretBytes::from_string(value)?;
            verify_api_token(&token)?;
            Ok((token, None))
        }
    }
}

fn verify_api_token(token: &SecretBytes) -> Result<(), String> {
    let client = Cloudflare::new(token)?;
    let result = client.request(reqwest::Method::GET, "user/tokens/verify", None)?;
    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "active" {
        return Err("Cloudflare API token is not active".to_owned());
    }
    Ok(())
}

fn acquire_device_flow(language: Locale) -> Result<(SecretBytes, Option<SecretBytes>), String> {
    let client = crate::link::proxy::apply_blocking_outbound_proxy(
        reqwest::blocking::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(4)),
    )
    .build()
    .map_err(|error| format!("cannot create Cloudflare device-flow client: {error}"))?;
    let body = form_body(&[
        ("client_id", CLOUDFLARE_CLIENT_ID),
        ("scope", CLOUDFLARE_SCOPES),
    ]);
    let response = client
        .post(CLOUDFLARE_DEVICE_AUTH)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .map_err(|error| format!("device authorization request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "device authorization returned HTTP {}",
            status.as_u16()
        ));
    }
    let payload: DeviceFlowAuthorizationResponse = response.json().map_err(|_| {
        format!(
            "device authorization returned invalid JSON HTTP {}",
            status.as_u16()
        )
    })?;
    let device_code = SecretBytes::from_string(payload.device_code)?;
    if payload.user_code.trim().is_empty() || payload.verification_uri.trim().is_empty() {
        return Err("device authorization response is missing required public fields".to_owned());
    }
    let user_code = payload.user_code;
    let verification_uri = payload.verification_uri;
    let expires = payload.expires_in.unwrap_or(300).min(300);
    let mut interval = payload.interval.unwrap_or(5).max(1);
    let verification_uri_complete = payload
        .verification_uri_complete
        .unwrap_or_else(|| verification_uri.clone());

    // This flow can run as the Worker-update subprocess launched by the
    // updater with stdout piped and parsed as machine-readable JSON. Keep
    // this human device-flow progress on stderr so stdout stays pure JSON.
    eprintln!("{}", language.text(
        "Cloudflare Workers Free is sufficient for Herdr. If you do not have a Cloudflare account, create one on the page that opens; signing in with Google is the simplest option.",
        "Herdr 使用 Cloudflare Workers Free 即可，不需要付费。如果没有 Cloudflare 账号，请在打开的页面免费注册；使用 Google 登录最方便。",
        "Herdr には Cloudflare Workers Free で十分で、支払いは不要です。Cloudflare アカウントがない場合は、開いたページで無料登録してください。Google サインインが最も簡単です。",
    ));
    eprintln!(
        "{} {verification_uri}",
        language.text(
            "Open this Cloudflare page and approve Herdr:",
            "打开这个 Cloudflare 页面并批准 Herdr：",
            "この Cloudflare ページを開いて Herdr を承認してください：",
        )
    );
    eprintln!(
        "{}: {user_code}",
        language.text("Verification code", "验证码", "確認コード")
    );
    eprintln!(
        "{}",
        match language {
            Locale::En => format!("Code expires in at most {expires} seconds."),
            Locale::ZhCn => format!("验证码最多 {expires} 秒后过期。"),
            Locale::Ja => format!("確認コードは最大 {expires} 秒で期限切れになります。"),
        }
    );
    open_browser(&verification_uri_complete);

    let started = std::time::Instant::now();
    let deadline = Duration::from_secs(expires).min(DEVICE_FLOW_MAX);
    loop {
        if started.elapsed() >= deadline {
            return Err("Cloudflare device authorization expired".to_owned());
        }
        std::thread::sleep(Duration::from_secs(interval));
        let body = form_body(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device_code.expose()?),
            ("client_id", CLOUDFLARE_CLIENT_ID),
        ]);
        let response = match client
            .post(CLOUDFLARE_TOKEN)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
        {
            Ok(response) => response,
            Err(_) => continue,
        };
        let payload: DeviceFlowTokenResponse = match response.json() {
            Ok(payload) => payload,
            Err(_) => continue,
        };
        if let Some(token) = payload.access_token {
            let access = SecretBytes::from_string(token)?;
            let refresh = payload
                .refresh_token
                .map(SecretBytes::from_string)
                .transpose()?;
            return Ok((access, refresh));
        }
        match payload.error.as_deref().unwrap_or("unexpected_response") {
            "authorization_pending" => {}
            "slow_down" => interval = interval.saturating_add(5).min(30),
            "access_denied" => return Err("Cloudflare authorization was denied".to_owned()),
            "expired_token" => return Err("Cloudflare device authorization expired".to_owned()),
            other => return Err(format!("Cloudflare device authorization failed: {other}")),
        }
    }
}

fn resumable_target_observation(
    journal_matches: bool,
    journal_proves_deployed: bool,
    observed_matching_health: bool,
) -> bool {
    journal_matches && (journal_proves_deployed || observed_matching_health)
}

fn temporary_operator_expiry_ms() -> u64 {
    now_ms().saturating_add(TEMP_OPERATOR_TTL.as_millis().min(u128::from(u64::MAX)) as u64)
}

fn remove_temporary_operator<D, L>(mut delete: D, mut list: L) -> Result<(), String>
where
    D: FnMut(&str) -> Result<(), String>,
    L: FnMut() -> Result<Vec<String>, String>,
{
    let before = list()?;
    if before.iter().any(|name| name == TEMP_OPERATOR_SECRET) {
        delete(TEMP_OPERATOR_SECRET).map_err(|error| {
            format!(
                "failed to delete temporary Worker operator credential; bootstrap is NOT complete and the bounded TTL remains the safety fence: {error}"
            )
        })?;
    }
    if before
        .iter()
        .any(|name| name == TEMP_OPERATOR_EXPIRY_SECRET)
    {
        delete(TEMP_OPERATOR_EXPIRY_SECRET).map_err(|error| {
            format!("failed to delete temporary Worker operator expiry marker: {error}")
        })?;
    }
    let after = list()?;
    if after.iter().any(|name| name == TEMP_OPERATOR_SECRET) {
        return Err(
            "temporary Worker operator credential still exists after deletion attempt; bootstrap is NOT complete"
                .to_owned(),
        );
    }
    if after.iter().any(|name| name == TEMP_OPERATOR_EXPIRY_SECRET) {
        return Err(
            "temporary Worker operator expiry marker still exists after deletion attempt; bootstrap is NOT complete"
                .to_owned(),
        );
    }
    Ok(())
}

fn select_existing_worker_account(
    cloudflare: &Cloudflare<'_>,
    worker_name: &str,
) -> Result<Account, String> {
    let accounts = cloudflare.accounts()?;
    if accounts.is_empty() {
        return Err("Cloudflare authorization can access no accounts".to_owned());
    }
    if let Ok(selected) = std::env::var("CLOUDFLARE_ACCOUNT_ID") {
        let account = accounts
            .into_iter()
            .find(|account| account.id == selected)
            .ok_or_else(|| {
                "CLOUDFLARE_ACCOUNT_ID is not accessible with this temporary credential".to_owned()
            })?;
        let scripts = cloudflare.scripts(&account.id)?;
        if scripts.iter().any(|script| script.name == worker_name) {
            return Ok(account);
        }
        return Err(format!(
            "CLOUDFLARE_ACCOUNT_ID does not contain the health-proven Herdr Worker '{worker_name}'; no mutation was attempted"
        ));
    }

    let mut matches = Vec::new();
    for account in accounts {
        let scripts = cloudflare.scripts(&account.id)?;
        if scripts.iter().any(|script| script.name == worker_name) {
            matches.push(account);
        }
    }
    choose_unique_worker_account(matches, worker_name)
}

fn select_legacy_custom_domain_worker(
    cloudflare: &Cloudflare<'_>,
    edge_origin: &str,
) -> Result<(Account, String), String> {
    let hostname = edge_origin_host(edge_origin)?;
    let accounts = cloudflare.accounts()?;
    if accounts.is_empty() {
        return Err("Cloudflare authorization can access no accounts".to_owned());
    }
    let selected = std::env::var("CLOUDFLARE_ACCOUNT_ID").ok();
    if let Some(selected) = selected.as_deref()
        && !accounts.iter().any(|account| account.id == selected)
    {
        return Err(
            "CLOUDFLARE_ACCOUNT_ID is not accessible with this temporary credential".to_owned(),
        );
    }
    let mut matches = Vec::new();
    for account in accounts {
        if selected.as_deref().is_some_and(|value| value != account.id) {
            continue;
        }
        let domains = cloudflare.worker_domains_for_hostname(&account.id, &hostname)?;
        if domains.len() > 1 {
            return Err(format!(
                "Cloudflare account {} has more than one exact custom-domain mapping for {hostname}; no mutation was attempted",
                account.id
            ));
        }
        let Some(domain) = domains.into_iter().next() else {
            continue;
        };
        let scripts = cloudflare.scripts(&account.id)?;
        if !scripts.iter().any(|script| script.name == domain.service) {
            return Err(format!(
                "Cloudflare custom domain {hostname} points to Worker '{}' but that script is absent from the same account; no mutation was attempted",
                domain.service
            ));
        }
        matches.push((account, domain.service));
    }
    choose_unique_legacy_custom_domain_match(matches, &hostname, selected.as_deref())
}

fn choose_unique_legacy_custom_domain_match(
    matches: Vec<(Account, String)>,
    hostname: &str,
    selected_account_id: Option<&str>,
) -> Result<(Account, String), String> {
    if let Some(selected) = selected_account_id
        && !matches.iter().any(|(account, _)| account.id == selected)
    {
        return Err(format!(
            "CLOUDFLARE_ACCOUNT_ID has no exact custom-domain mapping for {hostname}; no mutation was attempted"
        ));
    }
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("one custom-domain match")),
        0 => Err(format!(
            "no accessible Cloudflare account proves which Worker owns custom domain {hostname}; no mutation was attempted"
        )),
        count => Err(format!(
            "{count} accessible Cloudflare accounts claim custom domain {hostname}; set non-secret CLOUDFLARE_ACCOUNT_ID and rerun"
        )),
    }
}

fn choose_unique_worker_account(
    matches: Vec<Account>,
    worker_name: &str,
) -> Result<Account, String> {
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("one account")),
        0 => Err(format!(
            "no accessible Cloudflare account contains the health-proven Herdr Worker '{worker_name}'; no mutation was attempted"
        )),
        count => Err(format!(
            "{count} accessible Cloudflare accounts contain Worker '{worker_name}'; set non-secret CLOUDFLARE_ACCOUNT_ID and rerun"
        )),
    }
}

fn select_account_for_locale(
    cloudflare: &Cloudflare<'_>,
    language: Locale,
) -> Result<Account, String> {
    let accounts = cloudflare.accounts()?;
    if accounts.is_empty() {
        return Err("Cloudflare authorization can access no accounts".to_owned());
    }
    if let Ok(selected) = std::env::var("CLOUDFLARE_ACCOUNT_ID") {
        return accounts
            .into_iter()
            .find(|account| account.id == selected)
            .ok_or_else(|| {
                "CLOUDFLARE_ACCOUNT_ID is not accessible with this temporary credential".to_owned()
            });
    }
    if accounts.len() == 1 {
        return Ok(accounts[0].clone());
    }
    if !stdin_is_tty() {
        return Err("multiple Cloudflare accounts are accessible; set non-secret CLOUDFLARE_ACCOUNT_ID and rerun".to_owned());
    }
    eprintln!(
        "{}",
        language.text(
            "Choose Cloudflare account:",
            "选择 Cloudflare 账户：",
            "Cloudflare account を選択してください：",
        )
    );
    for (index, account) in accounts.iter().enumerate() {
        eprintln!(
            "  {}. {} ({})",
            index + 1,
            account.name,
            short_id(&account.id)
        );
    }
    let mut line = String::new();
    eprint!(
        "{}",
        language.text("Account number: ", "账户编号：", "Account 番号: ",)
    );
    io::stderr().flush().map_err(|error| error.to_string())?;
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    let index = line
        .trim()
        .parse::<usize>()
        .map_err(|_| "invalid Cloudflare account selection".to_owned())?;
    accounts
        .get(index.saturating_sub(1))
        .cloned()
        .ok_or_else(|| "invalid Cloudflare account selection".to_owned())
}

struct EdgeBundle {
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct EdgeReleaseDescriptor {
    name: String,
    size: usize,
    sha256: String,
    url: url::Url,
    identity: release_trust::ReleaseIdentity,
}

fn prepare_edge_bundle(source_commit: &str, runtime_version: &str) -> Result<EdgeBundle, String> {
    if let Some(path) = std::env::var_os("HERDR_MCP_EDGE_BUNDLE_PATH") {
        if crate::runtime_meta::runtime_channel() != "dev" {
            return Err("HERDR_MCP_EDGE_BUNDLE_PATH is allowed only in a DEV runtime".to_owned());
        }
        let path = PathBuf::from(path);
        let metadata = fs::metadata(&path)
            .map_err(|error| format!("cannot inspect DEV Edge bundle: {error}"))?;
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > EDGE_BUNDLE_MAX_BYTES as u64
        {
            return Err("DEV Edge bundle is missing, empty, or too large".to_owned());
        }
        return fs::read(&path)
            .map(|bytes| EdgeBundle { bytes })
            .map_err(|error| format!("cannot read DEV Edge bundle: {error}"));
    }

    let tag = format!("v{runtime_version}");
    let client = crate::link::proxy::apply_blocking_outbound_proxy(
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(format!("herdr-mcp-bootstrap/{runtime_version}")),
    )
    .build()
    .map_err(|error| format!("cannot create Edge release download client: {error}"))?;
    let manifest_bytes = read_runtime_release_manifest(&client, &tag)?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("release manifest is invalid JSON: {error}"))?;
    let descriptor = parse_edge_release_manifest(&manifest, source_commit, runtime_version)?;
    let bytes = read_http_bounded(
        client.get(descriptor.url.clone()),
        EDGE_BUNDLE_MAX_BYTES,
        "Edge bundle",
    )?;
    if bytes.len() != descriptor.size {
        return Err("Edge bundle size does not match the release manifest".to_owned());
    }
    let actual_sha256 = sha256_hex(&bytes);
    if actual_sha256 != descriptor.sha256 {
        return Err("Edge bundle sha256 does not match the release manifest".to_owned());
    }
    let attestation_url = release_trust::attestation_api_url(&descriptor.sha256)?;
    let attestation = read_http_bounded(
        client
            .get(attestation_url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28"),
        EDGE_ATTESTATION_MAX_BYTES,
        "Edge artifact attestation",
    )?;
    release_trust::verify_github_attestations(
        &attestation,
        &descriptor.name,
        &descriptor.sha256,
        &descriptor.identity,
    )?;
    Ok(EdgeBundle { bytes })
}

fn parse_edge_release_manifest(
    manifest: &Value,
    source_commit: &str,
    runtime_version: &str,
) -> Result<EdgeReleaseDescriptor, String> {
    if manifest.get("schema_version").and_then(Value::as_u64)
        != Some(release_trust::MANIFEST_SCHEMA_VERSION)
        || manifest.get("product").and_then(Value::as_str) != Some("herdr-mcp")
        || manifest.get("version").and_then(Value::as_str) != Some(runtime_version)
    {
        return Err("release manifest identity does not match this runtime".to_owned());
    }
    let tag = format!("v{runtime_version}");
    if manifest.get("tag").and_then(Value::as_str) != Some(tag.as_str()) {
        return Err("release manifest tag/version mismatch".to_owned());
    }
    let identity = release_trust::parse_manifest_identity(manifest, &tag)?;
    if identity.source_commit != source_commit {
        return Err("release manifest source commit does not match this runtime".to_owned());
    }
    require_current_release_contract(manifest)?;
    let edge = manifest
        .get("edge")
        .and_then(Value::as_object)
        .ok_or_else(|| "release manifest is missing the Edge artifact".to_owned())?;
    let expected_name = format!("herdr-edge-{runtime_version}.mjs");
    let name = edge
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| *value == expected_name)
        .ok_or_else(|| "release manifest Edge artifact name is invalid".to_owned())?
        .to_owned();
    let size = edge
        .get("size")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0 && *value <= EDGE_BUNDLE_MAX_BYTES as u64)
        .ok_or_else(|| "release manifest Edge artifact size is invalid".to_owned())?
        as usize;
    let sha256 = edge
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "release manifest Edge artifact sha256 is invalid".to_owned())?
        .to_ascii_lowercase();
    let url = edge
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "release manifest Edge artifact URL is missing".to_owned())?
        .parse::<url::Url>()
        .map_err(|_| "release manifest Edge artifact URL is invalid".to_owned())?;
    let expected_url = format!(
        "https://github.com/{}/releases/download/{tag}/{expected_name}",
        release_trust::RELEASE_REPOSITORY
    )
    .parse::<url::Url>()
    .map_err(|_| "cannot construct trusted Edge release URL".to_owned())?;
    if url != expected_url {
        return Err(
            "release manifest Edge artifact URL does not match the trusted release".to_owned(),
        );
    }
    Ok(EdgeReleaseDescriptor {
        name,
        size,
        sha256,
        url,
        identity,
    })
}

fn require_current_release_contract(manifest: &Value) -> Result<(), String> {
    let expected_contract = crate::contract::identity()?;
    let contract = manifest
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(|| "release manifest is missing contract identity".to_owned())?;
    if contract.get("epoch").and_then(Value::as_u64) != Some(u64::from(expected_contract.epoch))
        || contract.get("hash").and_then(Value::as_str) != Some(expected_contract.hash.as_str())
        || contract.get("tool_count").and_then(Value::as_u64)
            != Some(u64::from(expected_contract.tool_count))
    {
        return Err(
            "release manifest contract identity requires an explicit contract migration; ordinary Worker update refused"
                .to_owned(),
        );
    }
    Ok(())
}

fn read_http_bounded(
    request: reqwest::blocking::RequestBuilder,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let response = request
        .send()
        .map_err(|error| format!("{label} download failed: {error}"))?;
    read_http_response_bounded(response, max_bytes, label)
}

fn read_runtime_release_manifest(
    client: &reqwest::blocking::Client,
    tag: &str,
) -> Result<Vec<u8>, String> {
    for (index, name) in ["runtime-manifest.json", "release-manifest.json"]
        .into_iter()
        .enumerate()
    {
        let url = format!(
            "https://github.com/{}/releases/download/{tag}/{name}",
            release_trust::RELEASE_REPOSITORY
        );
        let response = client
            .get(&url)
            .send()
            .map_err(|error| format!("release manifest download failed: {error}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND && index == 0 {
            continue;
        }
        return read_http_response_bounded(response, EDGE_MANIFEST_MAX_BYTES, "release manifest");
    }
    Err("release has neither runtime-manifest.json nor release-manifest.json".to_owned())
}

fn read_http_response_bounded(
    mut response: reqwest::blocking::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        return Err(format!(
            "{label} download returned HTTP {}",
            response.status().as_u16()
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("{label} is too large"));
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("{label} is too large"));
    }
    Ok(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    format!("{:x}", digest.finalize())
}

fn worker_upload_metadata(
    worker_name: &str,
    edge_origin: &str,
    runtime_version: &str,
    include_migrations: bool,
) -> Result<Value, String> {
    if !valid_worker_name(worker_name) || !edge_origin.starts_with("https://") {
        return Err("invalid Worker identity for direct Edge upload".to_owned());
    }
    let mut metadata = json!({
        "main_module": EDGE_MAIN_MODULE,
        "compatibility_date": EDGE_COMPATIBILITY_DATE,
        "bindings": [
            { "type": "durable_object_namespace", "name": "WORKSTATION_DO", "class_name": "WorkstationDO" },
            { "type": "durable_object_namespace", "name": "OAUTH_STORE_DO", "class_name": "OAuthStoreDO" },
            { "type": "durable_object_namespace", "name": "DEVICE_REGISTRY_DO", "class_name": "DeviceRegistryDO" },
            { "type": "plain_text", "name": "EDGE_ENV", "text": "prod" },
            { "type": "plain_text", "name": "EDGE_PROJECT", "text": worker_name },
            { "type": "plain_text", "name": "EDGE_VERSION", "text": runtime_version },
            { "type": "plain_text", "name": "OAUTH_ISSUER", "text": edge_origin }
        ]
    });
    if include_migrations {
        metadata["migrations"] = json!({
            "new_tag": "v3",
            "steps": [
                { "new_sqlite_classes": ["WorkstationDO"] },
                { "new_sqlite_classes": ["OAuthStoreDO"] },
                { "new_sqlite_classes": ["DeviceRegistryDO"] }
            ]
        });
    }
    Ok(metadata)
}

fn worker_update_metadata(
    worker_name: &str,
    edge_origin: &str,
    legacy_oauth_issuer: Option<&str>,
    runtime_version: &str,
    current_settings: &Value,
    secret_names: &[String],
) -> Result<Value, String> {
    // The configured custom domain is always the canonical OAuth issuer. A
    // proven pre-1.0 workers.dev issuer is carried only as a compatibility
    // alias so existing Connector credentials can migrate without re-add.
    let mut metadata = worker_upload_metadata(worker_name, edge_origin, runtime_version, false)?;
    let Some(bindings) = current_settings.get("bindings") else {
        return Err(
            "Cloudflare Worker settings are missing bindings; refusing an in-place update"
                .to_owned(),
        );
    };
    let bindings = bindings.as_array().ok_or_else(|| {
        "Cloudflare Worker settings returned invalid bindings; refusing an in-place update"
            .to_owned()
    })?;
    let desired = metadata
        .get_mut("bindings")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "cannot construct Worker update bindings".to_owned())?;
    let mut inherited_names = BTreeSet::new();
    if let Some(legacy_issuer) = legacy_oauth_issuer {
        if !valid_legacy_workers_dev_issuer(legacy_issuer) {
            return Err(
                "proven legacy OAuth issuer is not a canonical HTTPS workers.dev origin; no mutation was attempted"
                    .to_owned(),
            );
        }
        desired.push(json!({
            "type": "plain_text",
            "name": "OAUTH_LEGACY_ISSUER",
            "text": legacy_issuer,
        }));
        inherited_names.insert("OAUTH_LEGACY_ISSUER".to_owned());
    }
    for binding in bindings {
        let binding_type = binding
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "Cloudflare Worker binding is missing its type".to_owned())?;
        let name = binding
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "Cloudflare Worker binding is missing its name".to_owned())?;
        match (binding_type, name) {
            (
                "durable_object_namespace",
                "WORKSTATION_DO" | "OAUTH_STORE_DO" | "DEVICE_REGISTRY_DO",
            )
            | ("plain_text", "EDGE_ENV" | "EDGE_PROJECT" | "EDGE_VERSION" | "OAUTH_ISSUER") => {}
            ("plain_text", "OAUTH_LEGACY_ISSUER") => {
                let text = binding
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| valid_legacy_workers_dev_issuer(value))
                    .ok_or_else(|| {
                        "Worker OAUTH_LEGACY_ISSUER is invalid; refusing an update that could preserve an unproven OAuth alias"
                            .to_owned()
                    })?;
                // The compatibility alias may exist only after the exact
                // Cloudflare account/script proof. Without that proof this
                // update must not preserve a stored alias.
                let Some(proven) = legacy_oauth_issuer else {
                    return Err(
                        "Worker OAUTH_LEGACY_ISSUER is present without a Cloudflare-proven workers.dev identity; no mutation was attempted"
                            .to_owned(),
                    );
                };
                if text != proven {
                    return Err(
                        "Worker OAUTH_LEGACY_ISSUER does not match the Cloudflare-proven workers.dev identity; no mutation was attempted"
                            .to_owned(),
                    );
                }
                if inherited_names.insert(name.to_owned()) {
                    desired.push(json!({
                        "type": "plain_text",
                        "name": "OAUTH_LEGACY_ISSUER",
                        "text": text,
                    }));
                }
            }
            // Pre-1.0 wrangler-template Workers authenticate their single
            // non-enrolled Link as this workstation id, and the 1.x Edge still
            // honours it for legacy-default routing/auth. It must survive the
            // update byte-for-byte or that computer can never reconnect.
            ("plain_text", "DEFAULT_WORKSTATION_ID") => {
                let text = binding
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| valid_legacy_default_workstation_id(value))
                    .ok_or_else(|| {
                        "Worker DEFAULT_WORKSTATION_ID is invalid; refusing an update that could drop it"
                            .to_owned()
                    })?;
                if !inherited_names.insert(name.to_owned()) {
                    return Err(
                        "Worker has more than one DEFAULT_WORKSTATION_ID; refusing in-place update"
                            .to_owned(),
                    );
                }
                desired.push(json!({
                    "type": "plain_text",
                    "name": "DEFAULT_WORKSTATION_ID",
                    "text": text,
                }));
            }
            ("plain_text", "LINK_UPSTREAM_ORIGIN") => {
                let text = binding
                    .get("text")
                    .and_then(Value::as_str)
                    .and_then(|value| {
                        crate::worker::validate_workers_dev_link_upstream_origin(value).ok()
                    })
                    .ok_or_else(|| {
                        "Worker LINK_UPSTREAM_ORIGIN is invalid; refusing an update that could preserve a non-workers.dev upstream"
                            .to_owned()
                    })?;
                if !inherited_names.insert(name.to_owned()) {
                    return Err(
                        "Worker has more than one LINK_UPSTREAM_ORIGIN; refusing in-place update"
                            .to_owned(),
                    );
                }
                desired.push(json!({
                    "type": "plain_text",
                    "name": "LINK_UPSTREAM_ORIGIN",
                    "text": text,
                }));
            }
            // Cloudflare's upload API can inherit an existing binding by name.
            // Use the strict inheritance query on the update call so a missing
            // prior secret is a hard failure rather than a silently dropped
            // binding. Secret values never enter this process.
            ("secret_text", _) => {
                if inherited_names.insert(name.to_owned()) {
                    desired.push(json!({
                        "type": "inherit",
                        "name": name,
                    }));
                }
            }
            ("r2_bucket", "ARTIFACT_BUCKET") => {
                binding
                    .get("bucket_name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        "ARTIFACT_BUCKET binding has no bucket_name; refusing to drop it".to_owned()
                    })?;
                desired.push(json!({
                    "type": "inherit",
                    "name": "ARTIFACT_BUCKET",
                }));
                inherited_names.insert("ARTIFACT_BUCKET".to_owned());
            }
            _ => {
                return Err(format!(
                    "Worker binding {name} ({binding_type}) is not managed by the release updater; refusing an update that could drop custom configuration"
                ));
            }
        }
    }
    // The settings endpoint is authoritative for non-secret bindings, while
    // the dedicated secret inventory is authoritative for secret binding
    // names. Include both sources so a Cloudflare response that redacts or
    // omits `secret_text` settings cannot silently drop a secret on upload.
    for name in secret_names {
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return Err(
                "Cloudflare Worker secret inventory returned an invalid binding name; refusing in-place update"
                    .to_owned(),
            );
        }
        if inherited_names.insert(name.clone()) {
            desired.push(json!({
                "type": "inherit",
                "name": name,
            }));
        }
    }
    if let Some(flags) = current_settings.get("compatibility_flags") {
        let flags = flags.as_array().ok_or_else(|| {
            "Cloudflare Worker compatibility_flags are invalid; refusing in-place update".to_owned()
        })?;
        if !flags.is_empty() {
            if !flags.iter().all(|flag| flag.as_str().is_some()) {
                return Err(
                    "Cloudflare Worker compatibility_flags contain invalid values; refusing in-place update"
                        .to_owned(),
                );
            }
            metadata["compatibility_flags"] = Value::Array(flags.clone());
        }
    }
    Ok(metadata)
}

/// What the live Cloudflare settings of a pre-1.0 Worker must additionally
/// prove before an in-place update. `Default` means an ordinary 1.x Worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LegacyWorkerExpectation<'a> {
    /// Health identified the Worker through the generic template project.
    generic_project: bool,
    /// This computer already holds an enrolled `dev_*` device id in the fleet.
    enrolled_fleet_member: bool,
    /// This computer has no enrolled device id; its production Link must be
    /// exactly this Worker's `DEFAULT_WORKSTATION_ID`.
    default_workstation_id: Option<&'a str>,
    /// A pre-1.0 custom-domain deployment may intentionally keep its canonical
    /// workers.dev OAuth issuer. This value is accepted only after the updater
    /// proves the account subdomain and script name through Cloudflare.
    oauth_issuer: Option<&'a str>,
}

/// Same acceptance rule the Edge applies to `DEFAULT_WORKSTATION_ID`.
fn valid_legacy_default_workstation_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn legacy_default_workstation_binding(bindings: &[Value]) -> Result<Option<String>, String> {
    let matches = bindings
        .iter()
        .filter(|binding| {
            binding.get("type").and_then(Value::as_str) == Some("plain_text")
                && binding.get("name").and_then(Value::as_str) == Some("DEFAULT_WORKSTATION_ID")
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [binding] => {
            let text = binding
                .get("text")
                .and_then(Value::as_str)
                .filter(|value| valid_legacy_default_workstation_id(value))
                .ok_or_else(|| {
                    "Cloudflare Worker DEFAULT_WORKSTATION_ID is invalid; no mutation was attempted"
                        .to_owned()
                })?;
            Ok(Some(text.to_owned()))
        }
        _ => Err(
            "Cloudflare Worker has more than one DEFAULT_WORKSTATION_ID; no mutation was attempted"
                .to_owned(),
        ),
    }
}

fn optional_plain_text_binding_value<'a>(
    bindings: &'a [Value],
    name: &str,
) -> Result<Option<&'a str>, String> {
    let matches = bindings
        .iter()
        .filter(|binding| {
            binding.get("type").and_then(Value::as_str) == Some("plain_text")
                && binding.get("name").and_then(Value::as_str) == Some(name)
        })
        .collect::<Vec<_>>();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches[0].get("text").and_then(Value::as_str)),
        _ => Err(format!(
            "Cloudflare Worker setting {name} has more than one plain_text binding; no mutation was attempted"
        )),
    }
}

fn valid_workers_subdomain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn canonical_workers_dev_origin(
    worker_name: &str,
    account_subdomain: &str,
) -> Result<String, String> {
    if !valid_worker_name(worker_name) || !valid_workers_subdomain(account_subdomain) {
        return Err(
            "Cloudflare Worker/account subdomain identity is invalid; no mutation was attempted"
                .to_owned(),
        );
    }
    Ok(format!(
        "https://{worker_name}.{account_subdomain}.workers.dev"
    ))
}

fn valid_legacy_workers_dev_issuer(value: &str) -> bool {
    let Some(host) = value.strip_prefix("https://") else {
        return false;
    };
    !host.is_empty()
        && host.ends_with(".workers.dev")
        && !host
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'?' | b'#' | b'@' | b':'))
}

/// Prove a legacy workers.dev OAuth issuer for a pre-1.0 custom-domain Worker.
/// The configured custom domain is always the canonical issuer; a workers.dev
/// identity is accepted only when Cloudflare proves the exact script name and
/// account subdomain, and is then carried as a bounded migration alias.
fn legacy_custom_domain_oauth_issuer(
    cloudflare: &Cloudflare<'_>,
    account_id: &str,
    worker_name: &str,
    edge_origin: &str,
    settings: &Value,
) -> Result<Option<String>, String> {
    let bindings = settings
        .get("bindings")
        .and_then(Value::as_array)
        .ok_or_else(|| "Cloudflare Worker settings are missing bindings".to_owned())?;
    let issuer = optional_plain_text_binding_value(bindings, "OAUTH_ISSUER")?.ok_or_else(|| {
        "Cloudflare Worker setting OAUTH_ISSUER does not have exactly one plain_text binding; no mutation was attempted"
            .to_owned()
    })?;
    let stored_legacy = optional_plain_text_binding_value(bindings, "OAUTH_LEGACY_ISSUER")?;
    let candidate = if issuer == edge_origin {
        let Some(stored_legacy) = stored_legacy else {
            return Ok(None);
        };
        stored_legacy
    } else {
        issuer
    };
    let subdomain = cloudflare.workers_subdomain(account_id)?.ok_or_else(|| {
        "Cloudflare account has no workers.dev subdomain to prove the legacy OAuth issuer; no mutation was attempted"
            .to_owned()
    })?;
    let expected = canonical_workers_dev_origin(worker_name, &subdomain)?;
    if candidate != expected || stored_legacy.is_some_and(|value| value != expected) {
        return Err(
            "Cloudflare Worker legacy OAuth issuer is not this account/script's canonical workers.dev origin; no mutation was attempted"
                .to_owned(),
        );
    }
    Ok(Some(expected))
}

fn validate_existing_worker_settings(
    settings: &Value,
    worker_name: &str,
    edge_origin: &str,
    edge_version: &str,
    legacy: &LegacyWorkerExpectation<'_>,
) -> Result<(), String> {
    let bindings = settings
        .get("bindings")
        .and_then(Value::as_array)
        .ok_or_else(|| "Cloudflare Worker settings are missing bindings".to_owned())?;

    let require_plain = |name: &str, expected: &str| -> Result<(), String> {
        let matches = bindings
            .iter()
            .filter(|binding| {
                binding.get("type").and_then(Value::as_str) == Some("plain_text")
                    && binding.get("name").and_then(Value::as_str) == Some(name)
            })
            .collect::<Vec<_>>();
        if matches.len() != 1 || matches[0].get("text").and_then(Value::as_str) != Some(expected) {
            return Err(format!(
                "Cloudflare Worker setting {name} does not match the health/config identity; no mutation was attempted"
            ));
        }
        Ok(())
    };
    require_plain("EDGE_ENV", "prod")?;
    let expected_project = if legacy.generic_project {
        LEGACY_GENERIC_WORKER_SERVICE
    } else {
        worker_name
    };
    require_plain("EDGE_PROJECT", expected_project)?;
    require_plain("EDGE_VERSION", edge_version)?;
    let oauth_issuer = optional_plain_text_binding_value(bindings, "OAUTH_ISSUER")?.ok_or_else(|| {
        "Cloudflare Worker setting OAUTH_ISSUER does not have exactly one plain_text binding; no mutation was attempted"
            .to_owned()
    })?;
    if oauth_issuer != edge_origin && legacy.oauth_issuer != Some(oauth_issuer) {
        return Err(
            "Cloudflare Worker setting OAUTH_ISSUER does not match the health/config identity or the proven legacy workers.dev issuer; no mutation was attempted"
                .to_owned(),
        );
    }
    let default_workstation = legacy_default_workstation_binding(bindings)?;
    if default_workstation.is_some()
        && !legacy.generic_project
        && !legacy.enrolled_fleet_member
        && legacy.default_workstation_id.is_none()
    {
        return Err(
            "Cloudflare Worker has legacy DEFAULT_WORKSTATION_ID without legacy ownership proof; no mutation was attempted"
                .to_owned(),
        );
    }
    if let Some(expected) = legacy.default_workstation_id
        && default_workstation.as_deref() != Some(expected)
    {
        return Err(
            "this computer has no enrolled device id and its production Link is not this Worker's legacy default workstation; no mutation was attempted"
                .to_owned(),
        );
    }

    for (name, class_name) in [
        ("WORKSTATION_DO", "WorkstationDO"),
        ("OAUTH_STORE_DO", "OAuthStoreDO"),
        ("DEVICE_REGISTRY_DO", "DeviceRegistryDO"),
    ] {
        let matches = bindings
            .iter()
            .filter(|binding| {
                binding.get("type").and_then(Value::as_str) == Some("durable_object_namespace")
                    && binding.get("name").and_then(Value::as_str) == Some(name)
            })
            .collect::<Vec<_>>();
        if matches.len() != 1
            || matches[0].get("class_name").and_then(Value::as_str) != Some(class_name)
        {
            return Err(format!(
                "Cloudflare Worker binding {name} does not match Herdr ownership; no mutation was attempted"
            ));
        }
    }
    Ok(())
}

fn create_and_consume_first_pairing(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
    operator: &SecretBytes,
    name: Option<&str>,
) -> Result<crate::worker::EnrolledCredential, String> {
    let mut body = json!({ "ttl_seconds": 600, "require_empty_fleet": true });
    if let Some(name) = name {
        body["name"] = Value::String(name.to_owned());
    }
    let authorization = operator.expose()?;
    let delays = [
        Duration::ZERO,
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
        Duration::from_secs(16),
    ];
    let attempts = delays.len();
    let mut ready_pairing = None;
    for (attempt, delay) in delays.into_iter().enumerate() {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let response = edge_http
            .client
            .post(format!("{edge_origin}/devices/pairings"))
            .bearer_auth(authorization)
            .json(&body)
            .send()
            .map_err(|error| {
                sanitize_error(&format!("cannot create first pairing: {error}"), operator)
            })?;
        let status = response.status();
        let pairing: Value = response
            .json()
            .map_err(|_| format!("first pairing returned non-JSON HTTP {}", status.as_u16()))?;
        if status.is_success() && pairing.get("ok").and_then(Value::as_bool) == Some(true) {
            ready_pairing = Some(pairing);
            break;
        }
        let code = pairing
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("pairing_create_failed");
        if first_pairing_create_is_retryable(status, &pairing) && attempt + 1 < attempts {
            continue;
        }
        return Err(format!("first pairing refused: {code}"));
    }
    let pairing = ready_pairing.ok_or_else(|| "first pairing did not become ready".to_owned())?;
    let pairing_id = required_string(&pairing, "pairing_id")?;
    let code = required_string(&pairing, "code")?;
    let mut consume = json!({ "pairing_id": pairing_id, "code": code });
    if let Some(name) = name {
        consume["name"] = Value::String(name.to_owned());
    }
    let response = edge_http
        .client
        .post(format!("{edge_origin}/devices/pairings/consume"))
        .json(&consume)
        .send()
        .map_err(|error| format!("first pairing consume delivery is ambiguous; rerun bootstrap to read back fleet state before any further mutation: {error}"))?;
    let status = response.status();
    let payload: Value = response.json().map_err(|_| {
        format!(
            "first pairing consume returned non-JSON HTTP {}",
            status.as_u16()
        )
    })?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("pairing_consume_failed");
        return Err(format!("first pairing consume failed: {code}"));
    }
    Ok(crate::worker::EnrolledCredential {
        device_id: required_string(&payload, "device_id")?,
        workstation_id: required_string(&payload, "workstation_id")?,
        auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(required_string(
            &payload,
            "device_secret",
        )?),
        recovered_existing: false,
        credential_persisted: false,
        pairing_transport: None,
        link_upstream_origin: crate::worker::parse_optional_link_upstream_origin(&payload)?,
    })
}

fn first_pairing_create_is_retryable(status: reqwest::StatusCode, payload: &Value) -> bool {
    // 401/403 are safe to retry on this endpoint: Edge authentication is
    // evaluated before any pairing mutation, so a rejected request cannot
    // have created state. They occur while a freshly uploaded operator
    // secret is still rolling out across Worker deployments — the same race
    // the read-only registry probe already retries.
    if matches!(status.as_u16(), 401 | 403) {
        return true;
    }
    status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        && payload.get("code").and_then(Value::as_str) == Some("pairing_unavailable")
}

fn edge_devices_with_operator(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
    operator: &SecretBytes,
) -> Result<Vec<Value>, String> {
    let delays = [
        Duration::ZERO,
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
    ];
    let authorization = operator.expose()?;
    let mut last_retryable_error = None;
    let attempts = delays.len();
    for (attempt, delay) in delays.into_iter().enumerate() {
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let response = match edge_http
            .client
            .get(format!("{edge_origin}/devices"))
            .bearer_auth(authorization)
            .send()
        {
            Ok(response) => response,
            Err(error) => {
                last_retryable_error = Some(sanitize_error(
                    &format!("cannot inspect first-fleet registry: {error}"),
                    operator,
                ));
                if attempt + 1 < attempts {
                    continue;
                }
                break;
            }
        };
        let status = response.status();
        let payload: Value = match response.json() {
            Ok(payload) => payload,
            Err(_) if operator_registry_status_is_retryable(status) => {
                last_retryable_error = Some(format!(
                    "temporary operator is not ready yet (HTTP {})",
                    status.as_u16()
                ));
                if attempt + 1 < attempts {
                    continue;
                }
                break;
            }
            Err(_) => {
                return Err(format!(
                    "device inventory returned non-JSON HTTP {}",
                    status.as_u16()
                ));
            }
        };
        if status.is_success() && payload.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(payload
                .get("devices")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default());
        }
        if operator_registry_status_is_retryable(status) {
            last_retryable_error = Some(format!(
                "temporary operator is not ready yet (HTTP {})",
                status.as_u16()
            ));
            if attempt + 1 < attempts {
                continue;
            }
            break;
        }
        return Err(format!(
            "temporary operator could not read the Worker device registry (HTTP {})",
            status.as_u16()
        ));
    }
    Err(last_retryable_error.unwrap_or_else(|| {
        "temporary operator could not read the Worker device registry".to_owned()
    }))
}

fn operator_registry_status_is_retryable(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403) || status.is_server_error()
}

fn verify_device_fleet_admin(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
    enrolled: &crate::worker::EnrolledCredential,
) -> Result<(), String> {
    let response = crate::device_auth::send_blocking_device_request(
        &edge_http.client,
        edge_http.client.get(format!("{edge_origin}/devices")),
        &enrolled.auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&enrolled.workstation_id),
            json_content_type: false,
        },
        crate::device_auth::DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
    )
    .map_err(|error| {
        "canonical device credential could not be verified as fleet-admin".to_owned()
            + &format!(": {error}")
    })?;
    let status = response.status;
    let payload: Value = response.json().map_err(|_| {
        format!(
            "canonical device verification returned non-JSON HTTP {}",
            status.as_u16()
        )
    })?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(
            "canonical device credential does not independently authenticate as fleet-admin"
                .to_owned(),
        );
    }
    verify_active_device_row(&payload, &enrolled.device_id)?;
    Ok(())
}

fn verify_active_device_row(payload: &Value, expected: &str) -> Result<(), String> {
    let devices = payload
        .get("devices")
        .and_then(Value::as_array)
        .ok_or_else(|| "authenticated device registry is missing".to_owned())?;
    let mut matching = devices
        .iter()
        .filter(|row| row.get("device_id").and_then(Value::as_str) == Some(expected));
    let active = matching
        .next()
        .is_some_and(|row| row.get("authorization").and_then(Value::as_str) == Some("active"));
    if !active || matching.next().is_some() {
        return Err(
            "authenticated registry does not contain exactly one active canonical device"
                .to_owned(),
        );
    }
    Ok(())
}

fn verify_current_device_inventory(
    paths: &RuntimePaths,
    expected: Option<&str>,
    _edge_http: &EdgeHttpClient,
) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    let payload = crate::worker::extension_fleet_snapshot_with_client(paths, &_edge_http.client)?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("authenticated device inventory is unavailable after bootstrap".to_owned());
    }
    let local = payload.pointer("/local/device_id").and_then(Value::as_str);
    if expected.is_some() && local != expected {
        return Err(
            "authenticated device inventory does not match the bootstrap canonical device"
                .to_owned(),
        );
    }
    Ok(())
}

fn verify_health(
    edge_origin: &str,
    worker_name: &str,
    expected_version: Option<&str>,
) -> Result<EdgeHttpClient, String> {
    let direct = EdgeHttpClient::direct()?;
    match probe_health(&direct, edge_origin, worker_name, expected_version) {
        Ok(()) => Ok(direct),
        Err(error) if !error.may_retry_via_proxy() => Err(error.into_message()),
        Err(error) => {
            let direct_error = error.into_message();
            let mut last_transport_error = direct_error;

            if let Some(proxy) = crate::link::proxy::resolve_link_proxy() {
                let proxied = EdgeHttpClient::via_proxy(&proxy)?;
                match probe_health(&proxied, edge_origin, worker_name, expected_version) {
                    Ok(()) => return Ok(proxied),
                    Err(error) if !error.may_retry_via_proxy() => {
                        return Err(error.into_message());
                    }
                    Err(error) => last_transport_error = error.into_message(),
                }
            }

            match trusted_dns_direct_client(edge_origin) {
                Ok(Some(resolved)) => {
                    match probe_health(&resolved, edge_origin, worker_name, expected_version) {
                        Ok(()) => {
                            report_workers_dev_repair_available(edge_origin);
                            return Ok(resolved);
                        }
                        Err(error) if !error.may_retry_via_proxy() => {
                            return Err(error.into_message());
                        }
                        Err(error) => last_transport_error = error.into_message(),
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    last_transport_error = format!(
                        "{last_transport_error}; direct trusted DNS fallback unavailable: {error}"
                    );
                }
            }

            if let Some(socks) = crate::link::proxy::resolve_link_socks_proxy() {
                let proxied = EdgeHttpClient::via_proxy(&socks)?;
                let host = edge_origin_host(edge_origin)?;
                if host.ends_with(".workers.dev") {
                    let ips = resolve_trusted_worker_ips(&proxied, &host).map_err(|error| {
                        format!("{last_transport_error}; trusted DNS fallback unavailable: {error}")
                    })?;
                    let resolved = EdgeHttpClient::via_socks_resolved(&socks, &host, &ips)?;
                    probe_health(&resolved, edge_origin, worker_name, expected_version)
                        .map_err(EdgeHealthProbeError::into_message)?;
                    return Ok(resolved);
                }
            }

            Err(last_transport_error)
        }
    }
}

enum EdgeOriginSelectionError<E> {
    Probe(E),
    Build(String),
    InvalidOrigin(String),
    Exhausted(String),
}

fn select_edge_origin_client<E, P, R, M>(
    edge_origin: &str,
    profile: &EdgeClientProfile<'_>,
    probe: P,
    may_retry: R,
    into_message: M,
) -> Result<reqwest::blocking::Client, EdgeOriginSelectionError<E>>
where
    P: Fn(&reqwest::blocking::Client, &str) -> Result<(), E>,
    R: Fn(&E) -> bool,
    M: Fn(E) -> String,
{
    let direct =
        build_edge_reqwest_client(None, None, profile).map_err(EdgeOriginSelectionError::Build)?;
    match probe(&direct, edge_origin) {
        Ok(()) => Ok(direct),
        Err(error) if !may_retry(&error) => Err(EdgeOriginSelectionError::Probe(error)),
        Err(error) => {
            let mut last_transport_error = into_message(error);

            let proxy_url = {
                #[cfg(test)]
                {
                    profile.test_proxy_url.map(str::to_owned).or_else(|| {
                        profile
                            .allow_system_fallbacks
                            .then(crate::link::proxy::resolve_link_proxy)
                            .flatten()
                            .map(|proxy| proxy.url)
                    })
                }
                #[cfg(not(test))]
                {
                    profile
                        .allow_system_fallbacks
                        .then(crate::link::proxy::resolve_link_proxy)
                        .flatten()
                        .map(|proxy| proxy.url)
                }
            };

            if let Some(proxy_url) = proxy_url {
                let proxied = build_edge_reqwest_client(Some(proxy_url.as_str()), None, profile)
                    .map_err(EdgeOriginSelectionError::Build)?;
                match probe(&proxied, edge_origin) {
                    Ok(()) => return Ok(proxied),
                    Err(error) if !may_retry(&error) => {
                        return Err(EdgeOriginSelectionError::Probe(error));
                    }
                    Err(error) => last_transport_error = into_message(error),
                }
            }

            if !profile.allow_system_fallbacks {
                return Err(EdgeOriginSelectionError::Exhausted(last_transport_error));
            }

            match trusted_dns_direct_ips(edge_origin) {
                Ok(Some((host, ips))) => {
                    let resolved = build_edge_reqwest_client(
                        None,
                        Some((host.as_str(), ips.as_slice())),
                        profile,
                    )
                    .map_err(EdgeOriginSelectionError::Build)?;
                    match probe(&resolved, edge_origin) {
                        Ok(()) => {
                            report_workers_dev_repair_available(edge_origin);
                            return Ok(resolved);
                        }
                        Err(error) if !may_retry(&error) => {
                            return Err(EdgeOriginSelectionError::Probe(error));
                        }
                        Err(error) => last_transport_error = into_message(error),
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    last_transport_error = format!(
                        "{last_transport_error}; direct trusted DNS fallback unavailable: {error}"
                    );
                }
            }

            if let Some(socks) = crate::link::proxy::resolve_link_socks_proxy() {
                let host = edge_origin_host(edge_origin)
                    .map_err(EdgeOriginSelectionError::InvalidOrigin)?;
                if host.ends_with(".workers.dev") {
                    let proxied = EdgeHttpClient::via_proxy(&socks)
                        .map_err(EdgeOriginSelectionError::Build)?;
                    match resolve_trusted_worker_ips(&proxied, &host) {
                        Ok(ips) => {
                            let proxy_url = local_dns_socks_proxy_url(&socks)
                                .map_err(EdgeOriginSelectionError::Build)?;
                            let resolved = build_edge_reqwest_client(
                                Some(&proxy_url),
                                Some((host.as_str(), ips.as_slice())),
                                profile,
                            )
                            .map_err(EdgeOriginSelectionError::Build)?;
                            match probe(&resolved, edge_origin) {
                                Ok(()) => return Ok(resolved),
                                Err(error) if !may_retry(&error) => {
                                    return Err(EdgeOriginSelectionError::Probe(error));
                                }
                                Err(error) => last_transport_error = into_message(error),
                            }
                        }
                        Err(error) => {
                            last_transport_error = format!(
                                "{last_transport_error}; trusted DNS fallback unavailable: {error}"
                            );
                        }
                    }
                }
            }

            Err(EdgeOriginSelectionError::Exhausted(last_transport_error))
        }
    }
}

pub(crate) fn client_for_edge_origin_for_pairing(
    edge_origin: &str,
    options: &PairingClientOptions,
) -> Result<reqwest::blocking::Client, EdgePreflightError> {
    let profile = EdgeClientProfile::pairing(options);
    select_edge_origin_client(
        edge_origin,
        &profile,
        probe_edge_transport_for_pairing,
        |error| error.kind == EdgePreflightFailureKind::UnreachableBeforeSend,
        |error| error.message,
    )
    .map_err(|error| match error {
        EdgeOriginSelectionError::Probe(err) => err,
        EdgeOriginSelectionError::Build(message) => EdgePreflightError {
            kind: EdgePreflightFailureKind::OtherTransport,
            message,
        },
        EdgeOriginSelectionError::InvalidOrigin(message) => EdgePreflightError {
            kind: EdgePreflightFailureKind::HttpOrValidation,
            message,
        },
        EdgeOriginSelectionError::Exhausted(message) => EdgePreflightError {
            kind: EdgePreflightFailureKind::UnreachableBeforeSend,
            message,
        },
    })
}

fn probe_edge_transport_for_pairing(
    client: &reqwest::blocking::Client,
    edge_origin: &str,
) -> Result<(), EdgePreflightError> {
    let response = client
        .get(format!("{edge_origin}/health"))
        .send()
        .map_err(|error| EdgePreflightError {
            kind: classify_reqwest_error(&error),
            message: format!("Worker HTTP preflight failed: {error}"),
        })?;
    if !response.status().is_success() {
        return Err(EdgePreflightError {
            kind: EdgePreflightFailureKind::HttpOrValidation,
            message: format!(
                "Worker HTTP preflight returned HTTP {}",
                response.status().as_u16()
            ),
        });
    }
    let payload: Value = response.json().map_err(|_| EdgePreflightError {
        kind: EdgePreflightFailureKind::HttpOrValidation,
        message: "Worker HTTP preflight returned non-JSON".to_owned(),
    })?;
    validate_edge_transport_payload(&payload, edge_origin).map_err(|message| EdgePreflightError {
        kind: EdgePreflightFailureKind::HttpOrValidation,
        message,
    })
}

fn trusted_dns_direct_ips(edge_origin: &str) -> Result<Option<(String, Vec<IpAddr>)>, String> {
    let host = edge_origin_host(edge_origin)?;
    if !host.ends_with(".workers.dev") {
        return Ok(None);
    }

    // Prefer ordinary HTTPS to trusted DoH hostnames. This handles selective workers.dev
    // poisoning without depending on a Herdr relay or a configured local proxy.
    let named_result =
        EdgeHttpClient::direct().and_then(|dns| resolve_trusted_worker_ips(&dns, &host));
    if let Ok(ips) = named_result.as_ref() {
        return Ok(Some((host, ips.clone())));
    }

    // If local DNS is unavailable more broadly, pin the DoH resolver itself to its public
    // anycast addresses while preserving TLS SNI and hostname validation.
    let pinned_result = resolve_pinned_trusted_worker_ips(&host);
    if let Ok(ips) = pinned_result.as_ref() {
        return Ok(Some((host, ips.clone())));
    }

    // A detected local proxy remains an optional final resolver path.
    if let Some(proxy) = crate::link::proxy::resolve_link_proxy() {
        let proxied = EdgeHttpClient::via_proxy(&proxy)?;
        if let Ok(ips) = resolve_trusted_worker_ips(&proxied, &host) {
            return Ok(Some((host, ips)));
        }
    }

    Err(format!(
        "trusted DNS fallback unavailable: hostname DoH failed: {}; pinned DoH failed: {}",
        named_result.unwrap_err(),
        pinned_result.unwrap_err()
    ))
}

pub(crate) fn client_for_edge_origin(
    edge_origin: &str,
) -> Result<reqwest::blocking::Client, String> {
    client_for_edge_origin_with_profile(edge_origin, &EdgeClientProfile::standard())
}

#[cfg(test)]
pub(crate) fn client_for_edge_origin_for_test(
    edge_origin: &str,
    options: &PairingClientOptions,
) -> Result<reqwest::blocking::Client, String> {
    let profile = EdgeClientProfile::standard_with_test_overrides(options);
    client_for_edge_origin_with_profile(edge_origin, &profile)
}

fn client_for_edge_origin_with_profile(
    edge_origin: &str,
    profile: &EdgeClientProfile<'_>,
) -> Result<reqwest::blocking::Client, String> {
    select_edge_origin_client(
        edge_origin,
        profile,
        probe_edge_transport_client,
        EdgeHealthProbeError::may_retry_via_proxy,
        EdgeHealthProbeError::into_message,
    )
    .map_err(|error| match error {
        EdgeOriginSelectionError::Probe(err) => err.into_message(),
        EdgeOriginSelectionError::Build(msg)
        | EdgeOriginSelectionError::InvalidOrigin(msg)
        | EdgeOriginSelectionError::Exhausted(msg) => msg,
    })
}

fn probe_edge_transport(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
) -> Result<(), EdgeHealthProbeError> {
    probe_edge_transport_client(&edge_http.client, edge_origin)
}

fn probe_edge_transport_client(
    client: &reqwest::blocking::Client,
    edge_origin: &str,
) -> Result<(), EdgeHealthProbeError> {
    let response = client
        .get(format!("{edge_origin}/health"))
        .send()
        .map_err(|error| {
            EdgeHealthProbeError::Transport(format!("Worker HTTP preflight failed: {error}"))
        })?;
    if !response.status().is_success() {
        return Err(edge_health_http_error(
            "Worker HTTP preflight",
            response.status(),
        ));
    }
    let payload: Value = response.json().map_err(|_| {
        EdgeHealthProbeError::Validation("Worker HTTP preflight returned non-JSON".to_owned())
    })?;
    validate_edge_transport_payload(&payload, edge_origin).map_err(EdgeHealthProbeError::Validation)
}

/// `EDGE_PROJECT` of the 0.4.x wrangler user template
/// (`edge/cloudflare/wrangler.user.example.toml`). Those Workers were renamed
/// per machine at deploy time but kept this generic project value, so their
/// `/health` reports `service: "herdr-edge"` instead of the script name.
const LEGACY_GENERIC_WORKER_SERVICE: &str = "herdr-edge";

/// The Cloudflare script a health payload identifies, and whether that
/// identification relied on the legacy generic template project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerServiceIdentity {
    script_name: String,
    legacy_generic_project: bool,
    legacy_custom_domain: bool,
}

fn resolve_worker_service_identity(
    payload: &Value,
    edge_origin: &str,
) -> Result<WorkerServiceIdentity, String> {
    let service = payload
        .get("service")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Worker HTTP preflight returned no service identity".to_owned())?;
    let expected = expected_worker_service_from_origin(edge_origin)?;
    if service == LEGACY_GENERIC_WORKER_SERVICE {
        if let Some(script_name) = expected {
            let legacy_generic_project = script_name != LEGACY_GENERIC_WORKER_SERVICE;
            return Ok(WorkerServiceIdentity {
                script_name,
                legacy_generic_project,
                legacy_custom_domain: false,
            });
        }
        // A custom domain does not encode the script name. The frozen legacy
        // Herdr contract is enough for a read-only management probe, but never
        // enough for mutation. `worker update` must later prove the exact
        // hostname -> service mapping through Cloudflare before opening its
        // mutation gate.
        return Ok(WorkerServiceIdentity {
            script_name: service.to_owned(),
            legacy_generic_project: true,
            legacy_custom_domain: true,
        });
    }
    match expected {
        Some(expected) if service != expected => {
            Err("Worker HTTP preflight service identity does not match Worker origin".to_owned())
        }
        Some(expected) => Ok(WorkerServiceIdentity {
            script_name: expected,
            legacy_generic_project: false,
            legacy_custom_domain: false,
        }),
        None if !valid_worker_name(service) || !service.starts_with("herdr-edge-") => {
            Err("Worker HTTP preflight service identity is not a Herdr Worker".to_owned())
        }
        None => Ok(WorkerServiceIdentity {
            script_name: service.to_owned(),
            legacy_generic_project: false,
            legacy_custom_domain: false,
        }),
    }
}

fn validate_edge_transport_payload(payload: &Value, edge_origin: &str) -> Result<(), String> {
    resolve_worker_service_identity(payload, edge_origin)?;
    let contract = crate::link::edge_contract::parse_edge_health_contract(&payload.to_string())
        .map_err(|error| format!("Worker health runtime contract is invalid: {error}"))?;
    if !crate::link::daemon::is_runtime_rollback_compatible(
        contract.contract_epoch,
        &contract.contract_hash,
    ) {
        return Err(crate::link::edge_contract::refuse_edge_for_rust_link(&contract).to_string());
    }
    Ok(())
}

fn expected_worker_service_from_origin(edge_origin: &str) -> Result<Option<String>, String> {
    let host = edge_origin_host(edge_origin)?;
    let Some(prefix) = host.strip_suffix(".workers.dev") else {
        return Ok(None);
    };
    let (worker, account_subdomain) = prefix
        .split_once('.')
        .ok_or_else(|| "workers.dev Edge origin is missing its account subdomain".to_owned())?;
    if !valid_worker_name(worker) || account_subdomain.is_empty() {
        return Err("workers.dev Edge origin has an invalid Worker identity".to_owned());
    }
    Ok(Some(worker.to_owned()))
}

fn trusted_dns_direct_client(edge_origin: &str) -> Result<Option<EdgeHttpClient>, String> {
    match trusted_dns_direct_ips(edge_origin)? {
        Some((host, ips)) => EdgeHttpClient::direct_resolved(&host, &ips).map(Some),
        None => Ok(None),
    }
}

fn cloudflare_doh_bootstrap_ips() -> [IpAddr; 2] {
    [
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(1, 0, 0, 1)),
    ]
}

fn google_doh_bootstrap_ips() -> [IpAddr; 2] {
    [
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4)),
    ]
}

fn resolve_pinned_trusted_worker_ips(host: &str) -> Result<Vec<IpAddr>, String> {
    let cloudflare = EdgeHttpClient::cloudflare_dns()
        .and_then(|dns| resolve_worker_ips_with_doh(&dns, CLOUDFLARE_DOH_HOST, "/dns-query", host));
    if let Ok(ips) = cloudflare.as_ref() {
        return Ok(ips.clone());
    }
    let google = EdgeHttpClient::google_dns()
        .and_then(|dns| resolve_worker_ips_with_doh(&dns, GOOGLE_DOH_HOST, "/resolve", host));
    if let Ok(ips) = google.as_ref() {
        return Ok(ips.clone());
    }
    Err(format!(
        "Cloudflare DNS failed: {}; Google DNS failed: {}",
        cloudflare.unwrap_err(),
        google.unwrap_err()
    ))
}

fn edge_origin_host(edge_origin: &str) -> Result<String, String> {
    let parsed = edge_origin
        .parse::<url::Url>()
        .map_err(|_| "bootstrap Edge origin is not a valid URL".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("bootstrap Edge origin must use HTTPS".to_owned());
    }
    parsed
        .host_str()
        .map(str::to_owned)
        .ok_or_else(|| "bootstrap Edge origin has no hostname".to_owned())
}

fn resolve_trusted_worker_ips(
    edge_http: &EdgeHttpClient,
    host: &str,
) -> Result<Vec<IpAddr>, String> {
    let cloudflare =
        resolve_worker_ips_with_doh(edge_http, CLOUDFLARE_DOH_HOST, "/dns-query", host);
    if let Ok(ips) = cloudflare.as_ref() {
        return Ok(ips.clone());
    }
    let google = resolve_worker_ips_with_doh(edge_http, GOOGLE_DOH_HOST, "/resolve", host);
    if let Ok(ips) = google.as_ref() {
        return Ok(ips.clone());
    }
    Err(format!(
        "Cloudflare DNS failed: {}; Google DNS failed: {}",
        cloudflare.unwrap_err(),
        google.unwrap_err()
    ))
}

fn resolve_worker_ips_with_doh(
    edge_http: &EdgeHttpClient,
    doh_host: &str,
    doh_path: &str,
    host: &str,
) -> Result<Vec<IpAddr>, String> {
    let mut doh_url = format!("https://{doh_host}{doh_path}")
        .parse::<url::Url>()
        .map_err(|_| "trusted DNS endpoint is invalid".to_owned())?;
    doh_url
        .query_pairs_mut()
        .append_pair("name", host)
        .append_pair("type", "A");
    let response = edge_http
        .client
        .get(doh_url)
        .header(reqwest::header::ACCEPT, "application/dns-json")
        .send()
        .map_err(|error| format!("{doh_host} query failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "{doh_host} returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let payload: Value = response
        .json()
        .map_err(|_| format!("{doh_host} returned non-JSON"))?;
    let ips = parse_trusted_dns_ipv4_answers(&payload);
    if ips.is_empty() {
        return Err(format!(
            "{doh_host} returned no IPv4 address for Worker hostname"
        ));
    }
    Ok(ips)
}

fn report_workers_dev_repair_available(edge_origin: &str) {
    if edge_origin_host(edge_origin).is_ok_and(|host| host.ends_with(".workers.dev")) {
        eprintln!(
            "workers.dev DNS recovery: trusted public DNS verified a direct route; system hosts were not changed. Run `herdr-mcp network repair` in an interactive terminal to persist the Herdr-managed mapping"
        );
    }
}

pub(crate) fn probe_workers_dev_direct(endpoint: &str) -> Result<bool, String> {
    let edge_origin = workers_dev_origin_from_endpoint(endpoint)?;
    probe_workers_dev_origin_direct(&edge_origin).map(|_| true)
}

pub(crate) fn repair_workers_dev_hosts_interactive(
    edge_origin: &str,
    language: Locale,
) -> Result<(), String> {
    let host = edge_origin_host(edge_origin)?;
    if !host.ends_with(".workers.dev") {
        return Err(language
            .text(
                "the configured Link origin is not workers.dev; no hosts repair is applicable",
                "当前配置的 Link 地址不是 workers.dev，无需进行 hosts 修复",
                "設定されている Link の接続先は workers.dev ではないため、hosts 修復は不要です",
            )
            .to_owned());
    }
    if probe_workers_dev_origin_direct(edge_origin).is_ok() {
        println!(
            "{}",
            language.text(
                "workers.dev is already reachable directly; no system change was made.",
                "workers.dev 已可直接访问，未修改系统 hosts。",
                "workers.dev はすでに直接アクセス可能です。システム hosts は変更していません。",
            )
        );
        return Ok(());
    }

    println!(
        "{}",
        language.text(
            "Verifying workers.dev with trusted public DNS before requesting administrator permission...",
            "正在通过可信公共 DNS 验证 workers.dev，验证通过后才会请求管理员权限……",
            "信頼できるパブリック DNS で workers.dev を検証しています。検証後にのみ管理者権限を要求します…",
        )
    );
    let changed = persist_workers_dev_hosts_mapping_interactive(edge_origin)?;
    probe_workers_dev_origin_direct(edge_origin).map_err(|error| {
        format!(
            "{}: {error}",
            language.text(
                "hosts was updated but direct workers.dev verification still failed",
                "hosts 已更新，但 workers.dev 直连验证仍然失败",
                "hosts を更新しましたが、workers.dev の直接接続検証に失敗しました",
            )
        )
    })?;
    println!(
        "{}",
        if changed {
            language.text(
                "workers.dev direct access is restored. Only the Herdr-managed hosts entry was changed.",
                "workers.dev 直连已恢复，仅修改了 Herdr 管理的 hosts 条目。",
                "workers.dev の直接接続を復旧しました。変更したのは Herdr 管理の hosts エントリだけです。",
            )
        } else {
            language.text(
                "The Herdr-managed hosts mapping was already current and direct access is verified.",
                "Herdr 管理的 hosts 映射已是最新，workers.dev 直连验证通过。",
                "Herdr 管理の hosts マッピングはすでに最新で、workers.dev の直接接続を確認しました。",
            )
        }
    );
    Ok(())
}

fn probe_workers_dev_origin_direct(edge_origin: &str) -> Result<(), String> {
    let client = EdgeHttpClient::direct()?;
    probe_edge_transport(&client, edge_origin).map_err(EdgeHealthProbeError::into_message)
}

fn workers_dev_origin_from_endpoint(endpoint: &str) -> Result<String, String> {
    let mut url = endpoint
        .parse::<url::Url>()
        .map_err(|_| "workers.dev Link endpoint is not a valid URL".to_owned())?;
    if !matches!(url.scheme(), "https" | "wss") {
        return Err("workers.dev Link endpoint must use HTTPS or WSS".to_owned());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "workers.dev Link endpoint has no hostname".to_owned())?;
    if !host.ends_with(".workers.dev") {
        return Err("Link endpoint is not a workers.dev origin".to_owned());
    }
    url.set_scheme("https")
        .map_err(|_| "cannot normalize workers.dev Link endpoint".to_owned())?;
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn persist_workers_dev_hosts_mapping_interactive(edge_origin: &str) -> Result<bool, String> {
    let host = edge_origin_host(edge_origin)?;
    if !host.ends_with(".workers.dev") {
        return Ok(false);
    }
    let ips = EdgeHttpClient::direct()
        .and_then(|dns| resolve_trusted_worker_ips(&dns, &host))
        .or_else(|_| resolve_pinned_trusted_worker_ips(&host))?;
    let resolved = EdgeHttpClient::direct_resolved(&host, &ips)?;
    probe_edge_transport(&resolved, edge_origin).map_err(EdgeHealthProbeError::into_message)?;

    let hosts_path = system_hosts_path()?;
    let current = fs::read_to_string(&hosts_path)
        .map_err(|error| format!("cannot read {}: {error}", hosts_path.display()))?;
    let updated = rewrite_managed_hosts_content(&current, &host, &ips)?;
    if updated == current {
        return Ok(false);
    }
    write_system_hosts_interactive(&hosts_path, &updated)?;
    let verified = fs::read_to_string(&hosts_path).map_err(|error| {
        format!(
            "cannot verify {} after update: {error}",
            hosts_path.display()
        )
    })?;
    let marker = managed_hosts_marker(&host);
    if !verified
        .lines()
        .any(|line| line.trim_end().ends_with(&marker))
    {
        return Err(format!(
            "{} did not contain the managed mapping after update",
            hosts_path.display()
        ));
    }
    Ok(true)
}

fn managed_hosts_marker(host: &str) -> String {
    format!("{MANAGED_HOSTS_MARKER} {host}")
}

fn rewrite_managed_hosts_content(
    current: &str,
    host: &str,
    ips: &[IpAddr],
) -> Result<String, String> {
    let marker = managed_hosts_marker(host);
    let line_ending = if current.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut kept = Vec::new();
    for line in current.lines() {
        if line.trim_end().ends_with(&marker) {
            continue;
        }
        let data = line.split('#').next().unwrap_or_default();
        let mut fields = data.split_whitespace();
        let _address = fields.next();
        if fields.any(|field| field.eq_ignore_ascii_case(host)) {
            return Err(format!(
                "an unmanaged hosts entry already exists for {host}; refusing to overwrite it"
            ));
        }
        kept.push(line);
    }

    let mut addresses = Vec::new();
    for ip in ips.iter().copied().filter(IpAddr::is_ipv4) {
        if !addresses.contains(&ip) {
            addresses.push(ip);
        }
        if addresses.len() >= 4 {
            break;
        }
    }
    if addresses.is_empty() {
        return Err("trusted DNS returned no IPv4 address suitable for hosts recovery".to_owned());
    }

    while kept.last().is_some_and(|line| line.is_empty()) {
        kept.pop();
    }
    let mut updated = kept.join(line_ending);
    if !updated.is_empty() {
        updated.push_str(line_ending);
    }
    for ip in addresses {
        updated.push_str(&format!("{ip}\t{host}\t{marker}{line_ending}"));
    }
    Ok(updated)
}

#[cfg(unix)]
fn system_hosts_path() -> Result<PathBuf, String> {
    Ok(PathBuf::from("/etc/hosts"))
}

#[cfg(windows)]
fn system_hosts_path() -> Result<PathBuf, String> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    Ok(root
        .join("System32")
        .join("drivers")
        .join("etc")
        .join("hosts"))
}

#[cfg(not(any(unix, windows)))]
fn system_hosts_path() -> Result<PathBuf, String> {
    Err("system hosts recovery is unsupported on this platform".to_owned())
}

#[cfg(unix)]
fn write_system_hosts_interactive(path: &Path, content: &str) -> Result<(), String> {
    match fs::write(path, content) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => return Err(format!("cannot write {}: {error}", path.display())),
    }

    let temp = std::env::temp_dir().join(format!(
        "herdr-mcp-hosts-{}-{}.tmp",
        std::process::id(),
        now_ms()
    ));
    fs::write(&temp, content)
        .map_err(|error| format!("cannot prepare hosts recovery file: {error}"))?;

    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "administrator approval is required to update {}; run `herdr-mcp network repair` in an interactive terminal",
            path.display()
        ));
    }

    let status = Command::new("sudo").arg("cp").arg(&temp).arg(path).status();
    let _ = fs::remove_file(&temp);
    let status = status.map_err(|error| format!("cannot run sudo for hosts recovery: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "administrator approval was not granted to update {}; no hosts change was applied",
            path.display()
        ))
    }
}

#[cfg(windows)]
fn write_system_hosts_interactive(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|error| {
        format!(
            "cannot update {}: {error}; rerun Worker bootstrap/connect from an elevated PowerShell or Terminal",
            path.display()
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn write_system_hosts_interactive(_path: &Path, _content: &str) -> Result<(), String> {
    Err("system hosts recovery is unsupported on this platform".to_owned())
}

fn parse_trusted_dns_ipv4_answers(payload: &Value) -> Vec<IpAddr> {
    if payload.get("Status").and_then(Value::as_i64) != Some(0) {
        return Vec::new();
    }
    let mut ips = Vec::new();
    let Some(answers) = payload.get("Answer").and_then(Value::as_array) else {
        return ips;
    };
    for answer in answers {
        if answer.get("type").and_then(Value::as_i64) != Some(1) {
            continue;
        }
        let Some(value) = answer.get("data").and_then(Value::as_str) else {
            continue;
        };
        let Ok(ip) = value.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_ipv4() && !ips.contains(&ip) {
            ips.push(ip);
        }
        if ips.len() >= 8 {
            break;
        }
    }
    ips
}

fn fetch_health_json(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
) -> Result<Value, EdgeHealthProbeError> {
    let response = edge_http
        .client
        .get(format!("{edge_origin}/health"))
        .send()
        .map_err(|error| {
            EdgeHealthProbeError::Transport(format!("Worker health probe failed: {error}"))
        })?;
    if !response.status().is_success() {
        return Err(edge_health_http_error(
            "Worker health probe",
            response.status(),
        ));
    }
    response
        .json()
        .map_err(|_| EdgeHealthProbeError::Validation("Worker health returned non-JSON".to_owned()))
}

fn probe_health(
    edge_http: &EdgeHttpClient,
    edge_origin: &str,
    worker_name: &str,
    expected_version: Option<&str>,
) -> Result<(), EdgeHealthProbeError> {
    let payload = fetch_health_json(edge_http, edge_origin)?;
    validate_health_payload(&payload, worker_name, expected_version)
        .map_err(EdgeHealthProbeError::Validation)
}

fn edge_health_http_error(context: &str, status: reqwest::StatusCode) -> EdgeHealthProbeError {
    let message = format!("{context} returned HTTP {}", status.as_u16());
    if status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        EdgeHealthProbeError::Transport(message)
    } else {
        EdgeHealthProbeError::Validation(message)
    }
}

fn validate_health_payload(
    payload: &Value,
    worker_name: &str,
    expected_version: Option<&str>,
) -> Result<(), String> {
    if payload.get("ok").and_then(Value::as_bool) != Some(true)
        || payload.get("service").and_then(Value::as_str) != Some(worker_name)
    {
        return Err("Worker health does not prove Herdr ownership".to_owned());
    }
    let contract = crate::link::edge_contract::parse_edge_health_contract(&payload.to_string())
        .map_err(|error| format!("Worker health runtime contract is invalid: {error}"))?;
    if !crate::link::edge_contract::rust_link_admits_edge_health_contract(&contract) {
        return Err(crate::link::edge_contract::refuse_edge_for_rust_link(&contract).to_string());
    }
    if let Some(expected) = expected_version
        && payload.get("edgeVersion").and_then(Value::as_str) != Some(expected)
    {
        return Err(
            "Worker health version does not match the installed release runtime".to_owned(),
        );
    }
    Ok(())
}

fn verify_public_oauth(edge_http: &EdgeHttpClient, edge_origin: &str) -> Result<(), String> {
    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/oauth-protected-resource",
    ] {
        let response = edge_http
            .client
            .get(format!("{edge_origin}{path}"))
            .send()
            .map_err(|error| format!("OAuth discovery probe failed for {path}: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "OAuth discovery {path} returned HTTP {}",
                response.status().as_u16()
            ));
        }
    }
    let response = edge_http
        .client
        .get(format!("{edge_origin}/mcp"))
        .send()
        .map_err(|error| format!("unauthenticated MCP probe failed: {error}"))?;
    if response.status().as_u16() != 401 {
        return Err(format!(
            "unauthenticated /mcp expected HTTP 401, got {}",
            response.status().as_u16()
        ));
    }
    Ok(())
}

fn worker_name() -> Result<String, String> {
    let output = Command::new("hostname")
        .output()
        .map_err(|error| format!("cannot read system hostname: {error}"))?;
    let raw = String::from_utf8_lossy(&output.stdout);
    let mut slug = String::new();
    let mut previous_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        let mapped = if ch.is_ascii_alphanumeric() { ch } else { '-' };
        if mapped == '-' {
            if previous_dash {
                continue;
            }
            previous_dash = true;
        } else {
            previous_dash = false;
        }
        slug.push(mapped);
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        return Err("cannot derive Cloudflare Worker name from hostname".to_owned());
    }
    let max_slug = 63usize.saturating_sub("herdr-edge-".len());
    let slug = &slug[..slug.len().min(max_slug)];
    let name = format!("herdr-edge-{}", slug.trim_matches('-'));
    if valid_worker_name(&name) {
        Ok(name)
    } else {
        Err("derived Cloudflare Worker name is invalid".to_owned())
    }
}

fn valid_worker_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn subdomain_candidate(account_id: &str) -> String {
    let short: String = account_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(12)
        .collect();
    format!("herdr-{}", short.to_ascii_lowercase())
}

fn random_secret(bytes: usize) -> Result<SecretBytes, String> {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw)
        .map_err(|error| format!("secure random generation failed: {error}"))?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in &raw {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").map_err(|error| error.to_string())?;
    }
    raw.fill(0);
    SecretBytes::from_string(out)
}

fn journal_path(paths: &RuntimePaths) -> PathBuf {
    paths.config_dir.join("bootstrap").join(JOURNAL_FILE)
}

fn read_journal(path: &Path) -> Result<Option<BootstrapJournal>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read bootstrap journal: {error}"))?;
    let journal: BootstrapJournal = serde_json::from_slice(&bytes)
        .map_err(|error| format!("bootstrap journal is invalid: {error}"))?;
    if journal.schema != JOURNAL_SCHEMA {
        return Err("bootstrap journal schema is not supported by this runtime".to_owned());
    }
    Ok(Some(journal))
}

/// #865: read-only bootstrap journal projection for `herdr-mcp doctor`.
///
/// The probe exposes only non-secret, non-identifying fields: no account id,
/// Worker name, origin, device id, or generation. Diagnostics never create,
/// repair, or delete the journal; a missing file is `Ok(None)` and any
/// read/parse/schema failure collapses to one fixed error so callers cannot
/// echo a filesystem path or serde detail.
pub(crate) struct BootstrapJournalProbe {
    /// `Phase` serde name (snake_case).
    pub phase: &'static str,
    /// `canonical_device_id.is_some()` — enrollment proof without the id.
    pub device_enrolled: bool,
    pub recovery_upgrade: bool,
    pub updated_at_ms: u64,
    /// Release identity recorded in the journal, for drift reporting.
    pub journal_runtime_version: String,
    pub journal_source_commit: String,
}

pub(crate) fn probe_bootstrap_journal(
    paths: &RuntimePaths,
) -> Result<Option<BootstrapJournalProbe>, String> {
    let journal = read_journal(&journal_path(paths))
        .map_err(|_| "bootstrap journal is unreadable".to_owned())?;
    Ok(journal.map(|journal| BootstrapJournalProbe {
        phase: journal.phase.as_str(),
        device_enrolled: journal.canonical_device_id.is_some(),
        recovery_upgrade: journal.recovery_upgrade,
        updated_at_ms: journal.updated_at_ms,
        journal_runtime_version: journal.runtime_version,
        journal_source_commit: journal.source_commit,
    }))
}

fn write_journal(path: &Path, journal: &BootstrapJournal) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create bootstrap journal directory: {error}"))?;
    }
    let mut bytes = serde_json::to_vec_pretty(journal).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    write_private_file(&tmp, &bytes)?;
    fs::rename(&tmp, path)
        .map_err(|error| format!("cannot atomically replace bootstrap journal: {error}"))?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("cannot sync bootstrap journal directory: {error}"))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", path.display()))?;
    Ok(())
}

fn validate_journal(
    journal: &BootstrapJournal,
    source_commit: &str,
    runtime_version: &str,
    account_id: &str,
    worker_name: &str,
) -> Result<(), String> {
    if journal.source_commit != source_commit
        || journal.runtime_version != runtime_version
        || journal.account_id != account_id
        || journal.worker_name != worker_name
    {
        return Err("existing bootstrap journal belongs to a different release/account/Worker; refusing to mutate until it is resolved".to_owned());
    }
    Ok(())
}

fn current_runtime_generation() -> Option<String> {
    let paths = RuntimePaths::discover().ok()?;
    let current = paths.config_dir.join("runtime").join("current");

    #[cfg(target_os = "windows")]
    {
        fs::read_to_string(current.join("generation"))
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| value.starts_with("rust-"))
    }

    #[cfg(not(target_os = "windows"))]
    fs::read_link(current).ok().and_then(|path| {
        path.file_name()
            .map(|value| value.to_string_lossy().into_owned())
    })
}

fn form_body(values: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in values {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn required_string(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("response is missing required field {key}"))
}

fn cloudflare_error_summary(payload: &Value) -> String {
    let errors = payload.get("errors").and_then(Value::as_array);
    let mut parts = Vec::new();
    if let Some(errors) = errors {
        for error in errors.iter().take(3) {
            let code = error.get("code").and_then(Value::as_i64);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("request rejected");
            parts.push(match code {
                Some(code) => format!("{code}: {message}"),
                None => message.to_owned(),
            });
        }
    }
    if parts.is_empty() {
        "request rejected".to_owned()
    } else {
        parts.join("; ")
    }
}

fn workers_subdomain_is_absent(status: reqwest::StatusCode, payload: &Value) -> bool {
    let success = payload
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(status.is_success());
    if status.is_success() && success {
        return false;
    }
    payload
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|error| error.get("code").and_then(Value::as_i64) == Some(10007))
}

fn sanitize_error(value: &str, token: &SecretBytes) -> String {
    let without_exact = token
        .expose()
        .map(|secret| value.replace(secret, "[REDACTED]"))
        .unwrap_or_else(|_| "[REDACTED]".to_owned());
    let token_sanitized = crate::status::sanitize_probe_token(&without_exact);
    if token_sanitized == "redacted" {
        "redacted Cloudflare credential error".to_owned()
    } else {
        crate::runtime_meta::redact_command_summary(&token_sanitized)
    }
}

fn verify_api_token_shape(value: &str) -> bool {
    value.len() >= 20 && value.len() <= 4096 && !value.chars().any(char::is_whitespace)
}

fn valid_account_id(value: &str) -> bool {
    (16..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn valid_source_commit(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn open_browser(_url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open")
            .arg(_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    io::stdin().is_terminal()
}

fn read_hidden_line(prompt: &str) -> Result<String, String> {
    if !stdin_is_tty() {
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    eprint!("{prompt}");
    io::stderr().flush().map_err(|error| error.to_string())?;
    #[cfg(unix)]
    unsafe {
        let fd = libc::STDIN_FILENO;
        let mut original: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut original) != 0 {
            return Err("cannot read terminal attributes for hidden credential input".to_owned());
        }
        let mut hidden = original;
        hidden.c_lflag &= !libc::ECHO;
        if libc::tcsetattr(fd, libc::TCSANOW, &hidden) != 0 {
            return Err("cannot disable terminal echo for credential input".to_owned());
        }
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line);
        let restore = libc::tcsetattr(fd, libc::TCSANOW, &original);
        eprintln!();
        if restore != 0 {
            return Err("could not restore terminal echo after credential input".to_owned());
        }
        read.map_err(|error| error.to_string())?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };

        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut original = 0_u32;
        if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
            return Err("cannot read Windows console mode for hidden credential input".to_owned());
        }
        if unsafe { SetConsoleMode(handle, original & !ENABLE_ECHO_INPUT) } == 0 {
            return Err("cannot disable Windows console echo for credential input".to_owned());
        }
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line);
        let restored = unsafe { SetConsoleMode(handle, original) };
        eprintln!();
        if restored == 0 {
            return Err("could not restore Windows console echo after credential input".to_owned());
        }
        read.map_err(|error| error.to_string())?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err("hidden API-token input is unavailable on this platform; set CLOUDFLARE_API_TOKEN in the current process".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_test_paths(tag: &str) -> (PathBuf, RuntimePaths) {
        let dir = std::env::temp_dir().join(format!(
            "herdr-bootstrap-probe-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
        };
        (dir, paths)
    }

    #[test]
    fn bootstrap_journal_probe_reports_absent_and_observed_without_secrets() {
        let (dir, paths) = probe_test_paths("states");
        assert!(
            probe_bootstrap_journal(&paths).unwrap().is_none(),
            "a missing journal is absent, not an error"
        );

        // A pre-enrollment journal (phase never reached OperationalReady and no
        // device id) is the recovery-relevant case: the probe reports the
        // stalled phase without echoing Worker/account/device identifiers.
        let mut journal = BootstrapJournal::new(
            "a".repeat(40),
            "1.0.0".into(),
            "account-secret".into(),
            "herdr-edge-secret".into(),
        );
        journal.phase = Phase::SecretsProvisioned;
        journal.recovery_upgrade = true;
        write_journal(&journal_path(&paths), &journal).unwrap();
        let probe = probe_bootstrap_journal(&paths).unwrap().unwrap();
        assert_eq!(probe.phase, "secrets_provisioned");
        assert!(!probe.device_enrolled);
        assert!(probe.recovery_upgrade);
        assert_eq!(probe.updated_at_ms, journal.updated_at_ms);
        assert_eq!(probe.journal_runtime_version, "1.0.0");
        assert_eq!(probe.journal_source_commit, "a".repeat(40));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bootstrap_journal_probe_fails_closed_on_corrupt_or_foreign_schema() {
        let (dir, paths) = probe_test_paths("errors");
        let path = journal_path(&paths);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{ not json").unwrap();
        assert!(probe_bootstrap_journal(&paths).is_err());
        fs::write(&path, br#"{"schema": 99}"#).unwrap();
        assert!(probe_bootstrap_journal(&paths).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn authenticated_registry_requires_unique_active_canonical_device() {
        let id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let active = json!({"device_id": id, "authorization": "active"});
        assert!(verify_active_device_row(&json!({"devices": [active.clone()]}), id).is_ok());
        assert!(verify_active_device_row(&json!({"devices": []}), id).is_err());
        assert!(
            verify_active_device_row(&json!({"devices": [active.clone(), active]}), id).is_err()
        );
        assert!(
            verify_active_device_row(
                &json!({"devices": [{"device_id": id, "authorization": "revoked"}]}),
                id
            )
            .is_err()
        );
        assert!(verify_active_device_row(&json!({"devices": [{"device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW", "authorization": "active"}]}), id).is_err());
    }

    #[test]
    fn bootstrap_journal_records_only_device_linkage_and_propagates_write_failure() {
        let mut journal = BootstrapJournal::new(
            "a".repeat(40),
            "1.0.0".into(),
            "account".into(),
            "herdr-edge".into(),
        );
        journal.phase = Phase::SecretsProvisioned;
        journal.workers_dev_origin = Some("https://edge.example".into());
        journal.canonical_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".into());
        let json = serde_json::to_string(&journal).unwrap();
        assert!(json.contains("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(!json.contains("devsec_"));
        let dir = std::env::temp_dir().join(format!(
            "herdr-journal-failure-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let parent = dir.join("not-a-directory");
        fs::write(&parent, b"file").unwrap();
        assert!(write_journal(&parent.join("journal.json"), &journal).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    fn test_paths() -> RuntimePaths {
        let root = std::env::temp_dir().join(format!(
            "herdr-bootstrap-hint-paths-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::create_dir_all(&root);
        RuntimePaths {
            instance: crate::instance::InstanceId::default_instance(),
            config_dir: root.clone(),
            config_file: root.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: None,
        }
    }

    /// user operator | Given a bootstrap failure | When the durable first-device
    /// journal, release and local binding all agree | Then the error carries the
    /// recoverable next step (keep journal/credential, fix locally, rerun here).
    #[test]
    fn bootstrap_failure_hint_claims_recovery_only_for_a_durable_first_device_state() {
        let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let origin = "https://herdr-edge.example.workers.dev";
        let release = "a".repeat(40);
        let journal = || {
            let mut journal = BootstrapJournal::new(
                release.clone(),
                "1.2.0".into(),
                "account".into(),
                "herdr-edge".into(),
            );
            journal.phase = Phase::SecretsProvisioned;
            journal.workers_dev_origin = Some(origin.into());
            journal.canonical_device_id = Some(device.into());
            journal
        };
        let config = || crate::config::Config {
            edge_device_id: Some(device.into()),
            edge_public_origin: Some(origin.into()),
            ..crate::config::Config::default()
        };
        let evidence = || BootstrapLocalEvidence {
            selected_account_id: Some("account".to_owned()),
            expected_worker_name: Some("herdr-edge".to_owned()),
            local_credential_available: true,
        };
        let run = BootstrapRunContext {
            selected_account_id: Some("account"),
            release: Some(&release),
            runtime_version: "1.2.0",
        };
        let guidance = |journal: Option<&BootstrapJournal>,
                        config: Option<&crate::config::Config>| {
            durable_first_device_state(journal, config, &evidence(), &run)
        };

        assert!(guidance(Some(&journal()), Some(&config())), "durable state");
        // Every one of these is a fail-closed refusal, not a recoverable error.
        assert!(!guidance(None, Some(&config())), "no journal");
        assert!(!guidance(Some(&journal()), None), "no local config");
        let mut incomplete = journal();
        incomplete.canonical_device_id = None;
        assert!(
            !guidance(Some(&incomplete), Some(&config())),
            "no device id"
        );
        let mut early = journal();
        early.phase = Phase::SubdomainReady;
        assert!(!guidance(Some(&early), Some(&config())), "phase too early");
        // #865's main path: credentials/journal saved, activation still pending
        // (a local/network failure here is recoverable on the same machine).
        let mut activation = journal();
        activation.phase = Phase::DeviceEnrolled;
        assert!(
            guidance(Some(&activation), Some(&config())),
            "activation pending"
        );
        let mut done = journal();
        done.phase = Phase::OperationalReady;
        assert!(
            !guidance(Some(&done), Some(&config())),
            "already operational"
        );
        let mut foreign_release = journal();
        foreign_release.source_commit = "b".repeat(40);
        assert!(
            !guidance(Some(&foreign_release), Some(&config())),
            "journal from another release"
        );
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &evidence(),
                &BootstrapRunContext {
                    selected_account_id: Some("account"),
                    release: Some(&release),
                    runtime_version: "1.3.0",
                }
            ),
            "journal from another runtime version"
        );
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &evidence(),
                &BootstrapRunContext {
                    selected_account_id: Some("account"),
                    release: None,
                    runtime_version: "1.2.0",
                }
            ),
            "a runtime without an exact release must not claim recovery"
        );
        // #977 droid P2: account/Worker identity and local credential evidence
        // are part of the recovery claim, exactly like the real retry path.
        let mut no_account = journal();
        no_account.account_id = "  ".into();
        assert!(
            !guidance(Some(&no_account), Some(&config())),
            "account not recorded"
        );
        let mut other_worker = journal();
        other_worker.worker_name = "switched-worker".into();
        assert!(
            !guidance(Some(&other_worker), Some(&config())),
            "Worker switched away from this computer"
        );
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &BootstrapLocalEvidence {
                    selected_account_id: Some("account".to_owned()),
                    expected_worker_name: None,
                    local_credential_available: true,
                },
                &run
            ),
            "hostname/Worker resolution unavailable"
        );
        // #977 droid P2 (re-review): the journal's account must be the account
        // this run actually selected, exactly like `validate_journal`.
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &BootstrapLocalEvidence {
                    selected_account_id: Some("switched-account".to_owned()),
                    expected_worker_name: Some("herdr-edge".to_owned()),
                    local_credential_available: true,
                },
                &run
            ),
            "Cloudflare account switched away from the journal's account"
        );
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &BootstrapLocalEvidence {
                    selected_account_id: None,
                    expected_worker_name: Some("herdr-edge".to_owned()),
                    local_credential_available: true,
                },
                &run
            ),
            "failure before any account was selected cannot prove the account"
        );
        assert!(
            !durable_first_device_state(
                Some(&journal()),
                Some(&config()),
                &BootstrapLocalEvidence {
                    selected_account_id: Some("account".to_owned()),
                    expected_worker_name: Some("herdr-edge".to_owned()),
                    local_credential_available: false,
                },
                &run
            ),
            "device credential missing from the credential store"
        );
        let mut unbound = config();
        unbound.edge_device_id = None;
        assert!(
            !guidance(Some(&journal()), Some(&unbound)),
            "device mismatch"
        );
        let mut other_origin = config();
        other_origin.edge_public_origin = Some("https://foreign.example".into());
        assert!(
            !guidance(Some(&journal()), Some(&other_origin)),
            "origin mismatch"
        );

        // The user-visible output for the durable case invites the same-machine
        // rerun and never claims a refusal.
        let rendered = render_bootstrap_failure_with(
            "cannot read current Worker health: connection refused",
            Some(&journal()),
            Some(&config()),
            &evidence(),
            &run,
            Locale::En,
        );
        assert!(rendered.contains("already saved"), "{rendered}");
        assert!(
            rendered.contains("rerun `herdr-mcp worker bootstrap`"),
            "{rendered}"
        );
        assert!(!rendered.contains("fail-closed refusal"), "{rendered}");

        // #977 droid P2: with the same journal but no local credential/Worker
        // evidence, production rendering must fall back to the refusal guidance.
        let conservative = render_bootstrap_failure(
            "cannot read current Worker health: connection refused",
            &test_paths(),
            Some(&journal()),
            Some(&config()),
            &run,
            Locale::En,
        );
        assert!(
            conservative.contains("fail-closed refusal"),
            "{conservative}"
        );
        assert!(!conservative.contains("already saved"), "{conservative}");
    }

    /// user operator | Given the durable state is missing | When bootstrap
    /// fails | Then the printed error ends with the fail-closed refusal guidance
    /// and does not invite a blind rerun.
    #[test]
    fn bootstrap_failure_hint_states_the_fail_closed_boundary() {
        let message = render_bootstrap_failure(
            "existing bootstrap journal belongs to a different release",
            &test_paths(),
            None,
            None,
            &BootstrapRunContext {
                selected_account_id: None,
                release: Some(&"a".repeat(40)),
                runtime_version: "1.2.0",
            },
            Locale::En,
        );
        assert!(message.starts_with("existing bootstrap journal belongs to a different release"));
        assert!(message.contains("fail-closed refusal"), "{message}");
        assert!(!message.contains("already saved"), "{message}");
        assert!(message.contains("Do not delete the journal"), "{message}");

        let durable = render_bootstrap_failure(
            "cannot read current Worker health: connection refused",
            &test_paths(),
            None,
            None,
            &BootstrapRunContext {
                selected_account_id: None,
                release: Some(&"a".repeat(40)),
                runtime_version: "1.2.0",
            },
            Locale::En,
        );
        assert!(durable.contains("fail-closed refusal"), "{durable}");
        assert!(!durable.contains("already saved"), "{durable}");
    }

    /// user operator | Given `worker bootstrap` cannot run here | When the
    /// command is invoked | Then the refusal names the boundary and the caller
    /// can tell that rerunning unchanged will not help.
    #[test]
    fn worker_bootstrap_entrypoint_refusal_names_the_boundary() {
        let root = std::env::temp_dir().join(format!(
            "herdr-bootstrap-hint-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&root).unwrap();
        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::parse("dev698").unwrap(),
            config_dir: root.clone(),
            config_file: root.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: None,
        };
        let error = run(&paths, Locale::En).unwrap_err();
        assert!(
            error.contains("available only on the default Herdr instance"),
            "{error}"
        );
        assert!(error.contains("fail-closed refusal"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bootstrap_resume_requires_exact_complete_local_binding() {
        let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let origin = "https://herdr-edge.example.workers.dev";
        let mut journal = BootstrapJournal::new(
            "a".repeat(40),
            "1.0.0".into(),
            "account".into(),
            "herdr-edge".into(),
        );
        journal.phase = Phase::SecretsProvisioned;
        journal.workers_dev_origin = Some(origin.into());
        journal.canonical_device_id = Some(device.into());
        let mut config = crate::config::Config {
            edge_device_id: Some(device.into()),
            edge_public_origin: Some(origin.into()),
            ..crate::config::Config::default()
        };
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_ok());
        config.edge_public_origin = Some("https://foreign.example".into());
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_err());
        config.edge_public_origin = Some(origin.into());
        // An absent binding is the recoverable hole: resume is allowed to re-adopt.
        config.edge_device_id = None;
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_ok());
        config.edge_public_origin = None;
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_ok());
        // A conflicting binding belongs to another device or origin: fail closed.
        config.edge_public_origin = Some(origin.into());
        config.edge_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAW".into());
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_err());
        config.edge_device_id = None;
        config.edge_public_origin = Some("https://foreign.example".into());
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_err());
        config.edge_public_origin = Some(origin.into());
        config.edge_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAW".into());
        assert!(validate_local_bootstrap_binding(None, &config, Locale::En).is_err());
    }

    fn journal_at(phase: Phase, device: Option<&str>) -> BootstrapJournal {
        let mut journal = BootstrapJournal::new(
            "a".repeat(40),
            "1.0.0".into(),
            "account".into(),
            "herdr-edge".into(),
        );
        journal.phase = phase;
        journal.canonical_device_id = device.map(str::to_owned);
        journal
    }

    #[test]
    fn secrets_provisioned_without_device_is_a_retryable_fresh_pairing() {
        // Interrupted first-pairing creation: enrollment never happened, so a
        // rerun must continue into pairing creation instead of being refused.
        let journal = journal_at(Phase::SecretsProvisioned, None);
        assert_eq!(enrollment_step(&journal), EnrollmentStep::FreshPairing);
        let earlier = journal_at(Phase::WorkerDeployed, None);
        assert_eq!(enrollment_step(&earlier), EnrollmentStep::FreshPairing);
    }

    #[test]
    fn enrollment_step_resumes_bound_devices_and_verifies_enrolled_ones() {
        let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bound = journal_at(Phase::SecretsProvisioned, Some(device));
        assert_eq!(enrollment_step(&bound), EnrollmentStep::ResumeEnrollment);
        let enrolled = journal_at(Phase::DeviceEnrolled, Some(device));
        assert_eq!(enrollment_step(&enrolled), EnrollmentStep::VerifyEnrolled);
    }

    #[test]
    fn confirmed_revoke_releases_fresh_binding_for_a_new_pairing() {
        let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let failure = |device_revoked| crate::worker::BootstrapAdoptFailure {
            message: "cannot persist the new device credential".into(),
            device_revoked,
        };
        let config = crate::config::Config::default();

        let mut journal = journal_at(Phase::SecretsProvisioned, Some(device));
        assert!(release_revoked_fresh_binding(&mut journal, &failure(true)));
        assert_eq!(journal.canonical_device_id, None);
        assert_eq!(journal.phase, Phase::SecretsProvisioned);
        assert_eq!(enrollment_step(&journal), EnrollmentStep::FreshPairing);
        assert!(validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).is_ok());
        let message = fresh_adopt_failure_message(failure(true), true);
        assert!(message.contains("rerun worker bootstrap"), "{message}");

        // Revoke unconfirmed or unknown: the binding stays and the rerun resumes
        // the same device, which still fails closed on the missing credential.
        let mut unproven = journal_at(Phase::SecretsProvisioned, Some(device));
        assert!(!release_revoked_fresh_binding(
            &mut unproven,
            &failure(false)
        ));
        assert_eq!(unproven.canonical_device_id.as_deref(), Some(device));
        assert_eq!(enrollment_step(&unproven), EnrollmentStep::ResumeEnrollment);
        assert_eq!(
            fresh_adopt_failure_message(failure(false), false),
            "cannot persist the new device credential"
        );

        let mut enrolled = journal_at(Phase::DeviceEnrolled, Some(device));
        assert!(!release_revoked_fresh_binding(
            &mut enrolled,
            &failure(true)
        ));
        assert_eq!(enrolled.canonical_device_id.as_deref(), Some(device));
    }

    #[test]
    fn enrolled_phase_journal_missing_device_stays_fail_closed() {
        // Genuine corruption: enrollment was recorded but the canonical device
        // id is gone. Recovery must refuse rather than pair a second device.
        let journal = journal_at(Phase::DeviceEnrolled, None);
        let config = crate::config::Config::default();
        let error =
            validate_local_bootstrap_binding(Some(&journal), &config, Locale::En).unwrap_err();
        assert!(error.contains("canonical device"), "{error}");
        assert!(error.contains("worker pair"), "{error}");
        let localized =
            validate_local_bootstrap_binding(Some(&journal), &config, Locale::ZhCn).unwrap_err();
        assert!(localized.contains("已登记电脑"), "{localized}");
    }

    #[test]
    fn bootstrap_retry_authenticates_before_activation_and_fails_closed() {
        use std::cell::Cell;
        let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let credential = || crate::worker::EnrolledCredential {
            device_id: device.into(),
            workstation_id: device.into(),
            auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("test-secret"),
            recovered_existing: false,
            credential_persisted: false,
            pairing_transport: None,
            link_upstream_origin: None,
        };
        let activations = Cell::new(0);
        let load = || Ok(credential());
        let verify = |value: &crate::worker::EnrolledCredential| {
            assert_eq!(value.device_id, device);
            Ok(())
        };
        let first = resume_persisted_bootstrap(load, verify, |_| {
            activations.set(activations.get() + 1);
            Err("access denied".into())
        });
        assert!(first.unwrap_err().contains("access denied"));
        resume_persisted_bootstrap(
            || Ok(credential()),
            verify,
            |enrolled| {
                assert_eq!(enrolled.device_id, device);
                activations.set(activations.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(activations.get(), 2);
        assert!(
            resume_persisted_bootstrap(
                || Err("missing credential".into()),
                verify,
                |_| panic!("activation must not run")
            )
            .is_err()
        );
        assert!(
            resume_persisted_bootstrap(
                || Ok(credential()),
                |_| Err("foreign device".into()),
                |_| panic!("activation must not run")
            )
            .is_err()
        );
    }

    #[test]
    fn first_worker_bootstrap_supports_desktop_platforms() {
        assert!(bootstrap_platform_supported("macos"));
        assert!(bootstrap_platform_supported("linux"));
        assert!(bootstrap_platform_supported("windows"));
        assert!(!bootstrap_platform_supported("freebsd"));
    }

    #[test]
    fn mutation_gate_refuses_before_classification() {
        let gate = MutationGate::default();
        assert!(
            gate.require("deploy")
                .unwrap_err()
                .contains("before fleet classification")
        );
        let mut gate = gate;
        gate.mark_classified();
        assert!(gate.require("deploy").is_ok());
    }

    #[test]
    fn first_fleet_classification_is_conservative() {
        let scripts = vec![observed_script(
            "other-worker",
            HealthRecognition::Unrecognized,
            SecretInventory::NotRead,
            false,
        )];
        assert_eq!(
            classify_fleet(&scripts, true, "herdr-edge-mac", None).unwrap(),
            FleetClassification::FirstFleet
        );
        let occupied = vec![observed_script(
            "herdr-edge-mac",
            HealthRecognition::Unrecognized,
            SecretInventory::NotRead,
            false,
        )];
        assert_eq!(
            classify_fleet(&occupied, false, "herdr-edge-mac", None).unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::OccupiedName,
            }
        );
    }

    #[test]
    fn matching_journal_allows_owned_resume() {
        let journal = BootstrapJournal {
            schema: 1,
            phase: Phase::WorkerDeployed,
            source_commit: "a".repeat(40),
            runtime_version: "0.4.6".to_owned(),
            account_id: "1234567890abcdef".to_owned(),
            worker_name: "herdr-edge-mac".to_owned(),
            workers_dev_origin: None,
            canonical_device_id: None,
            expected_runtime_generation: None,
            updated_at_ms: 1,
            recovery_upgrade: false,
        };
        let scripts = vec![observed_script(
            "herdr-edge-mac",
            HealthRecognition::Unrecognized,
            SecretInventory::NotRead,
            false,
        )];
        assert_eq!(
            classify_fleet(&scripts, false, "herdr-edge-mac", Some(&journal)).unwrap(),
            FleetClassification::ResumeOwned
        );
    }

    #[test]
    fn network_interruption_after_worker_deploy_resumes_only_after_readback_proof() {
        assert!(resumable_target_observation(true, false, true));
        assert!(!resumable_target_observation(true, false, false));
        assert!(!resumable_target_observation(false, false, true));
    }

    #[test]
    fn health_contract_accepts_advanced_public_epoch_with_current_runtime_epoch() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.6-dev",
            "contractEpoch": 7,
            "contractHash": "sha256:public-v7",
            "runtimeContractEpoch": 7,
            "runtimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
        });
        assert!(validate_health_payload(&payload, "herdr-edge-mac", Some("0.4.6-dev")).is_ok());
    }

    #[test]
    fn health_contract_prefers_current_runtime_identity_over_legacy_rollback_fields() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.6-dev",
            "contractEpoch": 7,
            "contractHash": "sha256:public-v7",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
            "currentRuntimeContractEpoch": 7,
            "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
        });
        assert!(validate_health_payload(&payload, "herdr-edge-mac", Some("0.4.6-dev")).is_ok());
    }

    /// Rolling rollback on the bootstrap path: a current Edge publishes the
    /// rollback-compatible identity in the field an older Link reads first, so
    /// the install preflight admits it and the authenticated hello decides
    /// whether the current epoch is really accepted.
    #[test]
    fn health_contract_admits_previous_epoch_edge_for_the_hello_fence() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.6-dev",
            "contractEpoch": 7,
            "contractHash": "sha256:public-v7",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
            "currentRuntimeContractEpoch": 6,
            "currentRuntimeContractHash": crate::link::daemon::PREVIOUS_PUBLIC_CONTRACT_HASH,
        });
        assert!(validate_health_payload(&payload, "herdr-edge-mac", Some("0.4.6-dev")).is_ok());
    }

    #[test]
    fn health_contract_rejects_edge_outside_the_admission_window() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.6-dev",
            "contractEpoch": 6,
            "contractHash": "sha256:public-v6",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
        });
        let error = validate_health_payload(&payload, "herdr-edge-mac", Some("0.4.6-dev"))
            .expect_err("two epochs behind");
        assert!(error.contains("outside the admission window"), "{error}");
    }

    #[test]
    fn only_transport_health_failure_may_fall_back_to_proxy() {
        assert!(EdgeHealthProbeError::Transport("timeout".to_owned()).may_retry_via_proxy());
        assert!(
            !EdgeHealthProbeError::Validation("wrong contract".to_owned()).may_retry_via_proxy()
        );

        for status in [408, 429, 500, 502, 503, 504, 524] {
            assert!(
                edge_health_http_error("health", reqwest::StatusCode::from_u16(status).unwrap())
                    .may_retry_via_proxy(),
                "HTTP {status} should remain route-retryable for a read-only health probe"
            );
        }
        for status in [400, 401, 403, 404, 409] {
            assert!(
                !edge_health_http_error("health", reqwest::StatusCode::from_u16(status).unwrap())
                    .may_retry_via_proxy(),
                "HTTP {status} should fail closed"
            );
        }
    }

    #[test]
    fn management_health_preflight_binds_workers_dev_service_and_fails_closed() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "contractEpoch": 7,
            "contractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
        });
        assert!(
            validate_edge_transport_payload(&payload, "https://herdr-edge-mac.example.workers.dev")
                .is_ok()
        );
        assert!(
            validate_edge_transport_payload(
                &payload,
                "https://herdr-edge-other.example.workers.dev"
            )
            .unwrap_err()
            .contains("does not match Worker origin")
        );
        assert_eq!(
            expected_worker_service_from_origin("https://herdr-edge-mac.example.workers.dev")
                .unwrap()
                .as_deref(),
            Some("herdr-edge-mac")
        );
    }

    #[test]
    fn management_health_preflight_accepts_known_epoch2_only_for_fleet_recovery() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.8",
            "contractEpoch": 3,
            "contractHash": "sha256:public-v3",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
        });
        assert!(
            validate_edge_transport_payload(&payload, "https://herdr-edge-mac.example.workers.dev")
                .is_ok(),
            "fleet administration must be able to identify and update a known enrolled epoch-2 Worker"
        );
        let strict = validate_health_payload(&payload, "herdr-edge-mac", None)
            .expect_err("Link/install health admission must remain current/N-1 only");
        assert!(strict.contains("outside the admission window"), "{strict}");
    }

    #[test]
    fn management_health_preflight_rejects_unknown_epoch2_hash() {
        let payload = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "0.4.8",
            "contractEpoch": 3,
            "contractHash": "sha256:public-v3",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": "sha256:not-the-frozen-epoch2-contract",
        });
        let error =
            validate_edge_transport_payload(&payload, "https://herdr-edge-mac.example.workers.dev")
                .expect_err("unknown legacy contract hashes must fail closed");
        assert!(error.contains("outside the admission window"), "{error}");
    }

    #[test]
    fn management_health_preflight_rejects_non_herdr_custom_domain_service() {
        let payload = json!({
            "ok": true,
            "service": "other-service",
            "contractEpoch": 3,
            "contractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
        });
        assert!(
            validate_edge_transport_payload(&payload, "https://mcp.example.com")
                .unwrap_err()
                .contains("not a Herdr Worker")
        );
    }

    #[test]
    fn trusted_dns_parser_accepts_only_unique_ipv4_answers() {
        let payload = json!({
            "Status": 0,
            "Answer": [
                {"type": 1, "data": "104.21.75.107"},
                {"type": 28, "data": "2606:4700:3030::6815:4b6b"},
                {"type": 1, "data": "172.67.221.89"},
                {"type": 1, "data": "104.21.75.107"},
                {"type": 5, "data": "example.invalid"}
            ]
        });
        assert_eq!(
            parse_trusted_dns_ipv4_answers(&payload),
            vec![
                "104.21.75.107".parse::<IpAddr>().unwrap(),
                "172.67.221.89".parse::<IpAddr>().unwrap()
            ]
        );
        assert!(parse_trusted_dns_ipv4_answers(&json!({"Status": 2})).is_empty());

        assert_eq!(
            cloudflare_doh_bootstrap_ips(),
            [
                "1.1.1.1".parse::<IpAddr>().unwrap(),
                "1.0.0.1".parse::<IpAddr>().unwrap(),
            ]
        );
        assert_eq!(
            google_doh_bootstrap_ips(),
            [
                "8.8.8.8".parse::<IpAddr>().unwrap(),
                "8.8.4.4".parse::<IpAddr>().unwrap(),
            ]
        );
        assert!(
            EdgeHttpClient::direct_resolved(
                "herdr-edge-dnsless.example.workers.dev",
                &["203.0.113.10".parse::<IpAddr>().unwrap()],
            )
            .is_ok()
        );
    }

    #[test]
    fn managed_hosts_recovery_replaces_only_herdr_owned_entries() {
        let host = "herdr-edge-dnsless.example.workers.dev";
        let current =
            format!("127.0.0.1 localhost\n203.0.113.9 {host} # herdr-mcp workers.dev {host}\n");
        let updated = rewrite_managed_hosts_content(
            &current,
            host,
            &[
                "104.21.75.107".parse::<IpAddr>().unwrap(),
                "172.67.221.89".parse::<IpAddr>().unwrap(),
            ],
        )
        .unwrap();
        assert!(updated.contains("127.0.0.1 localhost"));
        assert!(!updated.contains("203.0.113.9"));
        assert!(updated.contains(&format!("104.21.75.107\t{host}")));
        assert!(updated.contains(&format!("172.67.221.89\t{host}")));
    }

    #[test]
    fn managed_hosts_recovery_refuses_unowned_worker_entry() {
        let host = "herdr-edge-dnsless.example.workers.dev";
        let error = rewrite_managed_hosts_content(
            &format!("203.0.113.7 {host} # user managed\n"),
            host,
            &["104.21.75.107".parse::<IpAddr>().unwrap()],
        )
        .unwrap_err();
        assert!(error.contains("unmanaged hosts entry"));
    }

    #[test]
    fn operator_registry_retry_is_limited_to_readiness_failures() {
        for status in [401, 403, 500, 502, 503] {
            assert!(operator_registry_status_is_retryable(
                reqwest::StatusCode::from_u16(status).unwrap()
            ));
        }
        for status in [400, 404, 409, 429] {
            assert!(!operator_registry_status_is_retryable(
                reqwest::StatusCode::from_u16(status).unwrap()
            ));
        }
    }

    #[test]
    fn first_pairing_retry_is_limited_to_pre_mutation_failures() {
        assert!(first_pairing_create_is_retryable(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok": false, "code": "pairing_unavailable"})
        ));
        // Authentication is evaluated before any pairing mutation, so a 401/403
        // during operator-secret rollout can never have created state and is
        // safe to retry.
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
        ] {
            assert!(first_pairing_create_is_retryable(
                status,
                &json!({"ok": false, "code": "pairing_admin_required"})
            ));
        }
        assert!(!first_pairing_create_is_retryable(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok": false, "code": "internal_error"})
        ));
        assert!(!first_pairing_create_is_retryable(
            reqwest::StatusCode::CONFLICT,
            &json!({"ok": false, "code": "first_fleet_not_empty"})
        ));
        assert!(!first_pairing_create_is_retryable(
            reqwest::StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "bad_request"})
        ));
    }

    #[test]
    fn same_name_worker_without_resume_proof_is_not_silently_skipped() {
        let occupied = vec![observed_script(
            "herdr-edge-mac",
            HealthRecognition::Unrecognized,
            SecretInventory::NotRead,
            false,
        )];
        assert_eq!(
            classify_fleet(&occupied, false, "herdr-edge-mac", None).unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::OccupiedName,
            }
        );
    }

    fn observed_script(
        name: &str,
        health: HealthRecognition,
        secrets: SecretInventory,
        bootstrap_identity_proven: bool,
    ) -> ObservedScript {
        ObservedScript {
            name: name.to_owned(),
            health,
            edge_version: Some("1.0.5".to_owned()),
            secrets,
            bootstrap_identity_proven,
            health_matches_journal_version: false,
        }
    }

    fn bootstrap_settings(worker_name: &str, origin: &str, version: &str) -> Value {
        json!({
            "bindings": [
                {"type": "durable_object_namespace", "name": "WORKSTATION_DO", "class_name": "WorkstationDO"},
                {"type": "durable_object_namespace", "name": "OAUTH_STORE_DO", "class_name": "OAuthStoreDO"},
                {"type": "durable_object_namespace", "name": "DEVICE_REGISTRY_DO", "class_name": "DeviceRegistryDO"},
                {"type": "plain_text", "name": "EDGE_ENV", "text": "prod"},
                {"type": "plain_text", "name": "EDGE_PROJECT", "text": worker_name},
                {"type": "plain_text", "name": "EDGE_VERSION", "text": version},
                {"type": "plain_text", "name": "OAUTH_ISSUER", "text": origin}
            ]
        })
    }

    fn historical_v105_health(service: &str) -> Value {
        json!({
            "ok": true,
            "service": service,
            "edgeVersion": "1.0.5",
            "contractEpoch": 7,
            "contractHash": "sha256:public",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
            "currentRuntimeContractEpoch": V105_PUBLISHED_RUNTIME_EPOCH,
            "currentRuntimeContractHash": V105_PUBLISHED_RUNTIME_HASH
        })
    }

    #[test]
    fn missing_journal_empty_fleet_is_recoverable_only_with_authenticated_identity() {
        let empty = SecretInventory::Names(Vec::new());
        let mut recoverable = observed_script(
            "herdr-edge-mac",
            HealthRecognition::HistoricalV105Published,
            empty,
            true,
        );
        assert_eq!(
            classify_fleet(
                std::slice::from_ref(&recoverable),
                true,
                "herdr-edge-mac",
                None
            )
            .unwrap(),
            FleetClassification::RecoverableUnenrolled {
                worker_name: "herdr-edge-mac".to_owned(),
            }
        );
        recoverable.bootstrap_identity_proven = false;
        assert_eq!(
            classify_fleet(
                std::slice::from_ref(&recoverable),
                true,
                "herdr-edge-mac",
                None
            )
            .unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::FleetStateUnproven,
            }
        );
        let probe_only = observed_script(
            "herdr-edge-mac",
            HealthRecognition::HistoricalV105Published,
            SecretInventory::Names(vec![
                TEMP_OPERATOR_SECRET.to_owned(),
                TEMP_OPERATOR_EXPIRY_SECRET.to_owned(),
            ]),
            true,
        );
        assert_eq!(
            secret_disposition(&probe_only.secrets),
            SecretDisposition::ProbeCredentialOnly
        );
        assert_eq!(
            classify_fleet(
                std::slice::from_ref(&probe_only),
                true,
                "herdr-edge-mac",
                None
            )
            .unwrap(),
            FleetClassification::RecoverableUnenrolled {
                worker_name: "herdr-edge-mac".to_owned(),
            }
        );
        let link_admitted = observed_script(
            "herdr-edge-mac",
            HealthRecognition::LinkAdmitted,
            SecretInventory::Names(Vec::new()),
            true,
        );
        assert_eq!(
            classify_fleet(
                std::slice::from_ref(&link_admitted),
                true,
                "herdr-edge-mac",
                None
            )
            .unwrap(),
            FleetClassification::RecoverableUnenrolled {
                worker_name: "herdr-edge-mac".to_owned(),
            }
        );
    }

    #[test]
    fn healthy_worker_with_fleet_secret_stays_on_the_pairing_path() {
        let fleet = observed_script(
            "herdr-edge-mac",
            HealthRecognition::HistoricalV105Published,
            SecretInventory::Names(vec![PAIRING_PEPPER_SECRET.to_owned()]),
            true,
        );
        assert_eq!(
            classify_fleet(std::slice::from_ref(&fleet), true, "herdr-edge-mac", None).unwrap(),
            FleetClassification::ExistingFleet {
                worker_name: "herdr-edge-mac".to_owned(),
            }
        );
        assert_eq!(
            recovery_mutation_stage(RegistryProof::NotEmpty, true),
            "operator-probe-only"
        );
        assert!(!recovery_upgrade_secret_names_allowed(&[
            PAIRING_PEPPER_SECRET.to_owned()
        ]));
    }

    #[test]
    fn unreadable_secret_inventory_fails_closed_without_enrollment() {
        let unknown = observed_script(
            "herdr-edge-mac",
            HealthRecognition::LinkAdmitted,
            SecretInventory::Unreadable,
            false,
        );
        assert_eq!(
            classify_fleet(std::slice::from_ref(&unknown), true, "herdr-edge-mac", None).unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::FleetStateUnproven,
            }
        );
        assert_eq!(
            secret_disposition(&SecretInventory::NotRead),
            SecretDisposition::Unproven
        );
        assert_eq!(
            secret_disposition(&SecretInventory::Names(vec!["CUSTOM_TOKEN".to_owned()])),
            SecretDisposition::Unproven
        );
        assert_eq!(registry_proof(Err(())), RegistryProof::Unproven);
        assert_eq!(
            recovery_mutation_stage(RegistryProof::Unproven, true),
            "operator-probe-only"
        );
    }

    #[test]
    fn registry_must_be_empty_before_upgrade_or_enrollment() {
        assert_eq!(registry_proof(Ok(0)), RegistryProof::Empty);
        assert_eq!(registry_proof(Ok(2)), RegistryProof::NotEmpty);
        assert_eq!(
            recovery_mutation_stage(RegistryProof::Empty, true),
            "strict-inherit-upgrade"
        );
        assert_eq!(
            recovery_mutation_stage(RegistryProof::Empty, false),
            "enroll-existing-script"
        );
        assert!(recovery_upgrade_secret_names_allowed(&[]));
        assert!(recovery_upgrade_secret_names_allowed(&[
            TEMP_OPERATOR_SECRET.to_owned(),
            TEMP_OPERATOR_EXPIRY_SECRET.to_owned(),
        ]));
        assert!(!recovery_upgrade_secret_names_allowed(&[
            TEMP_OPERATOR_SECRET.to_owned(),
            PAIRING_PEPPER_SECRET.to_owned(),
        ]));
        assert!(!is_probe_operator_secret(PAIRING_PEPPER_SECRET));
    }

    #[test]
    fn published_v105_health_is_not_treated_as_unowned_or_link_admitted() {
        let payload = historical_v105_health("herdr-edge-mac");
        assert_eq!(
            recognize_published_health(&payload, "herdr-edge-mac"),
            HealthRecognition::HistoricalV105Published
        );
        assert_eq!(
            recognize_published_health(&payload, "herdr-edge-other"),
            HealthRecognition::Unrecognized
        );
        let mut wrong_hash = payload.clone();
        wrong_hash["currentRuntimeContractHash"] = json!("sha256:not-the-v105-contract");
        assert_eq!(
            recognize_published_health(&wrong_hash, "herdr-edge-mac"),
            HealthRecognition::Unrecognized
        );
        let admitted = json!({
            "ok": true,
            "service": "herdr-edge-mac",
            "edgeVersion": "1.1.0",
            "currentRuntimeContractEpoch": crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
            "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH
        });
        assert_eq!(
            recognize_published_health(&admitted, "herdr-edge-mac"),
            HealthRecognition::LinkAdmitted
        );
        let origin = "https://herdr-edge-mac.example.workers.dev";
        assert!(proven_unenrolled_bootstrap_identity(
            &bootstrap_settings("herdr-edge-mac", origin, "1.0.5"),
            "herdr-edge-mac",
            origin,
            Some("1.0.5"),
        ));
        let mut owned = bootstrap_settings("herdr-edge-mac", origin, "1.0.5");
        owned["bindings"].as_array_mut().unwrap().push(
            json!({"type": "plain_text", "name": "DEFAULT_WORKSTATION_ID", "text": "dev_01"}),
        );
        assert!(!proven_unenrolled_bootstrap_identity(
            &owned,
            "herdr-edge-mac",
            origin,
            Some("1.0.5"),
        ));
        assert!(!proven_unenrolled_bootstrap_identity(
            &bootstrap_settings("herdr-edge-mac", origin, "1.0.5"),
            "herdr-edge-mac",
            origin,
            Some("9.9.9"),
        ));
    }

    #[test]
    fn another_unproven_herdr_worker_blocks_empty_target_recovery() {
        let target = observed_script(
            "herdr-edge-mac",
            HealthRecognition::LinkAdmitted,
            SecretInventory::Names(Vec::new()),
            true,
        );
        let other = observed_script(
            "herdr-edge-other",
            HealthRecognition::LinkAdmitted,
            SecretInventory::Unreadable,
            false,
        );
        assert_eq!(
            classify_fleet(&[target.clone(), other], true, "herdr-edge-mac", None).unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::FleetStateUnproven,
            }
        );
        let unrecognized = observed_script(
            "herdr-edge-other",
            HealthRecognition::Unrecognized,
            SecretInventory::NotRead,
            false,
        );
        assert_eq!(
            classify_fleet(&[target, unrecognized], true, "herdr-edge-mac", None).unwrap(),
            FleetClassification::AmbiguousTarget {
                reason: AmbiguousFleetReason::FleetStateUnproven,
            }
        );
    }

    #[test]
    fn under_scoped_token_failure_cannot_open_mutation_gate() {
        let gate = MutationGate::default();
        let preflight: Result<(), String> =
            Err("Cloudflare API HTTP 403: missing Workers Scripts -> Edit permission".to_owned());
        assert!(preflight.is_err());
        assert!(gate.require("deploy Worker").is_err());
    }

    #[test]
    fn fresh_account_missing_workers_subdomain_is_createable_state() {
        let missing = json!({
            "success": false,
            "errors": [{
                "code": 10007,
                "message": "You do not have a workers.dev subdomain."
            }],
            "result": null
        });
        assert!(workers_subdomain_is_absent(
            reqwest::StatusCode::NOT_FOUND,
            &missing
        ));

        let forbidden = json!({
            "success": false,
            "errors": [{"code": 10000, "message": "Authentication error"}],
            "result": null
        });
        assert!(!workers_subdomain_is_absent(
            reqwest::StatusCode::FORBIDDEN,
            &forbidden
        ));
    }

    #[test]
    fn temporary_operator_delete_failure_is_terminal_and_ttl_is_bounded() {
        let names = vec![
            TEMP_OPERATOR_SECRET.to_owned(),
            TEMP_OPERATOR_EXPIRY_SECRET.to_owned(),
        ];
        let error = remove_temporary_operator(
            |name| {
                if name == TEMP_OPERATOR_SECRET {
                    Err("simulated Cloudflare delete failure".to_owned())
                } else {
                    Ok(())
                }
            },
            || Ok(names.clone()),
        )
        .unwrap_err();
        assert!(error.contains("NOT complete"));
        assert!(error.contains("bounded TTL"));
        let now = now_ms();
        let expiry = temporary_operator_expiry_ms();
        assert!(expiry > now);
        assert!(expiry.saturating_sub(now) <= TEMP_OPERATOR_TTL.as_millis() as u64 + 1_000);
    }

    #[test]
    fn journal_serialization_contains_no_secret_fields() {
        let journal = BootstrapJournal::new(
            "a".repeat(40),
            "0.4.6".to_owned(),
            "1234567890abcdef".to_owned(),
            "herdr-edge-mac".to_owned(),
        );
        let text = serde_json::to_string(&journal).unwrap();
        for forbidden in [
            "token",
            "secret",
            "pairing_code",
            "bearer",
            "LINK_SHARED_SECRET",
        ] {
            assert!(
                !text.contains(forbidden),
                "journal leaked forbidden field marker: {forbidden}"
            );
        }
    }

    #[test]
    fn credentials_are_redacted_from_debug_output_logs_status_and_journal() {
        let access_literal = "cf_access_012345678901234567890123456789";
        let refresh_literal = "cf_refresh_012345678901234567890123456789";
        let access = SecretBytes::from_string(access_literal.to_owned()).unwrap();
        let refresh = SecretBytes::from_string(refresh_literal.to_owned()).unwrap();

        let debug = format!("{access:?} {refresh:?}");
        assert!(!debug.contains(access_literal));
        assert!(!debug.contains(refresh_literal));

        let output = sanitize_error(
            &format!("request failed Authorization: Bearer {access_literal}"),
            &access,
        );
        assert!(!output.contains(access_literal));

        let log = crate::runtime_meta::redact_command_summary(&format!(
            "cloudflare worker upload --token {access_literal}"
        ));
        assert!(!log.contains(access_literal));

        let status = crate::status::sanitize_probe_token(&format!("Bearer {refresh_literal}"));
        assert!(!status.contains(refresh_literal));

        let journal = BootstrapJournal::new(
            "a".repeat(40),
            "0.4.6".to_owned(),
            "1234567890abcdef".to_owned(),
            "herdr-edge-mac".to_owned(),
        );
        let journal_text = serde_json::to_string(&journal).unwrap();
        assert!(!journal_text.contains(access_literal));
        assert!(!journal_text.contains(refresh_literal));
    }

    #[test]
    fn sanitizer_removes_exact_cloudflare_credential() {
        let secret = SecretBytes::from_string("012345678901234567890123456789".to_owned()).unwrap();
        let raw = format!(
            "request failed Authorization: Bearer {} --token {}",
            secret.expose().unwrap(),
            secret.expose().unwrap()
        );
        let sanitized = sanitize_error(&raw, &secret);
        assert!(!sanitized.contains(secret.expose().unwrap()));
    }

    #[test]
    fn direct_upload_metadata_is_core_only_and_has_no_fake_workstation() {
        let metadata = worker_upload_metadata(
            "herdr-edge-mac",
            "https://herdr-edge-mac.example.workers.dev",
            "0.4.6",
            true,
        )
        .unwrap();
        assert_eq!(
            metadata.get("main_module").and_then(Value::as_str),
            Some(EDGE_MAIN_MODULE)
        );
        let text = metadata.to_string();
        assert!(!text.contains("DEFAULT_WORKSTATION_ID"));
        assert!(!text.contains("ARTIFACT_BUCKET"));
        assert!(text.contains("WORKSTATION_DO"));
        assert!(text.contains("OAUTH_STORE_DO"));
        assert!(text.contains("DEVICE_REGISTRY_DO"));
        assert!(text.contains("\"EDGE_VERSION\",\"text\":\"0.4.6\""));
        assert_eq!(
            metadata
                .pointer("/migrations/new_tag")
                .and_then(Value::as_str),
            Some("v3")
        );
    }

    #[test]
    fn existing_worker_direct_upload_does_not_repeat_migrations() {
        let metadata = worker_upload_metadata(
            "herdr-edge-mac",
            "https://herdr-edge-mac.example.workers.dev",
            "0.4.6",
            false,
        )
        .unwrap();
        assert!(metadata.get("migrations").is_none());
    }

    #[test]
    fn worker_update_preserves_optional_r2_and_custom_oauth_origin_without_migrations() {
        let settings = json!({
            "bindings": [
                {"type": "durable_object_namespace", "name": "WORKSTATION_DO", "class_name": "WorkstationDO"},
                {"type": "durable_object_namespace", "name": "OAUTH_STORE_DO", "class_name": "OAuthStoreDO"},
                {"type": "durable_object_namespace", "name": "DEVICE_REGISTRY_DO", "class_name": "DeviceRegistryDO"},
                {"type": "plain_text", "name": "EDGE_ENV", "text": "prod"},
                {"type": "plain_text", "name": "EDGE_PROJECT", "text": "herdr-edge-mac"},
                {"type": "plain_text", "name": "EDGE_VERSION", "text": "0.4.8"},
                {"type": "plain_text", "name": "OAUTH_ISSUER", "text": "https://mcp.example.com"},
                {"type": "secret_text", "name": "LINK_SHARED_SECRET"},
                {"type": "r2_bucket", "name": "ARTIFACT_BUCKET", "bucket_name": "herdr-user-artifacts", "jurisdiction": "eu"}
            ],
            "compatibility_flags": ["nodejs_compat"]
        });
        validate_existing_worker_settings(
            &settings,
            "herdr-edge-mac",
            "https://mcp.example.com",
            "0.4.8",
            &LegacyWorkerExpectation::default(),
        )
        .unwrap();
        let metadata = worker_update_metadata(
            "herdr-edge-mac",
            "https://mcp.example.com",
            None,
            "1.0.0",
            &settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap();
        assert!(metadata.get("migrations").is_none());
        assert_eq!(
            metadata
                .get("compatibility_flags")
                .and_then(Value::as_array)
                .unwrap(),
            &vec![json!("nodejs_compat")]
        );
        let bindings = metadata.get("bindings").and_then(Value::as_array).unwrap();
        assert!(bindings.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("ARTIFACT_BUCKET")
                && binding.get("type").and_then(Value::as_str) == Some("inherit")
        }));
        assert!(bindings.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("OAUTH_ISSUER")
                && binding.get("text").and_then(Value::as_str) == Some("https://mcp.example.com")
        }));
        assert!(bindings.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("LINK_SHARED_SECRET")
                && binding.get("type").and_then(Value::as_str) == Some("inherit")
                && binding.get("text").is_none()
        }));
    }

    #[test]
    fn worker_update_requires_selected_script_settings_to_match_public_identity() {
        let settings = json!({
            "bindings": [
                {"type": "durable_object_namespace", "name": "WORKSTATION_DO", "class_name": "WorkstationDO"},
                {"type": "durable_object_namespace", "name": "OAUTH_STORE_DO", "class_name": "OAuthStoreDO"},
                {"type": "durable_object_namespace", "name": "DEVICE_REGISTRY_DO", "class_name": "DeviceRegistryDO"},
                {"type": "plain_text", "name": "EDGE_ENV", "text": "prod"},
                {"type": "plain_text", "name": "EDGE_PROJECT", "text": "herdr-edge-mac"},
                {"type": "plain_text", "name": "EDGE_VERSION", "text": "0.4.8"},
                {"type": "plain_text", "name": "OAUTH_ISSUER", "text": "https://other.example.com"}
            ]
        });
        let error = validate_existing_worker_settings(
            &settings,
            "herdr-edge-mac",
            "https://mcp.example.com",
            "0.4.8",
            &LegacyWorkerExpectation::default(),
        )
        .unwrap_err();
        assert!(error.contains("OAUTH_ISSUER"));
        assert!(error.contains("no mutation"));

        // A pre-1.0 custom-domain Worker may keep its canonical workers.dev
        // OAuth identity, but only as a bounded alias proven against the exact
        // account subdomain + script. The canonical custom domain stays the
        // uploaded OAUTH_ISSUER; the proven identity rides along as a separate
        // OAUTH_LEGACY_ISSUER binding.
        let custom_origin = "https://mcp.example.com";
        let legacy_issuer = "https://herdr-edge-cyandemacbook-air-local.herdr-6a888316.workers.dev";
        assert_eq!(
            canonical_workers_dev_origin(LEGACY_SCRIPT, "herdr-6a888316").unwrap(),
            legacy_issuer
        );
        assert_ne!(
            canonical_workers_dev_origin("herdr-edge-other", "herdr-6a888316").unwrap(),
            legacy_issuer
        );
        assert!(canonical_workers_dev_origin("bad/name", "herdr-6a888316").is_err());
        assert!(canonical_workers_dev_origin(LEGACY_SCRIPT, "bad.subdomain").is_err());

        let mut legacy_settings = legacy_template_settings("my-workstation");
        for binding in legacy_settings["bindings"].as_array_mut().unwrap() {
            if binding.get("name").and_then(Value::as_str) == Some("OAUTH_ISSUER") {
                binding["text"] = json!(legacy_issuer);
            }
        }
        validate_existing_worker_settings(
            &legacy_settings,
            LEGACY_SCRIPT,
            custom_origin,
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: true,
                enrolled_fleet_member: false,
                default_workstation_id: Some("my-workstation"),
                oauth_issuer: Some(legacy_issuer),
            },
        )
        .unwrap();
        let metadata = worker_update_metadata(
            LEGACY_SCRIPT,
            custom_origin,
            Some(legacy_issuer),
            "1.0.3",
            &legacy_settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap();
        let uploaded = metadata["bindings"].as_array().unwrap();
        assert!(uploaded.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("OAUTH_ISSUER")
                && binding.get("text").and_then(Value::as_str) == Some(custom_origin)
        }));
        assert!(uploaded.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("OAUTH_LEGACY_ISSUER")
                && binding.get("text").and_then(Value::as_str) == Some(legacy_issuer)
        }));

        // An OAUTH_ISSUER that is neither the configured custom domain nor the
        // exact proven workers.dev identity is refused outright.
        let foreign = "https://herdr-edge-other.herdr-6a888316.workers.dev";
        for binding in legacy_settings["bindings"].as_array_mut().unwrap() {
            if binding.get("name").and_then(Value::as_str) == Some("OAUTH_ISSUER") {
                binding["text"] = json!(foreign);
            }
        }
        let error = validate_existing_worker_settings(
            &legacy_settings,
            LEGACY_SCRIPT,
            custom_origin,
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: true,
                enrolled_fleet_member: false,
                default_workstation_id: Some("my-workstation"),
                oauth_issuer: Some(legacy_issuer),
            },
        )
        .unwrap_err();
        assert!(error.contains("OAUTH_ISSUER"));
        assert!(error.contains("no mutation"));

        // A stale OAUTH_LEGACY_ISSUER that disagrees with the proven alias, and
        // a shape-valid alias with no Cloudflare proof, must both fail closed
        // rather than be preserved across an update.
        for binding in legacy_settings["bindings"].as_array_mut().unwrap() {
            if binding.get("name").and_then(Value::as_str) == Some("OAUTH_ISSUER") {
                binding["text"] = json!(custom_origin);
            }
        }
        legacy_settings["bindings"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "plain_text", "name": "OAUTH_LEGACY_ISSUER", "text": foreign}));
        let error = worker_update_metadata(
            LEGACY_SCRIPT,
            custom_origin,
            Some(legacy_issuer),
            "1.0.3",
            &legacy_settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap_err();
        assert!(error.contains("OAUTH_LEGACY_ISSUER"));
        assert!(error.contains("no mutation"));

        legacy_settings["bindings"].as_array_mut().unwrap().pop();
        legacy_settings["bindings"].as_array_mut().unwrap().push(
            json!({"type": "plain_text", "name": "OAUTH_LEGACY_ISSUER", "text": legacy_issuer}),
        );
        let error = worker_update_metadata(
            LEGACY_SCRIPT,
            custom_origin,
            None,
            "1.0.3",
            &legacy_settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap_err();
        assert!(error.contains("OAUTH_LEGACY_ISSUER"));
        assert!(error.contains("no mutation"));
    }

    #[test]
    fn worker_update_refuses_unknown_non_secret_binding() {
        let settings = json!({
            "bindings": [
                {"type": "plain_text", "name": "EDGE_ENV", "text": "prod"},
                {"type": "kv_namespace", "name": "USER_CUSTOM_BINDING", "namespace_id": "abc"}
            ]
        });
        let error = worker_update_metadata(
            "herdr-edge-mac",
            "https://mcp.example.com",
            None,
            "1.0.0",
            &settings,
            &[],
        )
        .unwrap_err();
        assert!(error.contains("USER_CUSTOM_BINDING"));
        assert!(error.contains("refusing"));
    }

    /// Real `/health` of a field Worker deployed from the 0.4.x wrangler user
    /// template (renamed script, generic `EDGE_PROJECT`, frozen epoch-2 view).
    fn legacy_template_health() -> Value {
        json!({
            "ok": true,
            "service": "herdr-edge",
            "stage": "prod",
            "edgeVersion": "0.1.0",
            "edgeEnv": "prod",
            "contractEpoch": 3,
            "contractHash": "sha256:b8b4e5d13ccb3a1a7ab0c2e9ccfa913c076d0e1cd978cfe544d1261ea2509071",
            "runtimeContractEpoch": 2,
            "runtimeContractHash": crate::link::daemon::LEGACY_EPOCH2_CONTRACT_HASH,
            "timestampMs": 1790223193902u64
        })
    }

    const LEGACY_ORIGIN: &str =
        "https://herdr-edge-cyandemacbook-air-local.herdr-6a888316.workers.dev";
    const LEGACY_SCRIPT: &str = "herdr-edge-cyandemacbook-air-local";

    fn legacy_template_settings(default_workstation: &str) -> Value {
        json!({
            "bindings": [
                {"type": "durable_object_namespace", "name": "WORKSTATION_DO", "class_name": "WorkstationDO"},
                {"type": "durable_object_namespace", "name": "OAUTH_STORE_DO", "class_name": "OAuthStoreDO"},
                {"type": "durable_object_namespace", "name": "DEVICE_REGISTRY_DO", "class_name": "DeviceRegistryDO"},
                {"type": "plain_text", "name": "EDGE_ENV", "text": "prod"},
                {"type": "plain_text", "name": "EDGE_PROJECT", "text": "herdr-edge"},
                {"type": "plain_text", "name": "EDGE_VERSION", "text": "0.1.0"},
                {"type": "plain_text", "name": "DEFAULT_WORKSTATION_ID", "text": default_workstation},
                {"type": "plain_text", "name": "OAUTH_ISSUER", "text": LEGACY_ORIGIN},
                {"type": "secret_text", "name": "LINK_SHARED_SECRET"}
            ]
        })
    }

    #[test]
    fn legacy_template_health_names_the_script_from_its_workers_dev_origin() {
        let payload = legacy_template_health();
        let identity = resolve_worker_service_identity(&payload, LEGACY_ORIGIN).unwrap();
        assert_eq!(identity.script_name, LEGACY_SCRIPT);
        assert!(identity.legacy_generic_project);
        assert!(!identity.legacy_custom_domain);
        validate_edge_transport_payload(&payload, LEGACY_ORIGIN).unwrap();
    }

    #[test]
    fn legacy_generic_identity_on_custom_domain_requires_cloudflare_resolution() {
        let identity =
            resolve_worker_service_identity(&legacy_template_health(), "https://mcp.example.com")
                .unwrap();
        assert_eq!(identity.script_name, LEGACY_GENERIC_WORKER_SERVICE);
        assert!(identity.legacy_generic_project);
        assert!(identity.legacy_custom_domain);
        validate_edge_transport_payload(&legacy_template_health(), "https://mcp.example.com")
            .unwrap();
    }

    #[test]
    fn custom_domain_worker_selection_requires_one_exact_account_mapping() {
        let account = |id: &str| Account {
            id: id.to_owned(),
            name: format!("account-{id}"),
        };
        let one = choose_unique_legacy_custom_domain_match(
            vec![(account("a1"), "herdr-edge-cyan".to_owned())],
            "mcp.example.com",
            None,
        )
        .unwrap();
        assert_eq!(one.0.id, "a1");
        assert_eq!(one.1, "herdr-edge-cyan");

        let none = choose_unique_legacy_custom_domain_match(Vec::new(), "mcp.example.com", None)
            .unwrap_err();
        assert!(none.contains("no accessible Cloudflare account"));
        assert!(none.contains("no mutation"));

        let ambiguous = choose_unique_legacy_custom_domain_match(
            vec![
                (account("a1"), "herdr-edge-cyan".to_owned()),
                (account("a2"), "herdr-edge-other".to_owned()),
            ],
            "mcp.example.com",
            None,
        )
        .unwrap_err();
        assert!(ambiguous.contains("2 accessible Cloudflare accounts"));

        let wrong_selected = choose_unique_legacy_custom_domain_match(
            vec![(account("a1"), "herdr-edge-cyan".to_owned())],
            "mcp.example.com",
            Some("a2"),
        )
        .unwrap_err();
        assert!(wrong_selected.contains("CLOUDFLARE_ACCOUNT_ID"));
        assert!(wrong_selected.contains("no mutation"));
    }

    #[test]
    fn modern_worker_identity_rules_are_unchanged() {
        let origin = "https://herdr-edge-mac.example.workers.dev";
        let mut payload = legacy_template_health();
        payload["service"] = json!("herdr-edge-mac");
        let identity = resolve_worker_service_identity(&payload, origin).unwrap();
        assert_eq!(identity.script_name, "herdr-edge-mac");
        assert!(!identity.legacy_generic_project);
        assert!(!identity.legacy_custom_domain);

        payload["service"] = json!("herdr-edge-other");
        assert!(
            resolve_worker_service_identity(&payload, origin)
                .unwrap_err()
                .contains("does not match Worker origin")
        );
        payload["service"] = json!("some-other-worker");
        assert!(
            resolve_worker_service_identity(&payload, "https://mcp.example.com")
                .unwrap_err()
                .contains("is not a Herdr Worker")
        );
    }

    #[test]
    fn legacy_template_worker_updates_in_place_keeping_its_default_workstation() {
        let settings = legacy_template_settings("my-workstation");
        validate_existing_worker_settings(
            &settings,
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: true,
                enrolled_fleet_member: false,
                default_workstation_id: Some("my-workstation"),
                oauth_issuer: None,
            },
        )
        .unwrap();
        let metadata = worker_update_metadata(
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            None,
            "1.0.3",
            &settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap();
        let bindings = metadata.get("bindings").and_then(Value::as_array).unwrap();
        let plain = |name: &str| {
            bindings
                .iter()
                .filter(|binding| {
                    binding.get("type").and_then(Value::as_str) == Some("plain_text")
                        && binding.get("name").and_then(Value::as_str) == Some(name)
                })
                .filter_map(|binding| binding.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
        };
        // Legacy single-device auth survives byte-for-byte, exactly once.
        assert_eq!(plain("DEFAULT_WORKSTATION_ID"), vec!["my-workstation"]);
        // The Worker converges to the standard 1.x identity after the update.
        assert_eq!(plain("EDGE_PROJECT"), vec![LEGACY_SCRIPT]);
        assert_eq!(plain("EDGE_VERSION"), vec!["1.0.3"]);
        assert_eq!(plain("OAUTH_ISSUER"), vec![LEGACY_ORIGIN]);
        assert!(bindings.iter().any(|binding| {
            binding.get("name").and_then(Value::as_str) == Some("LINK_SHARED_SECRET")
                && binding.get("type").and_then(Value::as_str) == Some("inherit")
        }));
        assert!(metadata.get("migrations").is_none());
    }

    #[test]
    fn legacy_update_refuses_a_computer_that_is_not_the_default_workstation() {
        let error = validate_existing_worker_settings(
            &legacy_template_settings("my-workstation"),
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: true,
                enrolled_fleet_member: false,
                default_workstation_id: Some("another-workstation"),
                oauth_issuer: None,
            },
        )
        .unwrap_err();
        assert!(error.contains("legacy default workstation"));
        assert!(error.contains("no mutation"));
    }

    #[test]
    fn legacy_update_refuses_a_non_enrolled_computer_when_worker_has_no_default() {
        let mut settings = legacy_template_settings("my-workstation");
        settings["bindings"]
            .as_array_mut()
            .unwrap()
            .retain(|binding| binding["name"] != "DEFAULT_WORKSTATION_ID");
        let error = validate_existing_worker_settings(
            &settings,
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: true,
                enrolled_fleet_member: false,
                default_workstation_id: Some("my-workstation"),
                oauth_issuer: None,
            },
        )
        .unwrap_err();
        assert!(error.contains("legacy default workstation"));
    }

    #[test]
    fn enrolled_fleet_member_updates_modern_worker_keeping_legacy_default_workstation() {
        let mut settings = legacy_template_settings("prod-real-runtime");
        for binding in settings["bindings"].as_array_mut().unwrap() {
            if binding["name"] == "EDGE_PROJECT" {
                binding["text"] = json!("herdr-edge-prod");
            }
            if binding["name"] == "OAUTH_ISSUER" {
                binding["text"] = json!("https://herdr-mcp.agentforme.cc.cd");
            }
        }
        validate_existing_worker_settings(
            &settings,
            "herdr-edge-prod",
            "https://herdr-mcp.agentforme.cc.cd",
            "0.1.0",
            &LegacyWorkerExpectation {
                generic_project: false,
                enrolled_fleet_member: true,
                default_workstation_id: None,
                oauth_issuer: None,
            },
        )
        .unwrap();
        let metadata = worker_update_metadata(
            "herdr-edge-prod",
            "https://herdr-mcp.agentforme.cc.cd",
            None,
            "1.1.0",
            &settings,
            &["LINK_SHARED_SECRET".to_owned()],
        )
        .unwrap();
        let bindings = metadata.get("bindings").and_then(Value::as_array).unwrap();
        assert!(bindings.iter().any(|binding| {
            binding.get("type").and_then(Value::as_str) == Some("plain_text")
                && binding.get("name").and_then(Value::as_str) == Some("DEFAULT_WORKSTATION_ID")
                && binding.get("text").and_then(Value::as_str) == Some("prod-real-runtime")
        }));
        assert!(bindings.iter().any(|binding| {
            binding.get("type").and_then(Value::as_str) == Some("plain_text")
                && binding.get("name").and_then(Value::as_str) == Some("EDGE_VERSION")
                && binding.get("text").and_then(Value::as_str) == Some("1.1.0")
        }));
    }

    #[test]
    fn modern_worker_refuses_legacy_default_workstation_without_proof() {
        let mut settings = legacy_template_settings("my-workstation");
        for binding in settings["bindings"].as_array_mut().unwrap() {
            if binding["name"] == "EDGE_PROJECT" {
                binding["text"] = json!(LEGACY_SCRIPT);
            }
        }
        let error = validate_existing_worker_settings(
            &settings,
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            "0.1.0",
            &LegacyWorkerExpectation::default(),
        )
        .unwrap_err();
        assert!(error.contains("DEFAULT_WORKSTATION_ID"));
        assert!(error.contains("no mutation"));
    }

    #[test]
    fn generic_legacy_project_is_accepted_only_when_health_proved_it() {
        let error = validate_existing_worker_settings(
            &legacy_template_settings("my-workstation"),
            LEGACY_SCRIPT,
            LEGACY_ORIGIN,
            "0.1.0",
            &LegacyWorkerExpectation::default(),
        )
        .unwrap_err();
        assert!(error.contains("EDGE_PROJECT"));
    }

    #[test]
    fn worker_update_refuses_invalid_or_duplicate_default_workstation() {
        let mut invalid = legacy_template_settings("bad/id");
        assert!(
            validate_existing_worker_settings(
                &invalid,
                LEGACY_SCRIPT,
                LEGACY_ORIGIN,
                "0.1.0",
                &LegacyWorkerExpectation {
                    generic_project: true,
                    enrolled_fleet_member: false,
                    default_workstation_id: None,
                    oauth_issuer: None,
                },
            )
            .unwrap_err()
            .contains("DEFAULT_WORKSTATION_ID is invalid")
        );
        assert!(
            worker_update_metadata(LEGACY_SCRIPT, LEGACY_ORIGIN, None, "1.0.3", &invalid, &[])
                .unwrap_err()
                .contains("DEFAULT_WORKSTATION_ID")
        );

        invalid = legacy_template_settings("my-workstation");
        invalid["bindings"].as_array_mut().unwrap().push(
            json!({"type": "plain_text", "name": "DEFAULT_WORKSTATION_ID", "text": "second"}),
        );
        assert!(
            worker_update_metadata(LEGACY_SCRIPT, LEGACY_ORIGIN, None, "1.0.3", &invalid, &[])
                .unwrap_err()
                .contains("more than one")
        );
    }

    #[test]
    fn worker_update_readback_waits_only_for_same_identity_stale_version() {
        let previous = ExistingWorkerStatus {
            edge_origin: "https://herdr-edge-mac.example.workers.dev".to_owned(),
            worker_name: "herdr-edge-mac".to_owned(),
            edge_version: "1.0.0-alpha.8".to_owned(),
            target_version: "1.0.0-alpha.9".to_owned(),
            legacy_generic_project: false,
            legacy_custom_domain: false,
        };
        let stale = previous.clone();
        assert!(!worker_update_readback_converged(&previous, &stale, "1.0.0-alpha.9").unwrap());

        let mut converged = previous.clone();
        converged.edge_version = "1.0.0-alpha.9".to_owned();
        assert!(worker_update_readback_converged(&previous, &converged, "1.0.0-alpha.9").unwrap());

        let mut wrong_worker = stale.clone();
        wrong_worker.worker_name = "herdr-edge-other".to_owned();
        assert!(
            worker_update_readback_converged(&previous, &wrong_worker, "1.0.0-alpha.9")
                .unwrap_err()
                .contains("changed Worker/public origin identity")
        );

        let mut unexpected = stale;
        unexpected.edge_version = "1.0.0-alpha.7".to_owned();
        assert!(
            worker_update_readback_converged(&previous, &unexpected, "1.0.0-alpha.9")
                .unwrap_err()
                .contains("unexpected Edge version")
        );
    }

    #[test]
    fn custom_domain_readback_accepts_only_the_proven_legacy_stale_identity() {
        let previous = ExistingWorkerStatus {
            edge_origin: "https://mcp.example.com".to_owned(),
            worker_name: "herdr-edge-cyan".to_owned(),
            edge_version: "0.1.0".to_owned(),
            target_version: "1.0.3".to_owned(),
            legacy_generic_project: true,
            legacy_custom_domain: true,
        };
        let stale = ExistingWorkerStatus {
            edge_origin: previous.edge_origin.clone(),
            worker_name: LEGACY_GENERIC_WORKER_SERVICE.to_owned(),
            edge_version: previous.edge_version.clone(),
            target_version: previous.target_version.clone(),
            legacy_generic_project: true,
            legacy_custom_domain: true,
        };
        assert!(!worker_update_readback_converged(&previous, &stale, "1.0.3").unwrap());

        let converged = ExistingWorkerStatus {
            edge_origin: previous.edge_origin.clone(),
            worker_name: previous.worker_name.clone(),
            edge_version: "1.0.3".to_owned(),
            target_version: "1.0.3".to_owned(),
            legacy_generic_project: false,
            legacy_custom_domain: false,
        };
        assert!(worker_update_readback_converged(&previous, &converged, "1.0.3").unwrap());

        let mut wrong = stale;
        wrong.worker_name = "other-worker".to_owned();
        assert!(
            worker_update_readback_converged(&previous, &wrong, "1.0.3")
                .unwrap_err()
                .contains("changed Worker/public origin identity")
        );
    }

    #[test]
    fn ordinary_worker_update_refuses_contract_migration() {
        let identity = crate::contract::identity().unwrap();
        let current = json!({
            "contract": {
                "epoch": identity.epoch,
                "hash": identity.hash,
                "tool_count": identity.tool_count,
            }
        });
        assert!(require_current_release_contract(&current).is_ok());
        let changed = json!({
            "contract": {
                "epoch": u64::from(identity.epoch) + 1,
                "hash": "sha256:other",
                "tool_count": identity.tool_count,
            }
        });
        let error = require_current_release_contract(&changed).unwrap_err();
        assert!(error.contains("explicit contract migration"));
    }

    #[test]
    fn worker_update_channel_allows_prod_and_explicit_dev_uat_bundle_only() {
        assert!(worker_update_channel_allowed("prod", false));
        assert!(worker_update_channel_allowed("prod", true));
        assert!(!worker_update_channel_allowed("dev", false));
        assert!(worker_update_channel_allowed("dev", true));
        assert!(!worker_update_channel_allowed("preview", true));
    }

    #[test]
    fn worker_update_auto_selects_only_a_unique_health_proven_account() {
        let account = Account {
            id: "0123456789abcdef0123456789abcdef".to_owned(),
            name: "Primary".to_owned(),
        };
        assert_eq!(
            choose_unique_worker_account(vec![account.clone()], "herdr-worker")
                .unwrap()
                .id,
            account.id
        );
        assert!(
            choose_unique_worker_account(Vec::new(), "herdr-worker")
                .unwrap_err()
                .contains("no accessible Cloudflare account")
        );
        assert!(
            choose_unique_worker_account(
                vec![
                    account.clone(),
                    Account {
                        id: "fedcba9876543210fedcba9876543210".to_owned(),
                        name: "Secondary".to_owned(),
                    },
                ],
                "herdr-worker",
            )
            .unwrap_err()
            .contains("set non-secret CLOUDFLARE_ACCOUNT_ID")
        );
    }

    #[test]
    fn worker_update_never_downgrades_or_guesses_legacy_versions() {
        assert!(ensure_worker_version_can_advance("0.4.8", "1.0.0").is_ok());
        assert!(ensure_worker_version_can_advance("1.0.0", "1.0.0").is_ok());
        assert!(
            ensure_worker_version_can_advance("1.1.0", "1.0.0")
                .unwrap_err()
                .contains("refusing Edge downgrade")
        );
        assert!(
            ensure_worker_version_can_advance("legacy", "1.0.0")
                .unwrap_err()
                .contains("not valid semver")
        );
    }

    #[test]
    fn existing_worker_upload_uses_strict_binding_inheritance() {
        let plain = worker_upload_url("1234567890abcdef", "herdr-edge-mac", false);
        assert!(!plain.contains("bindings_inherit"));
        let update = worker_upload_url("1234567890abcdef", "herdr-edge-mac", true);
        assert!(update.ends_with("?bindings_inherit=strict"));
    }

    #[test]
    fn oauth_client_and_scope_contract_matches_current_cloudflare_device_flow() {
        assert_eq!(CLOUDFLARE_CLIENT_ID, "54d11594-84e4-41aa-b438-e81b8fa78ee7");
        for scope in [
            "account:read",
            "user:read",
            "workers_scripts:write",
            "offline_access",
        ] {
            assert!(
                CLOUDFLARE_SCOPES
                    .split_whitespace()
                    .any(|candidate| candidate == scope)
            );
        }
        assert!(!CLOUDFLARE_SCOPES.contains("r2"));
    }

    #[test]
    fn token_shape_helper_is_strict_enough_for_fallback_prompt() {
        assert!(verify_api_token_shape("01234567890123456789"));
        assert!(!verify_api_token_shape("too-short"));
        assert!(!verify_api_token_shape("01234567890123456789 with-space"));
    }

    #[test]
    fn standard_edge_client_profile_preserves_main_defaults_while_pairing_profile_tightens_them() {
        let standard = EdgeClientProfile::standard();
        assert_eq!(standard.connect_timeout, None);
        assert_eq!(standard.request_timeout, HTTP_TIMEOUT);
        assert!(!standard.disable_redirects);
        assert!(standard.allow_system_fallbacks);

        let pairing_opts = PairingClientOptions::production();
        let pairing = EdgeClientProfile::pairing(&pairing_opts);
        assert_eq!(
            pairing.connect_timeout,
            Some(PAIRING_PREFLIGHT_CONNECT_TIMEOUT)
        );
        assert_eq!(pairing.request_timeout, HTTP_TIMEOUT);
        assert!(pairing.disable_redirects);
        assert!(pairing.allow_system_fallbacks);
    }
}
