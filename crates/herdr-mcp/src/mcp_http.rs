mod actuation;
mod tailnet;
pub(crate) use tailnet::TAILNET_WAIT_CLAMP_MS;
pub(crate) mod tailnet_attach;

use crate::browser_control;
use crate::exec_sessions::ExecRegistry;
#[cfg(unix)]
use crate::extension_ipc::{
    BoundedExtensionIpcListener, EXTENSION_IPC_FRAME_TIMEOUT, ExtensionIpcSocket,
};
use crate::herdr::HerdrClient;
use crate::mcp::{
    self, BrowserCallerAuthorization, BrowserCallerGrant, BrowserCallerSessionIdentity,
    BrowserMutationAdmission, BrowserPostconditionEvidence, PageAssistCallerGrant,
    RelayedSourceTurnEvidence, RuntimeContext,
};
use crate::paths::RuntimePaths;
use crate::prompt::PromptRegistry;
use crate::runtime_meta;
use crate::skill::SkillService;
use crate::state_cache::EventCache;
use crate::state_store::{
    BrowserDeliveryState, BrowserDispatchResultInput, BrowserEndpointConsentInput,
    BrowserEndpointRegistrationInput, BrowserProviderObservationInput,
    BrowserResourceObservationInput, ContinuityTurnInput, StateStore,
};
use actuation::BrowserActuationBroker;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, FromRequestParts, Query, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::stream;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::convert::Infallible;
use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_BROWSER_REGISTRY_REQUEST_BYTES: usize = 512 * 1024;
const MAX_BROWSER_RESULT_TEXT_BYTES: usize = 256 * 1024;
const MAX_BROWSER_ACTUATION_RESULT_BYTES: usize = 64 * 1024;
const MAX_TAILNET_SYNC_BODY_BYTES: usize = 256 * 1024;
/// Loopback-only private runtime route for Link to deliver raw Edge-signed
/// `ds1` revocation snapshots + Ed25519 public key sets (DG-1 option B).
/// Mounted ONLY on the loopback TCP router; never on `tailnet_router`,
/// `candidate_router` / trusted Unix extension IPC, relay, or `herdr_call`.
pub(crate) const TAILNET_PRIVATE_REVOCATION_SYNC_PATH: &str = "/internal/tailnet/revocation-sync";
/// Loopback-only private runtime route for Link to read the runtime's
/// verified tailnet listener/revocation state before calling Edge
/// `POST /devices/tailnet-binding` or on-demand refresh (DG-1 option B).
pub(crate) const TAILNET_PRIVATE_STATE_PATH: &str = "/internal/tailnet/state";
pub(crate) const CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH: &str =
    "/internal/cross-device/capabilities";
pub(crate) const CROSS_DEVICE_PRIVATE_DEVICES_PATH: &str = "/internal/cross-device/devices";
pub(crate) const CROSS_DEVICE_PRIVATE_RPC_PATH: &str = "/internal/cross-device/rpc";
pub(crate) const CROSS_DEVICE_PRIVATE_ATTACH_PATH: &str = "/internal/cross-device/attach-endpoint";

const CROSS_DEVICE_RPC_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const CROSS_DEVICE_ATTACH_MAX_BODY_BYTES: usize = 4096;

pub(crate) type CrossDevicePoolSlot =
    Arc<RwLock<Option<Arc<crate::cross_device_pool::CrossDevicePool>>>>;
const RUNTIME_GENERATION_HEADER: &str = "x-herdr-runtime-generation";
/// 1.2 S0: correlation id for one forwarded runtime request. The link copies the
/// Edge frame's `request_id` here; the runtime echoes it in the result envelope
/// and the structured activity record.
const REQUEST_ID_HEADER: &str = "x-herdr-request-id";
/// 1.2 S0: transport label the link declares for the frame it forwards.
const TRANSPORT_HEADER: &str = "x-herdr-transport";
const EDGE_WEBCHAT_CONTROL_GRANTS_HEADER: &str = "x-herdr-edge-webchat-control-grants";
const EDGE_WEBCHAT_AUTHORIZATION_HEADER: &str = "x-herdr-edge-webchat-authorization";
const EDGE_BROWSER_CALLER_SESSION_HEADER: &str = "x-herdr-edge-browser-caller-session";
const EDGE_PAGE_ASSIST_GRANTS_HEADER: &str = "x-herdr-edge-page-assist-grants";
const EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER: &str =
    "x-herdr-edge-caller-browser-on-other-device";
const EDGE_RELAYED_SOURCE_TURN_HEADER: &str = "x-herdr-edge-relayed-source-turn";
const EDGE_EXPECTED_RUNTIME_GENERATION_HEADER: &str = "x-herdr-edge-expected-runtime-generation";
/// Optional caller identity pins checked at `/mcp` ingress before dispatch;
/// advertised as `runtime_identity_fence.v1` in `server/discover`.
pub(crate) const EXPECTED_INSTANCE_HEADER: &str = "x-herdr-expected-instance";
pub(crate) const EXPECTED_RUNTIME_GENERATION_HEADER: &str = "x-herdr-expected-runtime-generation";
const LEASE_HOLDER_HEADER: &str = "x-herdr-lease-holder";
const LEASE_EPOCH_HEADER: &str = "x-herdr-lease-epoch";
const LEASE_TOKEN_HEADER: &str = "x-herdr-lease-token";
const MAX_EDGE_WEBCHAT_CONTROL_GRANTS_HEADER_BYTES: usize = 8 * 1024;
const MAX_EDGE_WEBCHAT_AUTHORIZATION_HEADER_BYTES: usize = 1024;
const MAX_EDGE_BROWSER_CALLER_SESSION_HEADER_BYTES: usize = 1024;
const MAX_EDGE_PAGE_ASSIST_GRANTS_HEADER_BYTES: usize = 8 * 1024;
const MAX_EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER_BYTES: usize = 16;
const MAX_EDGE_RELAYED_SOURCE_TURN_HEADER_BYTES: usize = 2048;
const MAX_LEASE_HEADER_BYTES: usize = 256;
/// Caller-context headers the Edge link attaches. Any one of them marks the
/// frame as relayed and arms the runtime-generation fence. The expected
/// generation header is not itself caller context.
const TRUSTED_EDGE_CONTEXT_HEADERS: &[&str] = &[
    EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
    EDGE_WEBCHAT_AUTHORIZATION_HEADER,
    EDGE_BROWSER_CALLER_SESSION_HEADER,
    EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER,
    EDGE_RELAYED_SOURCE_TURN_HEADER,
    EDGE_PAGE_ASSIST_GRANTS_HEADER,
];
const MAX_SESSIONS: usize = 1024;
const SESSION_TTL: Duration = Duration::from_secs(60 * 60);
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);
const MAX_MCP_ACTIVITY_RECORDS: usize = 2000;
const MAX_MCP_ACTIVITY_RESULTS: usize = 50;
const MAX_MCP_ACTIVITY_LOOKBACK_MS: u64 = 30 * 60_000;
static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);
/// #629: identifies one `/push/events` SSE stream in the lifecycle log so an
/// open/close pair can be matched without logging any stream content.
static NEXT_PUSH_STREAM: AtomicU64 = AtomicU64::new(0);

struct RequestCancellationOnDrop(Arc<AtomicBool>);

impl Drop for RequestCancellationOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

const SETTLED_AGENT_STATES: &[&str] = &["idle", "done", "blocked"];

#[derive(Clone, Default)]
struct SessionRegistry {
    inner: Arc<Mutex<HashMap<String, Instant>>>,
}

impl SessionRegistry {
    fn issue(&self, boot_id: &str) -> Option<String> {
        let id = new_session_id(boot_id);
        let Ok(mut sessions) = self.inner.lock() else {
            return None;
        };
        prune_sessions(&mut sessions);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(id, _)| id.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(id.clone(), Instant::now());
        Some(id)
    }

    fn contains_touch(&self, id: &str) -> bool {
        let Ok(mut sessions) = self.inner.lock() else {
            return false;
        };
        prune_sessions(&mut sessions);
        let Some(seen) = sessions.get_mut(id) else {
            return false;
        };
        *seen = Instant::now();
        true
    }

    fn remove(&self, id: &str) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(id))
            .is_some()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|sessions| sessions.len())
            .unwrap_or(0)
    }
}

fn prune_sessions(sessions: &mut HashMap<String, Instant>) {
    sessions.retain(|_, seen| seen.elapsed() <= SESSION_TTL);
}

fn new_session_id(boot_id: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let mut hash = Sha256::new();
    hash.update(boot_id.as_bytes());
    hash.update(std::process::id().to_le_bytes());
    hash.update(now.to_le_bytes());
    hash.update(sequence.to_le_bytes());
    let digest = hash.finalize();
    let token = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("ms_{token}")
}

#[derive(Debug, Clone)]
struct McpActivityRecord {
    at_ms: u64,
    tool: String,
    call: Option<String>,
    user_agent: String,
    status: u16,
    // 1.2 S0 observability: milliseconds, a transport label and a bounded
    // opaque correlation id only. Never params, file content or secrets.
    transport: &'static str,
    timing_ms: Value,
    request_id: Option<String>,
}

#[derive(Clone, Default)]
struct McpActivityRegistry {
    inner: Arc<Mutex<VecDeque<McpActivityRecord>>>,
}

impl McpActivityRegistry {
    fn record(&self, record: McpActivityRecord) {
        let Ok(mut records) = self.inner.lock() else {
            return;
        };
        records.push_back(record);
        while records.len() > MAX_MCP_ACTIVITY_RECORDS {
            records.pop_front();
        }
    }

    fn query(
        &self,
        since_ms: u64,
        until_ms: u64,
        ua_includes: &str,
    ) -> (usize, Vec<McpActivityRecord>) {
        let Ok(records) = self.inner.lock() else {
            return (0, vec![]);
        };
        let needle = ua_includes.to_ascii_lowercase();
        let hits = records
            .iter()
            .filter(|record| {
                record.at_ms >= since_ms
                    && record.at_ms <= until_ms
                    && (needle.is_empty()
                        || record
                            .user_agent
                            .to_ascii_lowercase()
                            .contains(needle.as_str()))
            })
            .cloned()
            .collect::<Vec<_>>();
        let count = hits.len();
        let tools = hits
            .into_iter()
            .rev()
            .take(MAX_MCP_ACTIVITY_RESULTS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        (count, tools)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().map(|records| records.len()).unwrap_or(0)
    }
}

#[derive(Clone)]
struct AppState {
    client: HerdrClient,
    cache: Arc<EventCache>,
    exec: ExecRegistry,
    prompt: PromptRegistry,
    skill: SkillService,
    state_store: Arc<Mutex<StateStore>>,
    sessions: SessionRegistry,
    activity: McpActivityRegistry,
    bearer_token: Arc<[u8]>,
    trusted_extension_ipc: bool,
    listen_port: u16,
    runtime_generation: Option<String>,
    local_device_id: Option<String>,
    browser_actuation: BrowserActuationBroker,
    browser_mutation_gate: Arc<RwLock<()>>,
    browser_mutation_admission: Arc<BrowserMutationAdmission>,
    /// #936: backend admitted once at candidate startup. Every later request
    /// must still resolve this selection or fail closed; the process is never
    /// re-admitted onto another backend.
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    /// #768: the config path and start-time overrides this process admitted, so
    /// request-time drift checks read the file the runtime actually started
    /// with rather than a later process-environment redirect.
    admitted_config: crate::runtime_adapter::AdmittedBackendConfig,
    /// Loopback-only verified tailnet listener state (exposed in `GET /health`).
    tailnet_status: Arc<RwLock<tailnet::TailnetRuntimeStatus>>,
    /// P1-1 single-host candidate live status (`None` for standalone `candidate`).
    host_status: Option<Arc<RwLock<crate::host::HostRuntimeStatus>>>,
    /// Monotonic count of `/mcp` JSON-RPC requests that produced a `result`.
    mcp_success_count: Arc<AtomicU64>,
    #[cfg(test)]
    dispatch_hang_gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
}

/// #768 Phase 2 slice 2b: the TUI-dependent background workers a candidate
/// builds. A `herdr-core` candidate constructs and starts none of them; Unix
/// `herdr-core` candidates are admitted in `candidate_startup` using this
/// isolated plan (non-Unix platforms and unresolved socket selections remain
/// refused).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CandidateWorkerPlan {
    /// Long-lived TUI snapshot/event-cursor worker (`EventCache::start`).
    pub tui_event_cache: bool,
    /// Exec sessions attach a TUI client for pane-backed sessions.
    pub tui_exec_client: bool,
    /// The agent-task tracker is woken by the TUI cache cursor.
    pub tui_prompt_tracker: bool,
    /// Work compaction reads the TUI cache.
    pub work_compactor: bool,
    /// Schema prewarm shells out to the Herdr TUI `api schema`.
    pub tui_schema_prewarm: bool,
}

impl CandidateWorkerPlan {
    pub(crate) fn for_backend(backend: crate::runtime_adapter::RuntimeBackend) -> Self {
        let tui = backend == crate::runtime_adapter::RuntimeBackend::Tui;
        Self {
            tui_event_cache: tui,
            tui_exec_client: tui,
            tui_prompt_tracker: tui,
            work_compactor: tui,
            tui_schema_prewarm: tui,
        }
    }

    #[cfg(test)]
    pub(crate) fn starts_tui_workers(&self) -> bool {
        self.tui_event_cache
            || self.tui_exec_client
            || self.tui_prompt_tracker
            || self.work_compactor
            || self.tui_schema_prewarm
    }
}

/// Build exactly the workers the plan allows. This is the only construction path
/// `serve_candidate` uses, so a test can prove the Core plan never touches a TUI
/// socket or starts a TUI tracker.
fn candidate_workers(
    plan: CandidateWorkerPlan,
    client: &HerdrClient,
    state_store: &Arc<Mutex<StateStore>>,
    exec_state_dir: &std::path::Path,
    admitted_core_socket: Option<std::path::PathBuf>,
    admitted_exec: Option<ExecRegistry>,
    admitted_prompt: Option<PromptRegistry>,
) -> Result<(Arc<EventCache>, ExecRegistry, PromptRegistry), String> {
    let cache = Arc::new(if plan.tui_event_cache {
        EventCache::start(client.clone())
    } else {
        EventCache::detached()
    });
    let exec = match admitted_exec {
        Some(exec) => exec,
        None => ExecRegistry::new_with_client(
            exec_state_dir.to_path_buf(),
            plan.tui_exec_client.then(|| client.clone()),
        )?,
    };
    let has_core_socket = admitted_core_socket.is_some();
    let prompt = match admitted_prompt {
        Some(prompt) => prompt,
        None => {
            if plan.tui_prompt_tracker {
                PromptRegistry::with_runtime_and_core_socket(
                    state_store.clone(),
                    cache.clone(),
                    client.clone(),
                    admitted_core_socket,
                )
            } else {
                PromptRegistry::with_store_only_and_core_socket(
                    state_store.clone(),
                    admitted_core_socket,
                )
            }
        }
    };
    // #1113 F1 & #1111: Core OSC 7501 observation and Core parent idle-gated
    // notification retries run independently of the TUI tracker in both
    // `tui` and `herdr-core` backends (bounded, non-reentrant, no-op when idle),
    // but never under `none`.
    if plan.tui_prompt_tracker || has_core_socket {
        prompt.start_core_sweeper();
    }
    if plan.work_compactor
        && let Ok(store) = state_store.lock()
    {
        crate::work_compactor::start_background(&store, cache.clone());
    }
    if plan.tui_schema_prewarm {
        crate::schema::prewarm_async();
    }
    Ok((cache, exec, prompt))
}

/// Prepared HTTP candidate server ready to be served by either standalone
/// `herdr-mcp candidate` or P1-1 `herdr-mcp host run`.
pub(crate) struct PreparedCandidateServer {
    pub(crate) bound_address: SocketAddr,
    pub(crate) paths: RuntimePaths,
    pub(crate) config: crate::config::Config,
    pub(crate) runtime_token: String,
    pub(crate) runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    pub(crate) mcp_success_count: Arc<AtomicU64>,
    pub(crate) cross_device_pool: CrossDevicePoolSlot,
    #[cfg(target_os = "macos")]
    pub(crate) state_store: Arc<Mutex<StateStore>>,
    #[cfg(target_os = "macos")]
    pub(crate) bridge_takeover: Option<crate::updater::AdmittedBridgeOwnerTakeover>,
    listener: tokio::net::TcpListener,
    app: Router,
    tailnet_supervisor: Option<tailnet::TailnetListenerSupervisor>,
    #[cfg(unix)]
    extension_ipc: Option<(
        tokio::task::JoinHandle<Result<(), String>>,
        ExtensionIpcSocket,
    )>,
}

pub(crate) async fn prepare_candidate_server(
    port: u16,
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    host_status: Option<Arc<RwLock<crate::host::HostRuntimeStatus>>>,
) -> Result<PreparedCandidateServer, String> {
    prepare_candidate_server_with_store(port, runtime_backend, host_status, |dir, takeover| {
        #[cfg(target_os = "macos")]
        let store = if let Some(takeover) = takeover {
            StateStore::open_existing_bound(
                dir,
                takeover.expected_install_identity(),
                takeover.expected_store_identity(),
            )
            .map_err(|error| {
                format!("bridge_owner_takeover_refused:store_identity_mismatch:{error}")
            })?
        } else {
            StateStore::open_in_dir(dir, "state")?
        };
        #[cfg(not(target_os = "macos"))]
        let store = {
            let _ = takeover;
            StateStore::open_in_dir(dir, "state")?
        };
        Ok((Arc::new(Mutex::new(store)), None, None))
    })
    .await
}

#[cfg(target_os = "macos")]
#[allow(dead_code)] // No production constructor for the witness; do not route regular CLI here.
pub(crate) async fn prepare_admitted_compat_candidate(
    port: u16,
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    proof: &crate::state_store::bridge_open::BridgeStoreWitness,
) -> Result<PreparedCandidateServer, String> {
    if runtime_backend.backend != crate::runtime_adapter::RuntimeBackend::None
        || runtime_backend.herdr_core_socket.is_some()
    {
        return Err("bridge backend workers not qualified".into());
    }
    prepare_candidate_server_with_store(port, runtime_backend, None, |dir, _| {
        let (store, exec) = crate::state_store::bridge_open::open_compat_startup_pair(dir, proof)?;
        let state_store = Arc::new(Mutex::new(store));
        let prompt = PromptRegistry::from_admitted_bridge(state_store.clone(), proof);
        Ok((
            state_store,
            Some(ExecRegistry::from_empty_admitted_bridge(
                dir.to_owned(),
                exec,
            )),
            Some(prompt),
        ))
    })
    .await
}

#[cfg(target_os = "macos")]
type BridgeTakeoverRef<'a> = Option<&'a crate::updater::AdmittedBridgeOwnerTakeover>;
#[cfg(not(target_os = "macos"))]
type BridgeTakeoverRef<'a> = Option<&'a ()>;

async fn prepare_candidate_server_with_store(
    port: u16,
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    host_status: Option<Arc<RwLock<crate::host::HostRuntimeStatus>>>,
    open_store: impl FnOnce(
        &std::path::Path,
        BridgeTakeoverRef<'_>,
    ) -> Result<
        (
            Arc<Mutex<StateStore>>,
            Option<ExecRegistry>,
            Option<PromptRegistry>,
        ),
        String,
    >,
) -> Result<PreparedCandidateServer, String> {
    let token = env::var("HERDR_MCP_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "candidate runtime requires HERDR_MCP_TOKEN; refusing unauthenticated HTTP server"
                .to_owned()
        })?;
    let paths = RuntimePaths::discover()?;
    // #768: pin the admission inputs before anything can redirect the ambient
    // environment; a failed capture refuses the whole candidate.
    let admitted_config = crate::runtime_adapter::AdmittedBackendConfig::capture(&paths)?;
    let loaded_config =
        crate::config::Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let local_device_id = loaded_config.edge_device_id.clone();
    let tailnet_config = loaded_config.tailnet.clone();
    // Enforce tailnet configuration invariants up front (DG-3: 0.0.0.0/::,
    // port conflict with runtime.port, or herdr-core backend are hard refusals).
    tailnet_config.validate_for_runtime(port, runtime_backend.backend)?;
    let worker_plan = CandidateWorkerPlan::for_backend(runtime_backend.backend);
    let client = if runtime_backend.backend == crate::runtime_adapter::RuntimeBackend::Tui {
        let socket = paths
            .herdr_socket
            .clone()
            .ok_or_else(|| "candidate runtime requires a Herdr local transport".to_owned())?;
        HerdrClient::new(socket)
    } else {
        HerdrClient::detached()
    };
    let exec_state_dir = paths.effective_candidate_state_dir();
    #[cfg(target_os = "macos")]
    if host_status.is_none() {
        crate::service_manager::precheck_standalone_candidate(&paths.config_dir, &exec_state_dir)?;
    }
    #[cfg(target_os = "macos")]
    let bridge_takeover =
        crate::updater::takeover_bridge_owner_before_business(&paths, &exec_state_dir)?;
    #[cfg(not(target_os = "macos"))]
    let bridge_takeover: Option<()> = None;
    #[cfg(all(test, target_os = "macos"))]
    crate::updater::record_bridge_owner_test_step(&paths.config_dir, "before_state_store_open");
    let (state_store, admitted_exec, admitted_prompt) =
        open_store(&exec_state_dir, bridge_takeover.as_ref())?;
    #[cfg(all(test, target_os = "macos"))]
    if bridge_takeover.is_some() {
        crate::updater::record_bridge_owner_test_step(&paths.config_dir, "before_exec_store_open");
    }
    runtime_started_at_ms();
    let (cache, exec, prompt) = candidate_workers(
        worker_plan,
        &client,
        &state_store,
        &exec_state_dir,
        runtime_backend.herdr_core_socket.clone(),
        admitted_exec,
        admitted_prompt,
    )?;
    let skill = SkillService::new();
    // Herdr is a recoverable local dependency. EventCache owns reconnect/backoff,
    // so a temporarily absent Herdr server must not prevent the managed runtime
    // from starting or make installation transactional rollback permanent.

    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|error| format!("cannot bind candidate runtime to {address}: {error}"))?;
    let bound_address = listener.local_addr().unwrap_or(address);
    tailnet_config.validate_for_runtime(bound_address.port(), runtime_backend.backend)?;
    let initial_tailnet_status = if !tailnet_config.enabled {
        tailnet::TailnetRuntimeStatus::disabled()
    } else if !crate::tailnet_localapi::is_whois_platform_supported() {
        tailnet::TailnetRuntimeStatus::stopped(
            "stopped_unsupported",
            "tailnet_whois_platform_unsupported",
        )
    } else if local_device_id.is_none() {
        tailnet::TailnetRuntimeStatus::stopped(
            "stopped_not_enrolled",
            "tailnet_device_not_enrolled",
        )
    } else {
        tailnet::TailnetRuntimeStatus::stopped(
            "stopped_unavailable",
            "tailnet_localapi_unavailable",
        )
    };
    let tailnet_status = Arc::new(RwLock::new(initial_tailnet_status));
    let mcp_success_count = Arc::new(AtomicU64::new(0));
    let state = AppState {
        client,
        cache,
        exec,
        prompt,
        skill,
        state_store,
        sessions: SessionRegistry::default(),
        activity: McpActivityRegistry::default(),
        bearer_token: Arc::<[u8]>::from(token.as_bytes().to_vec()),
        trusted_extension_ipc: false,
        listen_port: bound_address.port(),
        runtime_generation: runtime_meta::runtime_generation(),
        local_device_id: local_device_id.clone(),
        browser_actuation: BrowserActuationBroker::default(),
        browser_mutation_gate: Arc::new(RwLock::new(())),
        browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
        runtime_backend: runtime_backend.clone(),
        admitted_config,
        tailnet_status: tailnet_status.clone(),
        host_status,
        mcp_success_count: mcp_success_count.clone(),
        #[cfg(test)]
        dispatch_hang_gate: None,
    };
    let (tailnet_admission, tailnet_supervisor) = if tailnet_config.enabled
        && crate::tailnet_localapi::is_whois_platform_supported()
        && let Some(device_id) = local_device_id.clone()
    {
        let floor_path = exec_state_dir.join(crate::tailnet_auth::REVOCATION_FLOOR_FILE_NAME);
        let admission = Arc::new(crate::tailnet_auth::TailnetAdmissionState::new(
            device_id,
            Some(floor_path),
            Arc::new(crate::tailnet_auth::SystemTailnetClock::new()),
        )?);
        let local_api: Arc<dyn crate::tailnet_localapi::TailscaleLocalApi> =
            Arc::new(crate::tailnet_localapi::SystemTailscaleLocalApi::new());
        let supervisor = tailnet::TailnetListenerSupervisor::spawn(
            state.clone(),
            tailnet_config.clone(),
            admission.clone(),
            local_api,
            tailnet_status.clone(),
        );
        (Some(admission), Some(supervisor))
    } else {
        (None, None)
    };

    let cross_device_pool: CrossDevicePoolSlot = Arc::new(RwLock::new(None));
    let tailnet_private_state = TailnetPrivateState {
        bearer_token: state.bearer_token.clone(),
        listen_port: state.listen_port,
        runtime_generation: state.runtime_generation.clone(),
        instance_label: runtime_meta::runtime_instance_label(),
        local_device_id: state.local_device_id.clone(),
        runtime_backend: state.runtime_backend.clone(),
        admitted_config: state.admitted_config.clone(),
        tailnet_status: tailnet_status.clone(),
        tailnet_admission,
        host_status: state.host_status.clone(),
        cross_device_pool: cross_device_pool.clone(),
    };
    let app = loopback_candidate_router(state.clone(), tailnet_private_state);

    #[cfg(unix)]
    let extension_ipc = if let Some(socket_path) = env::var_os("HERDR_EXTENSION_IPC_SOCKET") {
        let (extension_listener, guard) = ExtensionIpcSocket::bind(socket_path).await?;
        let bounded_listener =
            BoundedExtensionIpcListener::new(extension_listener, EXTENSION_IPC_FRAME_TIMEOUT)?;
        let mut extension_state = state.clone();
        extension_state.trusted_extension_ipc = true;
        let extension_app = candidate_router(extension_state);
        let task = tokio::spawn(async move {
            axum::serve(bounded_listener, extension_app)
                .await
                .map_err(|error| format!("candidate extension IPC server failed: {error}"))
        });
        Some((task, guard))
    } else {
        None
    };

    #[cfg(not(unix))]
    if env::var_os("HERDR_EXTENSION_IPC_SOCKET").is_some() {
        return Err("HERDR_EXTENSION_IPC_SOCKET is not supported on this platform yet".to_owned());
    }

    Ok(PreparedCandidateServer {
        bound_address,
        paths,
        config: loaded_config,
        runtime_token: token,
        runtime_backend,
        mcp_success_count,
        cross_device_pool,
        #[cfg(target_os = "macos")]
        state_store: state.state_store,
        #[cfg(target_os = "macos")]
        bridge_takeover,
        listener,
        app,
        tailnet_supervisor,
        #[cfg(unix)]
        extension_ipc,
    })
}

pub(crate) async fn serve_prepared_candidate<F>(
    prepared: PreparedCandidateServer,
    shutdown: F,
) -> Result<(), String>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let tcp_result = axum::serve(
        prepared.listener,
        prepared
            .app
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::pty_terminal::shutdown();
    })
    .await;

    if let Some(supervisor) = prepared.tailnet_supervisor {
        supervisor.shutdown().await;
    }

    #[cfg(unix)]
    if let Some((task, guard)) = prepared.extension_ipc {
        task.abort();
        let _ = task.await;
        drop(guard);
    }

    tcp_result.map_err(|error| format!("candidate HTTP server failed: {error}"))
}

pub(crate) async fn serve_candidate_with_shutdown<F>(
    port: u16,
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    shutdown: F,
) -> Result<ExitCode, String>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut prepared = prepare_candidate_server(port, runtime_backend, None).await?;
    let bound_address = prepared.bound_address;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let shutdown_tx_forward = shutdown_tx.clone();
    let shutdown_forward = tokio::spawn(async move {
        shutdown.await;
        let _ = shutdown_tx_forward.send(true);
    });
    #[cfg(target_os = "macos")]
    let takeover_task = prepared.bridge_takeover.take().map(|takeover| {
        let state_store = prepared.state_store.clone();
        let paths = prepared.paths.clone();
        let config = prepared.config.clone();
        let bound_port = bound_address.port();
        let takeover_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let takeover_for_retry = takeover.clone();
            let finalize_shutdown_rx = takeover_shutdown_rx.clone();
            crate::updater::run_bridge_owner_finalization_with_retry(
                &takeover,
                "herdr-mcp",
                takeover_shutdown_rx,
                move |_attempt| {
                    let takeover = takeover_for_retry.clone();
                    let state_store = state_store.clone();
                    let paths = paths.clone();
                    let config = config.clone();
                    let shutdown_rx = finalize_shutdown_rx.clone();
                    async move {
                        let join_res = tokio::task::spawn_blocking(move || {
                            crate::updater::finalize_bridge_owner_takeover_for_split_candidate(
                                &takeover,
                                &state_store,
                                &paths,
                                &config,
                                bound_port,
                                &shutdown_rx,
                            )
                        })
                        .await;
                        match join_res {
                            Ok(result) => result,
                            Err(error) => {
                                Err(format!("bridge owner takeover task panicked: {error}"))
                            }
                        }
                    }
                },
            )
            .await;
        })
    });
    println!(
        "herdr-mcp candidate {} listening on http://{bound_address}/mcp",
        env!("CARGO_PKG_VERSION")
    );
    let mut server_shutdown_rx = shutdown_rx;
    let server_shutdown = async move {
        while !*server_shutdown_rx.borrow() {
            if server_shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    };
    let serve_result = serve_prepared_candidate(prepared, server_shutdown).await;
    let _ = shutdown_tx.send(true);
    shutdown_forward.abort();
    let _ = shutdown_forward.await;
    #[cfg(target_os = "macos")]
    if let Some(mut task) = takeover_task
        && tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
    {
        task.abort();
        let _ = task.await;
    }
    serve_result?;
    Ok(ExitCode::SUCCESS)
}

pub fn serve_candidate(
    port: u16,
    runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
) -> Result<ExitCode, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot build candidate Tokio runtime: {error}"))?;
    runtime.block_on(serve_candidate_with_shutdown(
        port,
        runtime_backend,
        shutdown_signal(),
    ))
}

/// State for the loopback-only private tailnet control entry (DG-1 option B).
///
/// Kept separate from `AppState` and `candidate_router` so that:
/// - Trusted Unix extension IPC (`candidate_router`) never mounts these routes.
/// - `tailnet_router` never mounts these routes.
/// - `serve_candidate` shares the exact same `Arc<TailnetAdmissionState>`
///   between `TailnetListenerSupervisor` and `POST /internal/tailnet/revocation-sync`.
#[derive(Clone)]
pub(crate) struct TailnetPrivateState {
    pub(crate) bearer_token: Arc<[u8]>,
    pub(crate) listen_port: u16,
    pub(crate) runtime_generation: Option<String>,
    pub(crate) instance_label: String,
    pub(crate) local_device_id: Option<String>,
    pub(crate) runtime_backend: crate::runtime_adapter::RuntimeBackendSelection,
    pub(crate) admitted_config: crate::runtime_adapter::AdmittedBackendConfig,
    pub(crate) tailnet_status: Arc<RwLock<tailnet::TailnetRuntimeStatus>>,
    pub(crate) tailnet_admission: Option<Arc<crate::tailnet_auth::TailnetAdmissionState>>,
    pub(crate) host_status: Option<Arc<RwLock<crate::host::HostRuntimeStatus>>>,
    pub(crate) cross_device_pool: CrossDevicePoolSlot,
}

/// Router served ONLY on the loopback TCP listener (`127.0.0.1:<runtime_port>`).
/// Merges the standard candidate routes with the loopback-private tailnet sync
/// routes so trusted Unix extension IPC (`candidate_router`) and `tailnet_router`
/// never expose `/internal/tailnet/*` or `/internal/cross-device/*`.
fn loopback_candidate_router(state: AppState, tailnet_private: TailnetPrivateState) -> Router {
    candidate_router(state).merge(tailnet_private_router(tailnet_private))
}

fn tailnet_private_router(private_state: TailnetPrivateState) -> Router {
    Router::new()
        .route(
            TAILNET_PRIVATE_REVOCATION_SYNC_PATH,
            post(post_internal_tailnet_revocation_sync),
        )
        .route(TAILNET_PRIVATE_STATE_PATH, get(get_internal_tailnet_state))
        .route("/internal/tcc/verify", post(post_internal_tcc_verify))
        .route(
            CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH,
            get(get_internal_cross_device_capabilities),
        )
        .route(
            CROSS_DEVICE_PRIVATE_DEVICES_PATH,
            get(get_internal_cross_device_devices),
        )
        .route(
            CROSS_DEVICE_PRIVATE_RPC_PATH,
            post(post_internal_cross_device_rpc),
        )
        .route(
            CROSS_DEVICE_PRIVATE_ATTACH_PATH,
            post(post_internal_cross_device_attach_endpoint),
        )
        .with_state(private_state)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InternalTccVerifyRequest {
    #[serde(default = "default_internal_tcc_action")]
    action: String,
}

fn default_internal_tcc_action() -> String {
    "verify".to_owned()
}

async fn post_internal_tcc_verify(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = verify_tailnet_private_entry_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    if body.len() > 4096 {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "ok": false,
                "code": "payload_too_large",
                "error": "tcc verify request exceeds size limit",
            }),
        );
    }
    let action = if body.is_empty() {
        default_internal_tcc_action()
    } else {
        match serde_json::from_slice::<InternalTccVerifyRequest>(&body) {
            Ok(parsed) => parsed.action,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "ok": false,
                        "code": "invalid_request",
                        "error": "request body must be empty or {\"action\":\"verify\"|\"mark_pending\"}",
                    }),
                );
            }
        }
    };
    let controller = state
        .host_status
        .as_ref()
        .and_then(|status| status.read().ok().and_then(|guard| guard.tcc.clone()))
        .or_else(crate::tcc_auth::active_host_tcc);
    let Some(controller) = controller else {
        return json_response(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "code": "managed_host_tcc_unavailable",
                "message": "running server is not a single-host TCC owner",
            }),
        );
    };
    let snapshot = match action.as_str() {
        "mark_pending" => controller.mark_pending_verification(),
        "verify" => match run_business_blocking(move || controller.verify_now()).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "ok": false,
                        "code": "tcc_verify_failed",
                        "message": format!("tcc verification task failed: {error}"),
                    }),
                );
            }
            Err(_) => return business_blocking_overloaded_response("/internal/tcc"),
        },
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "code": "invalid_action",
                    "error": "action must be verify or mark_pending",
                }),
            );
        }
    };
    json_response(StatusCode::OK, &snapshot.as_health_json())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TailnetRevocationSyncRequest {
    snapshot_envelope: String,
    #[serde(default)]
    public_keys: Option<BTreeMap<String, String>>,
}

fn strict_single_bearer_authorized(headers: &HeaderMap, token: &[u8]) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some(provided) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    !provided.is_empty() && constant_time_eq(provided.as_bytes(), token)
}

async fn verify_tailnet_private_entry_request(
    state: &TailnetPrivateState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> Option<Response> {
    match verify_http_admission(&state.runtime_backend, &state.admitted_config).await {
        Ok(()) => {}
        Err(HttpAdmissionError::Overloaded(message)) => {
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "ok": false,
                    "code": "backend_admission_overloaded",
                    "retryable": true,
                    "delivery_state": "not_delivered",
                    "error": message,
                }),
            ));
        }
        Err(HttpAdmissionError::ConfigDrift(message)) => {
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "ok": false,
                    "code": "backend_admission_failed",
                    "retryable": false,
                    "error": message,
                }),
            ));
        }
    }
    // Must arrive over a real loopback TCP socket (Unix IPC has peer_addr == None).
    let Some(peer) = peer_addr else {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "tailnet_private_entry_loopback_only",
                "error": "private tailnet sync entry requires a loopback TCP peer",
            }),
        ));
    };
    if !peer.ip().to_canonical().is_loopback() {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "tailnet_private_entry_loopback_only",
                "error": "private tailnet sync entry requires a loopback TCP peer",
            }),
        ));
    }
    if !is_loopback_host_header(headers, state.listen_port) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "tailnet_private_entry_forbidden",
                "error": "private tailnet sync entry requires a loopback Host header matching the listening port",
            }),
        ));
    }
    // Never accept browser cross-origin requests, relayed frames, or Edge forwarding headers.
    if headers.contains_key(ORIGIN)
        || headers.contains_key(TRANSPORT_HEADER)
        || headers
            .keys()
            .any(|name| name.as_str().starts_with("x-herdr-edge-"))
    {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "tailnet_private_entry_forbidden",
                "error": "private tailnet sync entry refuses Origin, relay, and Edge forwarding headers",
            }),
        ));
    }
    // Mandatory exact single Bearer token; no unauthenticated loopback bypass.
    if !strict_single_bearer_authorized(headers, &state.bearer_token) {
        return Some(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "ok": false,
                "code": "tailnet_private_entry_unauthorized",
                "error": "valid local runtime bearer token is required",
            }),
        ));
    }
    None
}

async fn verify_cross_device_loopback_request(
    state: &TailnetPrivateState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> Option<Response> {
    match verify_http_admission(&state.runtime_backend, &state.admitted_config).await {
        Ok(()) => {}
        Err(HttpAdmissionError::Overloaded(message)) => {
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "ok": false,
                    "code": "backend_admission_overloaded",
                    "retryable": true,
                    "delivery_state": "not_delivered",
                    "error": message,
                }),
            ));
        }
        Err(HttpAdmissionError::ConfigDrift(message)) => {
            return Some(json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "ok": false,
                    "code": "backend_admission_failed",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "error": message,
                }),
            ));
        }
    }
    let Some(peer) = peer_addr else {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "cross_device_loopback_only",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device daemon pool requires a loopback TCP peer",
            }),
        ));
    };
    if !peer.ip().to_canonical().is_loopback() {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "cross_device_loopback_only",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device daemon pool requires a loopback TCP peer",
            }),
        ));
    }
    if !is_loopback_host_header(headers, state.listen_port) {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "cross_device_loopback_forbidden",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device daemon pool requires a loopback Host header matching the listening port",
            }),
        ));
    }
    if headers.contains_key(ORIGIN)
        || headers.contains_key(TRANSPORT_HEADER)
        || headers
            .keys()
            .any(|name| name.as_str().starts_with("x-herdr-edge-"))
    {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "code": "cross_device_loopback_forbidden",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device daemon pool refuses Origin, relay, and Edge forwarding headers",
            }),
        ));
    }
    if !strict_single_bearer_authorized(headers, &state.bearer_token) {
        return Some(json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "ok": false,
                "code": "unauthorized",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "valid local runtime bearer token is required",
            }),
        ));
    }
    for (header_name, expected_actual, label) in [
        (
            EXPECTED_INSTANCE_HEADER,
            Some(state.instance_label.as_str()),
            "Runtime instance",
        ),
        (
            EXPECTED_RUNTIME_GENERATION_HEADER,
            state.runtime_generation.as_deref(),
            "Runtime generation",
        ),
        (
            crate::cross_device_pool::EXPECTED_DEVICE_ID_HEADER,
            state.local_device_id.as_deref(),
            "Runtime device_id",
        ),
    ] {
        let expected = match expected_identity_header(headers, header_name) {
            Ok(value) => value,
            Err(message) => {
                return Some(json_response(
                    StatusCode::CONFLICT,
                    &json!({
                        "ok": false,
                        "code": "runtime_identity_mismatch",
                        "delivery_state": "not_delivered",
                        "retryable": false,
                        "error": message,
                    }),
                ));
            }
        };
        if let Some(expected_val) = expected
            && expected_actual != Some(expected_val)
        {
            return Some(json_response(
                StatusCode::CONFLICT,
                &json!({
                    "ok": false,
                    "code": "runtime_identity_mismatch",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "error": format!("{label} mismatch"),
                }),
            ));
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct CrossDeviceDevicesQuery {
    #[serde(default)]
    refresh: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CrossDeviceRpcBody {
    target_device_id: String,
    request: Value,
    request_id: Value,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CrossDeviceAttachEndpointBody {
    target_device_id: String,
}

async fn get_internal_cross_device_devices(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<CrossDeviceDevicesQuery>,
) -> Response {
    if let Some(response) = verify_cross_device_loopback_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    let Some(pool) = state
        .cross_device_pool
        .read()
        .ok()
        .and_then(|guard| guard.clone())
    else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "ok": false,
                "code": "cross_device_pool_unavailable",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device pool is not configured on this daemon",
            }),
        );
    };
    let force_refresh = matches!(
        query.refresh.as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    );
    let source_device_id = pool.source_device_id();
    let result = tokio::task::spawn_blocking(move || pool.inventory(force_refresh)).await;
    match result {
        Ok(Ok((inventory, cached))) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "source_device_id": source_device_id,
                "cached": cached,
                "inventory": inventory,
            }),
        ),
        Ok(Err(err)) => json_response(
            StatusCode::BAD_GATEWAY,
            &json!({
                "ok": false,
                "code": err.code,
                "message": err.message,
                "delivery_state": err.delivery_state,
                "retryable": err.retryable,
                "fallback_allowed": false,
            }),
        ),
        Err(join_err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "ok": false,
                "code": "transport_error",
                "message": format!("inventory worker failed: {join_err}"),
                "delivery_state": "not_delivered",
                "retryable": false,
            }),
        ),
    }
}

async fn get_internal_cross_device_capabilities(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = verify_cross_device_loopback_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    let pool_ready = state
        .cross_device_pool
        .read()
        .ok()
        .is_some_and(|guard| guard.is_some());
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "version": 1,
            "pool_ready": pool_ready,
            "max_rpc_body_bytes": CROSS_DEVICE_RPC_MAX_BODY_BYTES,
        }),
    )
}

async fn post_internal_cross_device_rpc(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    if let Some(response) = verify_cross_device_loopback_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    let body = match axum::body::to_bytes(body, CROSS_DEVICE_RPC_MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({
                    "ok": false,
                    "code": "payload_too_large",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "error": "cross-device rpc payload exceeds 16 MiB cap",
                }),
            );
        }
    };
    let parsed: CrossDeviceRpcBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "code": "invalid_params",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "error": "invalid cross-device rpc body",
                }),
            );
        }
    };
    let Ok(target_device_id) = crate::config::normalize_device_id(&parsed.target_device_id) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "code": "invalid_params",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "invalid target_device_id",
            }),
        );
    };
    let Some(pool) = state
        .cross_device_pool
        .read()
        .ok()
        .and_then(|guard| guard.clone())
    else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "ok": false,
                "code": "cross_device_pool_unavailable",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device pool is not configured on this daemon",
            }),
        );
    };
    let request = parsed.request;
    let request_id = parsed.request_id;
    let result = tokio::task::spawn_blocking(move || {
        pool.dispatch_rpc(&target_device_id, &request, &request_id)
    })
    .await;
    match result {
        Ok(Ok(outcome)) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "response": outcome.response,
                "route": {
                    "transport": outcome.route.transport.as_str(),
                    "fallback_from_tailnet": outcome.route.fallback_from_tailnet,
                    "peer_instance": outcome.route.peer_instance,
                    "peer_runtime_generation": outcome.route.peer_runtime_generation,
                },
            }),
        ),
        Ok(Err(err)) => json_response(
            StatusCode::BAD_GATEWAY,
            &json!({
                "ok": false,
                "code": err.code,
                "message": err.message,
                "delivery_state": err.delivery_state,
                "retryable": err.retryable,
                "fallback_allowed": false,
            }),
        ),
        Err(join_err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "ok": false,
                "code": "delivery_unknown",
                "message": format!("rpc worker failed: {join_err}"),
                "delivery_state": "unknown",
                "retryable": false,
                "fallback_allowed": false,
            }),
        ),
    }
}

async fn post_internal_cross_device_attach_endpoint(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    if let Some(response) = verify_cross_device_loopback_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    let body = match axum::body::to_bytes(body, CROSS_DEVICE_ATTACH_MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json!({
                    "ok": false,
                    "code": "payload_too_large",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "error": "attach-endpoint payload exceeds 4 KiB cap",
                }),
            );
        }
    };
    let parsed: CrossDeviceAttachEndpointBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "code": "invalid_params",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "error": "invalid attach-endpoint body",
                }),
            );
        }
    };
    let Ok(target_device_id) = crate::config::normalize_device_id(&parsed.target_device_id) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "code": "invalid_params",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "invalid target_device_id",
            }),
        );
    };
    let Some(pool) = state
        .cross_device_pool
        .read()
        .ok()
        .and_then(|guard| guard.clone())
    else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "ok": false,
                "code": "cross_device_pool_unavailable",
                "delivery_state": "not_delivered",
                "retryable": false,
                "error": "cross-device pool is not configured on this daemon",
            }),
        );
    };
    let result =
        tokio::task::spawn_blocking(move || pool.acquire_attach_endpoint(&target_device_id)).await;
    match result {
        Ok(Ok(ep)) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "dial_addr": ep.dial_addr,
                "canonical_host": ep.canonical_host,
                "direct_token": ep.direct_token(),
            }),
        ),
        Ok(Err(err)) => json_response(
            StatusCode::BAD_GATEWAY,
            &json!({
                "ok": false,
                "code": err.code,
                "message": err.message,
                "delivery_state": err.delivery_state,
                "retryable": err.retryable,
                "fallback_allowed": false,
            }),
        ),
        Err(join_err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "ok": false,
                "code": "transport_error",
                "message": format!("attach-endpoint worker failed: {join_err}"),
                "delivery_state": "not_delivered",
                "retryable": false,
            }),
        ),
    }
}

async fn post_internal_tailnet_revocation_sync(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = verify_tailnet_private_entry_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    if body.len() > MAX_TAILNET_SYNC_BODY_BYTES {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "ok": false,
                "code": "payload_too_large",
                "error": "revocation sync payload exceeds size limit",
            }),
        );
    }
    let payload: TailnetRevocationSyncRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "code": "tailnet_snapshot_malformed",
                    "error": "revocation sync body must contain only snapshot_envelope and optional public_keys",
                }),
            );
        }
    };
    let Some(admission) = state.tailnet_admission.as_ref() else {
        return json_response(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "code": "tailnet_not_enabled",
                "error": "tailnet admission is not enabled on this runtime",
            }),
        );
    };

    match admission.ingest_snapshot_envelope(
        payload.snapshot_envelope.trim(),
        payload.public_keys.as_ref(),
    ) {
        Ok(snapshot) => {
            if let Ok(mut guard) = state.tailnet_status.write() {
                guard.revocation_initialized = true;
                guard.revocation_seq = Some(snapshot.revocation_seq);
            }
            let summary = admission.summary();
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "revocation_seq": snapshot.revocation_seq,
                    "target_device_active": snapshot.target_device_active,
                    "issued_at_ms": snapshot.issued_at_ms,
                    "valid_until_ms": snapshot.valid_until_ms,
                    "revocation": summary,
                }),
            )
        }
        Err(err) => {
            let (status, code, message) = err.status_and_code();
            json_response(
                status,
                &json!({
                    "ok": false,
                    "code": code,
                    "error": message,
                }),
            )
        }
    }
}

async fn get_internal_tailnet_state(
    State(state): State<TailnetPrivateState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = verify_tailnet_private_entry_request(&state, &headers, peer_addr).await
    {
        return response;
    }
    let tailnet_view = state
        .tailnet_status
        .read()
        .map(|guard| serde_json::to_value(&*guard).unwrap_or_else(|_| json!({"state": "unknown"})))
        .unwrap_or_else(|_| json!({"state": "unknown"}));
    let revocation = state.tailnet_admission.as_ref().map(|a| a.summary());
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "device_id": state.local_device_id,
            "runtime_generation": state.runtime_generation,
            "instance": state.instance_label,
            "tailnet": tailnet_view,
            "revocation": revocation,
        }),
    )
}

fn candidate_router(state: AppState) -> Router {
    Router::new()
        .route("/", post(post_mcp).get(get_mcp).delete(delete_mcp))
        .route("/mcp", post(post_mcp).get(get_mcp).delete(delete_mcp))
        .route("/mcp/", post(post_mcp).get(get_mcp).delete(delete_mcp))
        .route("/push/state", get(push_state))
        .route("/push/events", get(push_events))
        .route("/push/mcp-activity", get(push_mcp_activity))
        .route(
            "/extension/control/action",
            post(post_extension_control_action),
        )
        .route("/extension/fleet", get(get_extension_fleet))
        .route(
            "/extension/browser/registry",
            post(post_extension_browser_registry),
        )
        .route(
            "/extension/browser/actuation",
            post(post_extension_browser_actuation),
        )
        .route("/extension/agent/tasks", get(get_extension_agent_tasks))
        .route(
            "/extension/agent/tasks/ack",
            post(post_extension_agent_task_ack),
        )
        .route(
            "/extension/semantic/status",
            get(get_extension_semantic_status),
        )
        .route(
            "/extension/semantic/chat",
            post(post_extension_semantic_chat),
        )
        .route(
            "/extension/continuity/turn",
            post(post_extension_continuity_turn),
        )
        .route(
            "/extension/continuity/resolve",
            post(post_extension_continuity_resolve),
        )
        .route("/health", get(health))
        // #768: one shared admission check for every candidate request, on both
        // the loopback TCP router and the trusted Unix IPC router. Handlers keep
        // their own bearer/trusted-IPC checks; this only restores the #936 rule
        // that a running candidate never serves a backend it did not admit.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            admitted_backend_gate,
        ))
        .with_state(state)
}

// Reserved dedicated blocking workers for HTTP admission checks, carved out of
// the host's 16-thread total blocking budget (12 Tokio + 4 admission).
pub(crate) const MAX_HTTP_CHECKS: usize = 4;
// Measured under `release-fast` (`opt-level = "s"`): steady-state cache hit is ~1 us
// (0.3-1.4 ms for 32 concurrent); cold 32-concurrent bursts take 62-131 ms for 128
// ordinary roots and up to 768 ms for 128 deep symlinked roots (serialized on
// PROTECTED_PROBE_SLOT). 1500 ms gives ~2x headroom over that worst-case burst
// while keeping stalled admission fail-fast.
const HTTP_CHECK_BUDGET: Duration = Duration::from_millis(1500);
const HTTP_ADMISSION_TIMEOUT_MSG: &str = "backend admission timed out";
const SSE_OVERLOAD_RETRY_WAIT: Duration = Duration::from_millis(250);
const MAX_BUSINESS_BLOCKING_ACTIVE: usize = 10;
const MAX_BUSINESS_BLOCKING_WAITERS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
enum HttpAdmissionError {
    Overloaded(String),
    ConfigDrift(String),
}

type AdmissionJob = Box<dyn FnOnce() + Send + 'static>;

struct AdmissionPoolState {
    queue: VecDeque<AdmissionJob>,
    spawned: usize,
    idle: usize,
}

pub(crate) struct AdmissionPool {
    permits: tokio::sync::Semaphore,
    state: Mutex<AdmissionPoolState>,
    wake: std::sync::Condvar,
    limit: usize,
}

impl AdmissionPool {
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            permits: tokio::sync::Semaphore::const_new(limit),
            state: Mutex::new(AdmissionPoolState {
                queue: VecDeque::new(),
                spawned: 0,
                idle: 0,
            }),
            wake: std::sync::Condvar::new(),
            limit,
        }
    }

    fn submit(&'static self, job: AdmissionJob) -> Result<(), HttpAdmissionError> {
        // Queue the job and decide on a new worker in one critical section, the
        // same one an idle worker uses to decide to exit: either a worker sees
        // this job, or this submitter sees that worker gone and spawns another.
        let need_spawn = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.queue.push_back(job);
            let need = state.idle < state.queue.len() && state.spawned < self.limit;
            if need {
                state.spawned += 1;
            }
            self.wake.notify_one();
            need
        };
        if need_spawn
            && let Err(err) = std::thread::Builder::new()
                .name("herdr-http-admission".to_owned())
                .spawn(move || self.worker_loop())
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.spawned = state.spawned.saturating_sub(1);
            return Err(HttpAdmissionError::Overloaded(format!(
                "backend admission worker spawn failed: {err}"
            )));
        }
        Ok(())
    }

    fn worker_loop(&'static self) {
        struct WorkerGuard(&'static AdmissionPool);
        impl Drop for WorkerGuard {
            fn drop(&mut self) {
                let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                state.spawned = state.spawned.saturating_sub(1);
            }
        }

        const IDLE_TTL: Duration = Duration::from_secs(30);
        let guard = WorkerGuard(self);
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = state.queue.pop_front() {
                        break job;
                    }
                    state.idle += 1;
                    let (next_state, wait_res) = self
                        .wake
                        .wait_timeout(state, IDLE_TTL)
                        .unwrap_or_else(|e| e.into_inner());
                    state = next_state;
                    state.idle = state.idle.saturating_sub(1);
                    if wait_res.timed_out() && state.queue.is_empty() {
                        // Leave under the same lock a submitter reads, so it
                        // never counts this exiting worker and queues a job
                        // that no thread will take.
                        state.spawned = state.spawned.saturating_sub(1);
                        std::mem::forget(guard);
                        return;
                    }
                }
            };
            job();
        }
    }
}

static HTTP_ADMISSION_POOL: AdmissionPool = AdmissionPool::new(MAX_HTTP_CHECKS);

pub(crate) struct BusinessBlockingOverloaded;

pub(crate) struct BusinessBlockingGate {
    active: tokio::sync::Semaphore,
    waiters: tokio::sync::Semaphore,
}

impl BusinessBlockingGate {
    pub(crate) const fn new(active_limit: usize, waiter_limit: usize) -> Self {
        Self {
            active: tokio::sync::Semaphore::const_new(active_limit),
            waiters: tokio::sync::Semaphore::const_new(waiter_limit),
        }
    }

    pub(crate) async fn run_on<F, T>(
        &'static self,
        work: F,
    ) -> Result<Result<T, tokio::task::JoinError>, BusinessBlockingOverloaded>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        #[cfg(test)]
        let lock_token = crate::test_env::lock_token_if_owned();
        let permit = match self.active.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                let _waiter = self
                    .waiters
                    .try_acquire()
                    .map_err(|_| BusinessBlockingOverloaded)?;
                self.active
                    .acquire()
                    .await
                    .map_err(|_| BusinessBlockingOverloaded)?
            }
        };
        Ok(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            #[cfg(test)]
            let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
            work()
        })
        .await)
    }

    #[cfg(test)]
    pub(crate) fn available_waiters(&self) -> usize {
        self.waiters.available_permits()
    }
}

static BUSINESS_BLOCKING_GATE: BusinessBlockingGate =
    BusinessBlockingGate::new(MAX_BUSINESS_BLOCKING_ACTIVE, MAX_BUSINESS_BLOCKING_WAITERS);

pub(crate) async fn run_business_blocking<F, T>(
    work: F,
) -> Result<Result<T, tokio::task::JoinError>, BusinessBlockingOverloaded>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    BUSINESS_BLOCKING_GATE.run_on(work).await
}

pub(crate) fn business_blocking_overloaded_response(path: &str) -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "ok": false,
            "code": "server_overloaded",
            "operation": "candidate_transport",
            "path": path,
            "message": "server blocking worker queue is full; retry later",
            "retryable": true,
            "delivery_state": "not_delivered",
        }),
    )
}

pub(crate) fn mcp_blocking_overloaded_response(id: Value) -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32002,
                "message": "Server overloaded; retry later",
                "data": {
                    "ok": false,
                    "code": "server_overloaded",
                    "retryable": true,
                    "delivery_state": "not_delivered",
                }
            },
            "id": id
        }),
    )
}

async fn verify_http_admission(
    admitted: &crate::runtime_adapter::RuntimeBackendSelection,
    config: &crate::runtime_adapter::AdmittedBackendConfig,
) -> Result<(), HttpAdmissionError> {
    verify_http_admission_on(&HTTP_ADMISSION_POOL, admitted, config).await
}

async fn verify_http_admission_on(
    pool: &'static AdmissionPool,
    admitted: &crate::runtime_adapter::RuntimeBackendSelection,
    config: &crate::runtime_adapter::AdmittedBackendConfig,
) -> Result<(), HttpAdmissionError> {
    let admitted = admitted.clone();
    let config = config.clone();
    bounded_http_check(pool, move || {
        crate::runtime_adapter::verify_admitted_backend_config(&admitted, &config).map(|_| ())
    })
    .await
}

async fn bounded_http_check(
    pool: &'static AdmissionPool,
    check: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), HttpAdmissionError> {
    let deadline = tokio::time::Instant::now() + HTTP_CHECK_BUDGET;
    tokio::time::timeout_at(deadline, async {
        let permit = pool
            .permits
            .acquire()
            .await
            .map_err(|e| HttpAdmissionError::Overloaded(e.to_string()))?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::runtime::Handle::try_current().ok();
        #[cfg(test)]
        let lock_token = crate::test_env::lock_token_if_owned();
        pool.submit(Box::new(move || {
            // A timed-out or cancelled caller must not free capacity while its syscall is still running.
            let _permit = permit;
            #[cfg(test)]
            let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
            let _rt_guard = handle.as_ref().map(tokio::runtime::Handle::enter);
            if tx.is_closed() || tokio::time::Instant::now() >= deadline {
                let _ = tx.send(Err(HttpAdmissionError::Overloaded(
                    HTTP_ADMISSION_TIMEOUT_MSG.to_owned(),
                )));
                return;
            }
            let outcome =
                match crate::macos_permissions::with_probe_deadline(deadline.into_std(), check) {
                    Ok(()) => Ok(()),
                    Err(_) if tokio::time::Instant::now() >= deadline => Err(
                        HttpAdmissionError::Overloaded(HTTP_ADMISSION_TIMEOUT_MSG.to_owned()),
                    ),
                    Err(message) => Err(HttpAdmissionError::ConfigDrift(message)),
                };
            let _ = tx.send(outcome);
        }))?;
        rx.await.map_err(|_| {
            HttpAdmissionError::Overloaded("backend admission worker dropped".to_owned())
        })?
    })
    .await
    .map_err(|_| HttpAdmissionError::Overloaded(HTTP_ADMISSION_TIMEOUT_MSG.to_owned()))??;
    // Tokio polls a ready future before checking its timer.
    if tokio::time::Instant::now() >= deadline {
        return Err(HttpAdmissionError::Overloaded(
            HTTP_ADMISSION_TIMEOUT_MSG.to_owned(),
        ));
    }
    Ok(())
}

/// Fail closed on every candidate request whose pinned startup config no longer
/// admits the backend this process started with (#768, #936).
///
/// `tools/call` keeps its own route-level check for the structured JSON-RPC
/// refusal; this layer covers the transports and routes that never reach a
/// public tool: direct HTTP, the trusted Unix IPC surface, browser
/// control/actuation publication, `GET /health`, and every SSE stream at
/// connection time. The check resolves the config file this process already
/// owns through the same resolver `tools/call` uses for admission, re-parsing
/// only when the file's metadata stamp changed (#1038).
async fn admitted_backend_gate(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    match verify_http_admission(&state.runtime_backend, &state.admitted_config).await {
        Ok(()) => next.run(request).await,
        Err(HttpAdmissionError::ConfigDrift(message)) => {
            admitted_backend_refusal(request.uri().path(), &state, &message)
        }
        Err(HttpAdmissionError::Overloaded(message)) => {
            admitted_backend_overloaded_refusal(request.uri().path(), &state, &message)
        }
    }
}

fn admitted_backend_overloaded_refusal(path: &str, state: &AppState, message: &str) -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "ok": false,
            "code": "backend_admission_overloaded",
            "operation": "candidate_transport",
            "path": path,
            "message": message,
            "admitted_runtime_backend": state.runtime_backend.summary_json(),
            "fallback_allowed": false,
            "retryable": true,
            "delivery_state": "not_delivered",
            "failure_phase": "backend_admission",
        }),
    )
}

fn admitted_backend_refusal(path: &str, state: &AppState, message: &str) -> Response {
    // A readiness probe must not read as ready while the process it probes no
    // longer matches what it admitted at startup.
    let status = if path == "/health" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::CONFLICT
    };
    json_response(
        status,
        &json!({
            "ok": false,
            "code": crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
            "operation": "candidate_transport",
            "path": path,
            "message": message,
            "admitted_runtime_backend": state.runtime_backend.summary_json(),
            "fallback_allowed": false,
            "retryable": false,
            "delivery_state": "not_delivered",
            "failure_phase": "backend_selection",
        }),
    )
}

/// #768 Phase 2 slice 2 (narrow): `GET /mcp` and `/push/events` stream the TUI
/// snapshot/event-cursor model. `herdr-core` has no such stream, so the request
/// is refused before the first frame instead of being kept as an unverified
/// "connected" or empty stream. It never falls back to the TUI snapshot.
fn core_tui_stream_refusal(path: &str, state: &AppState) -> Response {
    json_response(
        StatusCode::CONFLICT,
        &json!({
            "ok": false,
            "code": "runtime_capability_unsupported",
            "operation": "candidate_transport",
            "path": path,
            "required_capability": "tui_snapshot_stream",
            "runtime_backend": state.runtime_backend.summary_json(),
            "fallback_allowed": false,
            "retryable": false,
            "delivery_state": "not_delivered",
            "failure_phase": "backend_capability",
            "message": "the selected herdr-core backend has no TUI snapshot/event stream; the stream is not served and never falls back to the TUI snapshot",
        }),
    )
}

/// `herdr-core` has no TUI pane control surface; refuse before touching the
/// TUI client/cache (#768 Phase 2 slice 2a).
fn core_tui_pane_control_refusal(path: &str, state: &AppState) -> Response {
    json_response(
        StatusCode::CONFLICT,
        &json!({
            "ok": false,
            "code": "runtime_capability_unsupported",
            "operation": "candidate_transport",
            "path": path,
            "required_capability": "tui_pane_control",
            "runtime_backend": state.runtime_backend.summary_json(),
            "fallback_allowed": false,
            "retryable": false,
            "delivery_state": "not_delivered",
            "failure_phase": "backend_capability",
            "message": "the selected herdr-core backend has no TUI pane control surface; the action is not executed and never falls back to the TUI snapshot",
        }),
    )
}

fn admitted_backend_is_core(state: &AppState) -> bool {
    state.runtime_backend.backend == crate::runtime_adapter::RuntimeBackend::HerdrCore
}

fn admitted_backend_is_none(state: &AppState) -> bool {
    state.runtime_backend.backend == crate::runtime_adapter::RuntimeBackend::None
}

fn none_terminal_not_configured_response(path: &str) -> Response {
    json_response(
        StatusCode::CONFLICT,
        &crate::runtime_adapter::terminal_runtime_not_configured_error(path),
    )
}

fn valid_extension_task_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value == value.trim()
        && !value.chars().any(char::is_control)
}

async fn get_extension_agent_tasks(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !state.trusted_extension_ipc {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"ok": false, "code": "trusted_extension_ipc_required"}),
        );
    }
    let Some(parent_session_ref) = query.get("parent_session_ref").map(String::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "parent_session_ref_required"}),
        );
    };
    if !valid_extension_task_ref(parent_session_ref) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "parent_session_ref_invalid"}),
        );
    }
    let workspace_id = query
        .get("workspace_id")
        .map(String::as_str)
        .filter(|value| valid_extension_task_ref(value));
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 512);
    // Opt-in only, and only for a session-scoped read: a conversation binding
    // must survive a long-running supervisor task before its first terminal
    // task exists. Every other caller keeps the terminal-only inbox.
    let include_running = query.get("include_running").map(String::as_str) == Some("1");
    let mut value = if include_running {
        state
            .prompt
            .task_inbox_with_running(workspace_id, parent_session_ref, limit)
    } else {
        state.prompt.task_inbox(
            workspace_id,
            None,
            Some(parent_session_ref),
            false,
            true,
            limit,
        )
    };
    mcp::enrich_agent_task_parent_session_device_id_from_store(&state.state_store, &mut value);
    json_response(StatusCode::OK, &value)
}

async fn post_extension_agent_task_ack(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"ok": false, "code": "trusted_extension_ipc_required"}),
        );
    }
    if body.len() > 16 * 1024 {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({"ok": false, "code": "request_too_large"}),
        );
    }
    let value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) => value,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"ok": false, "code": "invalid_json"}),
            );
        }
    };
    let Some(task_id) = value.get("task_id").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "task_id_required"}),
        );
    };
    let Some(parent_session_ref) = value.get("parent_session_ref").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "parent_session_ref_required"}),
        );
    };
    if !valid_extension_task_ref(task_id) || !valid_extension_task_ref(parent_session_ref) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "code": "agent_task_ack_invalid"}),
        );
    }
    let result = state
        .prompt
        .task_ack_for_parent_session(task_id, parent_session_ref);
    let status = if result.get("ok").and_then(Value::as_bool) == Some(true) {
        StatusCode::OK
    } else if result.get("code").and_then(Value::as_str) == Some("agent_task_parent_mismatch") {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::NOT_FOUND
    };
    json_response(status, &result)
}

async fn get_extension_semantic_status(State(state): State<AppState>) -> Response {
    if !state.trusted_extension_ipc {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"ok": false, "code": "trusted_extension_ipc_required"}),
        );
    }
    match run_business_blocking(crate::semantic::extension_status_json).await {
        Ok(Ok(value)) => json_response(StatusCode::OK, &value),
        Ok(Err(_)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"ok": false, "code": "semantic_task_failed"}),
        ),
        Err(_) => business_blocking_overloaded_response("/extension/semantic/status"),
    }
}

async fn post_extension_semantic_chat(State(state): State<AppState>, body: Bytes) -> Response {
    extension_semantic_call(state, body, crate::semantic::extension_chat_json).await
}

async fn extension_semantic_call(
    state: AppState,
    body: Bytes,
    operation: fn(&Value) -> Value,
) -> Response {
    if !state.trusted_extension_ipc {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"ok": false, "code": "trusted_extension_ipc_required"}),
        );
    }
    if body.len() > 96 * 1024 {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({"ok": false, "code": "semantic_request_too_large"}),
        );
    }
    let payload = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(object)) => Value::Object(object),
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"ok": false, "code": "invalid_request"}),
            );
        }
    };
    match run_business_blocking(move || operation(&payload)).await {
        Ok(Ok(value)) => json_response(StatusCode::OK, &value),
        Ok(Err(_)) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"ok": false, "code": "semantic_task_failed"}),
        ),
        Err(_) => business_blocking_overloaded_response("/extension/semantic/chat"),
    }
}

async fn post_extension_browser_registry(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return browser_registry_http_error(
            StatusCode::FORBIDDEN,
            "trusted_extension_ipc_required",
        );
    }
    if body.len() > MAX_BROWSER_REGISTRY_REQUEST_BYTES {
        return browser_registry_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "browser_registry_request_too_large",
        );
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(object)) => Value::Object(object),
        _ => {
            return browser_registry_http_error(
                StatusCode::BAD_REQUEST,
                "browser_registry_invalid_json",
            );
        }
    };
    let Some(operation) = payload.get("operation").and_then(Value::as_str) else {
        return browser_registry_http_error(
            StatusCode::BAD_REQUEST,
            "browser_registry_operation_required",
        );
    };
    let observed_at = match payload.get("observed_at") {
        None => i64::try_from(epoch_ms()).unwrap_or(i64::MAX),
        Some(value) => match value.as_i64() {
            Some(value) if value >= 0 => value,
            _ => {
                return browser_registry_http_error(
                    StatusCode::BAD_REQUEST,
                    "browser_observed_at_invalid",
                );
            }
        },
    };
    let result = match operation {
        "endpoint.register" => extension_browser_endpoint_register(&state, &payload, observed_at),
        "endpoint.consent" => extension_browser_endpoint_consent(&state, &payload, observed_at),
        "provider.observe" => extension_browser_provider_observe(&state, &payload, observed_at),
        "resource.observe" => extension_browser_resource_observe(&state, &payload, observed_at),
        "source_turn.observe" => {
            let result = extension_browser_source_turn_observe(&state, &payload, observed_at);
            if let Err(code) = &result {
                log_browser_registry_rejection("source_turn.observe", code);
            }
            result
        }
        "archive.claim" => extension_browser_archive_claim(&state, &payload, observed_at),
        "archive.begin" => extension_browser_archive_begin(&state, &payload, observed_at),
        "archive.complete" => extension_browser_archive_complete(&state, &payload, observed_at),
        "dispatch.result" => extension_browser_dispatch_result(&state, &payload, observed_at),
        _ => Err("browser_registry_operation_unknown".to_owned()),
    };
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(code) => browser_registry_http_store_error(&code),
    }
}

async fn post_extension_browser_actuation(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return browser_registry_http_error(
            StatusCode::FORBIDDEN,
            "trusted_extension_ipc_required",
        );
    }
    if body.len() > MAX_BROWSER_ACTUATION_RESULT_BYTES {
        return browser_registry_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "browser_actuation_result_too_large",
        );
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(object)) => Value::Object(object),
        _ => {
            return browser_registry_http_error(
                StatusCode::BAD_REQUEST,
                "browser_actuation_result_invalid_json",
            );
        }
    };
    if let Err(code) = browser_registry_allow_fields(
        &payload,
        &[
            "actuation_id",
            "observed_generation",
            "command_accepted",
            "browser_online",
            "resource_available",
            "rejected",
            "stable_resource_ref_observed",
            "lifecycle_observed",
            "canonical_url_observed",
            "accepted_message_observed",
            "message_baseline_advanced",
            "reasoning_effort_readback",
            "required_apps_readback",
            "generation_owner",
            "generation_status_observed",
            "generation_stopped",
            "result",
        ],
    ) {
        return browser_registry_http_store_error(&code);
    }
    let result = (|| -> Result<(), String> {
        let actuation_id = browser_registry_string(&payload, "actuation_id", 96)?;
        if !actuation_id.starts_with("ba_") {
            return Err("browser_actuation_id_invalid".to_owned());
        }
        let observed_generation = browser_registry_positive_i64(&payload, "observed_generation")?;
        let reasoning_effort_readback = match payload.get("reasoning_effort_readback") {
            None | Some(Value::Null) => None,
            Some(Value::String(value))
                if matches!(value.as_str(), "economy" | "balanced" | "thorough") =>
            {
                Some(value.clone())
            }
            _ => return Err("browser_reasoning_effort_readback_invalid".to_owned()),
        };
        let required_apps_readback = match payload.get("required_apps_readback") {
            Some(Value::Array(items)) if items.len() <= 32 => {
                let mut apps = Vec::with_capacity(items.len());
                for item in items {
                    let Some(app) = item.as_str() else {
                        return Err("browser_required_apps_readback_invalid".to_owned());
                    };
                    if app.is_empty()
                        || app.len() > 64
                        || app != app.trim()
                        || app.chars().any(char::is_control)
                    {
                        return Err("browser_required_apps_readback_invalid".to_owned());
                    }
                    apps.push(app.to_owned());
                }
                apps.sort();
                apps.dedup();
                apps
            }
            _ => return Err("browser_required_apps_readback_invalid".to_owned()),
        };
        let generation_owner = match payload.get("generation_owner") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_i64() {
                Some(value) if value >= 1 => Some(value),
                _ => return Err("browser_generation_owner_invalid".to_owned()),
            },
        };
        let actuation_result = match payload.get("result") {
            None | Some(Value::Null) => None,
            Some(Value::Object(_)) => payload.get("result").cloned(),
            Some(_) => return Err("browser_actuation_result_invalid".to_owned()),
        };
        state.browser_actuation.complete(
            actuation_id,
            BrowserPostconditionEvidence {
                observed_generation,
                command_accepted: browser_registry_bool(&payload, "command_accepted")?,
                browser_online: browser_registry_bool(&payload, "browser_online")?,
                resource_available: browser_registry_bool(&payload, "resource_available")?,
                rejected: browser_registry_bool(&payload, "rejected")?,
                stable_resource_ref_observed: browser_registry_bool(
                    &payload,
                    "stable_resource_ref_observed",
                )?,
                lifecycle_observed: browser_registry_bool(&payload, "lifecycle_observed")?,
                canonical_url_observed: browser_registry_bool(&payload, "canonical_url_observed")?,
                accepted_message_observed: browser_registry_bool(
                    &payload,
                    "accepted_message_observed",
                )?,
                message_baseline_advanced: browser_registry_bool(
                    &payload,
                    "message_baseline_advanced",
                )?,
                reasoning_effort_readback,
                required_apps_readback,
                generation_owner,
                generation_status_observed: browser_registry_bool(
                    &payload,
                    "generation_status_observed",
                )?,
                generation_stopped: browser_registry_bool(&payload, "generation_stopped")?,
                endpoint_last_seen_age_ms: None,
                result: actuation_result,
            },
        )
    })();
    match result {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true})),
        Err(code) => browser_registry_http_store_error(&code),
    }
}

fn extension_browser_endpoint_register(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "profile_seed",
            "browser_family",
            "extension_version",
            "observed_at",
        ],
    )?;
    let device_id = state
        .local_device_id
        .as_deref()
        .ok_or_else(|| "browser_device_identity_unavailable".to_owned())?;
    let profile_seed = browser_registry_string(payload, "profile_seed", 256)?;
    let browser_family = browser_registry_string(payload, "browser_family", 32)?;
    let extension_version = browser_registry_string(payload, "extension_version", 64)?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let endpoint = store.register_browser_endpoint(BrowserEndpointRegistrationInput {
        device_id,
        profile_seed,
        browser_family,
        extension_version,
        observed_at,
    })?;
    // #629: endpoint lifecycle timeline. Only opaque ids, the browser family and
    // the extension version are logged; `profile_seed`, page content, titles and
    // URLs never are.
    actuation::emit_browser_endpoint_event(
        "register",
        &[
            ("endpoint_ref", endpoint.endpoint_ref.clone()),
            ("browser_family", endpoint.browser_family.clone()),
            ("extension_version", endpoint.extension_version.clone()),
            ("observed_at", endpoint.last_observed_at.to_string()),
        ],
    );
    Ok(json!({
        "ok": true,
        "endpoint": browser_endpoint_http_json(endpoint),
    }))
}

fn browser_registry_authoritative_endpoint_ref(
    state: &AppState,
    payload: &Value,
) -> Result<String, String> {
    let profile_seed = browser_registry_string(payload, "profile_seed", 256)?;
    let device_id = state
        .local_device_id
        .as_deref()
        .ok_or_else(|| "browser_device_identity_unavailable".to_owned())?;
    let authoritative_ref =
        crate::state_store::derive_browser_endpoint_ref(device_id, profile_seed)?;
    if browser_registry_optional_string(payload, "endpoint_ref", 96)?
        .is_some_and(|caller_ref| caller_ref != authoritative_ref)
    {
        return Err("browser_endpoint_ref_mismatch".to_owned());
    }
    Ok(authoritative_ref)
}

/// The endpoint that is reporting a `source_turn.observe` (#734).
///
/// The registry POST carries no per-connection endpoint identity, so the scope
/// is derived exactly like `endpoint.register` / `provider.observe` /
/// `resource.observe`: from this runtime's own device identity plus the
/// extension's profile seed. A caller-supplied `endpoint_ref` is only ever
/// compared against that derivation, never used as the scope, so a stale
/// endpoint left behind by a retired `device_id` cannot capture the turn.
///
/// `Ok(None)` means "no verifiable endpoint context": the caller keeps the
/// previous global lookup instead of failing closed on a runtime that was never
/// enrolled (which can derive no endpoint at all).
fn browser_source_turn_observing_endpoint_ref(
    state: &AppState,
    payload: &Value,
) -> Result<Option<String>, String> {
    let profile_seed = browser_registry_optional_string(payload, "profile_seed", 256)?;
    let caller_ref = browser_registry_optional_string(payload, "endpoint_ref", 96)?;
    if profile_seed.is_some() {
        if state.local_device_id.is_none() {
            // A runtime without a device identity derives no endpoint, so there
            // is nothing to verify. Keep the previous behavior for that
            // degraded mode instead of turning it into a new hard failure.
            return Ok(None);
        }
        // Rejects a caller ref that is not the endpoint of this device+profile.
        return browser_registry_authoritative_endpoint_ref(state, payload).map(Some);
    }
    let Some(caller_ref) = caller_ref else {
        return Ok(None);
    };
    // Without a profile seed the reported ref can only be accepted when it
    // names an endpoint this runtime's current device identity owns. Anything
    // else (including an endpoint derived from a retired device_id) could
    // point at another device's browser state and is refused.
    let device_id = state
        .local_device_id
        .as_deref()
        .ok_or_else(|| "browser_endpoint_ref_mismatch".to_owned())?;
    let endpoint = {
        let store = state
            .state_store
            .lock()
            .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
        store.browser_endpoint(caller_ref)?
    };
    match endpoint {
        Some(endpoint) if endpoint.device_id == device_id => Ok(Some(caller_ref.to_owned())),
        _ => Err("browser_endpoint_ref_mismatch".to_owned()),
    }
}

fn extension_browser_endpoint_consent(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "profile_seed",
            "endpoint_ref",
            "expected_consent_revision",
            "expected_revision",
            "webchat_control_allowed",
            "tool_bridge_allowed",
            "tool_bridge_mutation_allowed",
            "observed_at",
        ],
    )?;
    let endpoint_ref = browser_registry_authoritative_endpoint_ref(state, payload)?;
    let expected_revision = match payload
        .get("expected_consent_revision")
        .or_else(|| payload.get("expected_revision"))
        .and_then(Value::as_i64)
    {
        Some(value) if value >= 0 => value,
        _ => return Err("browser_expected_consent_revision_required".to_owned()),
    };
    let webchat_control_allowed = browser_registry_bool(payload, "webchat_control_allowed")?;
    let tool_bridge_allowed = browser_registry_bool(payload, "tool_bridge_allowed")?;
    let tool_bridge_mutation_allowed =
        browser_registry_bool(payload, "tool_bridge_mutation_allowed")?;
    let _mutation_gate = state
        .browser_mutation_gate
        .write()
        .map_err(|_| "browser_mutation_gate_unavailable".to_owned())?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let endpoint = store.set_browser_endpoint_consent(BrowserEndpointConsentInput {
        endpoint_ref: &endpoint_ref,
        expected_revision,
        webchat_control_allowed,
        tool_bridge_allowed,
        tool_bridge_mutation_allowed,
        observed_at,
    })?;
    Ok(json!({
        "ok": true,
        "endpoint": browser_endpoint_http_json(endpoint),
    }))
}

fn extension_browser_provider_observe(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "profile_seed",
            "endpoint_ref",
            "provider",
            "adapter_protocol_version",
            "observation_generation",
            "capabilities",
            "observed_at",
        ],
    )?;
    let endpoint_ref = browser_registry_authoritative_endpoint_ref(state, payload)?;
    let provider = browser_registry_string(payload, "provider", 32)?;
    let adapter_protocol_version =
        browser_registry_positive_i64(payload, "adapter_protocol_version")?;
    let observation_generation = browser_registry_positive_i64(payload, "observation_generation")?;
    let capabilities = payload
        .get("capabilities")
        .filter(|value| value.is_object())
        .ok_or_else(|| "browser_capabilities_invalid".to_owned())?;
    let capabilities_json = serde_json::to_string(capabilities)
        .map_err(|_| "browser_capabilities_invalid".to_owned())?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let provider_state = store.observe_browser_provider(BrowserProviderObservationInput {
        endpoint_ref: &endpoint_ref,
        provider,
        adapter_protocol_version,
        observation_generation,
        capabilities_json: &capabilities_json,
        observed_at,
    })?;
    Ok(json!({
        "ok": true,
        "provider_state": {
            "endpoint_ref": provider_state.endpoint_ref,
            "provider": provider_state.provider,
            "adapter_protocol_version": provider_state.adapter_protocol_version,
            "observation_generation": provider_state.observation_generation,
            "capabilities": serde_json::from_str::<Value>(&provider_state.capabilities_json)
                .unwrap_or_else(|_| json!({})),
            "observed_at": provider_state.observed_at,
        }
    }))
}

fn extension_browser_resource_observe(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "profile_seed",
            "endpoint_ref",
            "provider",
            "kind",
            "parent_ref",
            "native_identity",
            "display_label",
            "canonical_url",
            "reservation_ref",
            "observation_generation",
            "observed_at",
        ],
    )?;
    let endpoint_ref = browser_registry_authoritative_endpoint_ref(state, payload)?;
    let provider = browser_registry_string(payload, "provider", 32)?;
    let kind = browser_registry_string(payload, "kind", 16)?;
    let observed_parent_ref = browser_registry_optional_string(payload, "parent_ref", 96)?;
    let native_identity = browser_registry_string(payload, "native_identity", 1024)?;
    let display_label = browser_registry_optional_string(payload, "display_label", 256)?;
    let canonical_url = browser_registry_optional_string(payload, "canonical_url", 2048)?;
    let reservation_ref = browser_registry_optional_string(payload, "reservation_ref", 96)?;
    if canonical_url.is_some_and(|value| !value.starts_with("https://")) {
        return Err("browser_canonical_url_invalid".to_owned());
    }
    if provider == "chatgpt"
        && kind == "session"
        && reservation_ref.is_some()
        && canonical_url.is_some_and(|value| value.starts_with("https://chatgpt.com/c/WEB:"))
    {
        return Err("browser_session_identity_provisional".to_owned());
    }
    let observation_generation = browser_registry_positive_i64(payload, "observation_generation")?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let reservation = if let Some(reservation_ref) = reservation_ref {
        if kind != "session" || !reservation_ref.starts_with("bsr_") {
            return Err("browser_session_reservation_ref_invalid".to_owned());
        }
        let reservation = store
            .browser_session_reservation(reservation_ref)?
            .ok_or_else(|| "browser_session_reservation_not_found".to_owned())?;
        if reservation.endpoint_ref != endpoint_ref
            || reservation.provider != provider
            || reservation.expected_generation != observation_generation
        {
            return Err("browser_session_materialization_scope_mismatch".to_owned());
        }
        let expected_parent = reservation
            .space_ref
            .as_deref()
            .unwrap_or(&reservation.account_ref);
        if !matches!(
            observed_parent_ref,
            Some(parent)
                if parent == expected_parent || parent == reservation.account_ref.as_str()
        ) {
            return Err("browser_session_materialization_scope_mismatch".to_owned());
        }
        Some(reservation)
    } else {
        None
    };
    let parent_ref = reservation
        .as_ref()
        .map(|reservation| {
            reservation
                .space_ref
                .as_deref()
                .unwrap_or(&reservation.account_ref)
        })
        .or(observed_parent_ref);
    let resource = store.observe_browser_resource(BrowserResourceObservationInput {
        endpoint_ref: &endpoint_ref,
        provider,
        kind,
        parent_ref,
        native_identity,
        display_label,
        observation_generation,
        observed_at,
    })?;
    if let Some(canonical_url) = canonical_url {
        if !matches!(kind, "account" | "space" | "session") {
            return Err("browser_canonical_url_kind_invalid".to_owned());
        }
        store.upsert_browser_resource_locator(
            &resource.resource_ref,
            canonical_url,
            observation_generation,
            observed_at,
        )?;
    }
    let materialized_reservation = if let Some(reservation) = reservation {
        Some(store.materialize_browser_session_reservation(
            &reservation.reservation_ref,
            &resource.resource_ref,
            observed_at,
        )?)
    } else {
        None
    };
    let pending_dispatch = if kind == "session" {
        store.pending_browser_dispatch_for_session(&resource.resource_ref)?
    } else {
        None
    };
    Ok(json!({
        "ok": true,
        "pending_dispatch": pending_dispatch.map(|dispatch| json!({
            "dispatch_id": dispatch.dispatch_id,
            "accepted_user_message_ref": dispatch.accepted_user_message_ref,
            "generation": dispatch.expected_generation,
        })),
        "resource": browser_resource_http_json(resource),
        "reservation": materialized_reservation.map(|reservation| json!({
            "reservation_ref": reservation.reservation_ref,
            "state": reservation.state,
            "session_ref": reservation.session_ref,
        })),
    }))
}

/// Trusted Extension IPC: bind one accepted ChatGPT user turn to the exact
/// registered session. The identity is durable StateStore state (only the
/// user-text digest is stored) so current-conversation mutations survive a
/// runtime restart and expire after the 24h retention window.
fn extension_browser_source_turn_observe(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "canonical_url",
            "user_text",
            "profile_seed",
            "endpoint_ref",
            "observed_at",
        ],
    )?;
    let canonical_url = browser_registry_string(payload, "canonical_url", 2048)?;
    let user_text = browser_registry_string(payload, "user_text", MAX_BROWSER_RESULT_TEXT_BYTES)?;
    if !canonical_url.starts_with("https://chatgpt.com/") {
        return Err("browser_canonical_url_invalid".to_owned());
    }
    // Mention-only text canonicalizes to "" and would collide with every
    // other mention-only turn; it is not source-turn evidence (#741).
    if mcp::canonical_source_turn_text(user_text).is_empty() {
        return Err("browser_user_text_invalid".to_owned());
    }
    let user_text_sha256 = mcp::source_turn_sha256(user_text);
    // #734: the endpoint that is reporting the turn is derived and verified
    // server-side before it is used as a lookup scope; a caller-supplied ref is
    // never taken as the scope.
    let observing_endpoint_ref = browser_source_turn_observing_endpoint_ref(state, payload)?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let scoped_session_ref = match observing_endpoint_ref.as_deref() {
        Some(endpoint_ref) => store.browser_current_generation_source_session_ref_for_endpoint(
            canonical_url,
            endpoint_ref,
        )?,
        None => None,
    };
    let session_ref = match scoped_session_ref {
        Some(session_ref) => session_ref,
        None => resolve_global_source_session_ref(&mut store, canonical_url, &user_text_sha256)?,
    };
    let session = store
        .browser_resource(&session_ref)?
        .ok_or_else(|| "browser_source_session_not_found".to_owned())?;
    if session.kind != "session" || session.provider != "chatgpt" {
        return Err("browser_source_session_not_found".to_owned());
    }
    let expected_generation = session.observation_generation;
    store.observe_browser_source_turn(
        &session_ref,
        expected_generation,
        &user_text_sha256,
        observed_at,
    )?;
    let relayed_source_turn_candidate = store
        .relayed_source_turn_candidate(
            &session_ref,
            state.local_device_id.as_deref(),
            observed_at,
            mcp::RELAYED_SOURCE_TURN_DEFAULT_TTL_MS,
        )
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            json!({
                "owning_device_id": state.local_device_id.as_deref(),
                "session_ref": session_ref,
                "endpoint_ref": session.endpoint_ref,
                "provider": session.provider,
                "user_text_sha256": user_text_sha256,
                "observation_generation": expected_generation,
                "expected_generation": expected_generation,
                "observed_at": observed_at,
                "expires_at": observed_at.saturating_add(mcp::RELAYED_SOURCE_TURN_DEFAULT_TTL_MS),
                "ttl_ms": mcp::RELAYED_SOURCE_TURN_DEFAULT_TTL_MS,
            })
        });
    Ok(json!({
        "ok": true,
        "session_ref": session_ref,
        "expected_generation": expected_generation,
        "relayed_source_turn_candidate": relayed_source_turn_candidate,
    }))
}

/// Device-global fallback of `source_turn.observe` (#734, #771).
///
/// Used when the observing endpoint has no current session for the URL (or when
/// the caller supplied no verifiable endpoint context). The contract here is
/// unchanged from before endpoint scoping existed: zero current sessions is the
/// brand-new-chat case, several are ambiguous, and nothing is picked by recency.
fn resolve_global_source_session_ref(
    store: &mut crate::state_store::StateStore,
    canonical_url: &str,
    user_text_sha256: &str,
) -> Result<String, String> {
    if let Some(session_ref) = store.browser_current_generation_source_session_ref(canonical_url)? {
        return Ok(session_ref);
    }
    // #771: no current-generation session resolves this conversation URL. Only a
    // URL with no session row at all is the brand-new-chat case whose first turn
    // cannot bind yet. The classification must never replace the typed
    // rejection: two historical sessions for one URL are
    // `browser_canonical_url_ambiguous` here (#734/#740), and the extension
    // retries only on `browser_source_session_not_found`, so an ambiguity or
    // store error is classified as "not the brand-new-chat case" and the
    // rejection below stays byte-identical.
    let unregistered = matches!(
        store.browser_session_ref_for_canonical_url(canonical_url),
        Ok(None)
    );
    if unregistered {
        // Diagnostic evidence only: recording must never replace the typed
        // registry rejection the extension retries on.
        let _ = store.record_unregistered_browser_source_turn(
            "chatgpt",
            user_text_sha256,
            mcp::browser_epoch_ms(),
        );
    }
    Err("browser_source_session_not_found".to_owned())
}

fn extension_browser_archive_claim(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(payload, &["operation", "canonical_url", "observed_at"])?;
    let canonical_url = browser_registry_string(payload, "canonical_url", 2048)?;
    if !canonical_url.starts_with("https://chatgpt.com/") {
        return Err("browser_canonical_url_invalid".to_owned());
    }
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let Some(session_ref) = store.browser_session_ref_for_canonical_url(canonical_url)? else {
        return Ok(json!({"ok": true, "claimed": false}));
    };
    let Some(intent) = store.claim_browser_session_archive_intent(&session_ref, observed_at)?
    else {
        return Ok(json!({"ok": true, "claimed": false}));
    };
    Ok(json!({
        "ok": true,
        "claimed": true,
        "archive_ref": intent.archive_ref,
        "session_ref": intent.session_ref,
        "expected_generation": intent.execution_generation,
        "claim_attempt": intent.claim_attempt,
        "state": intent.state,
    }))
}

fn extension_browser_archive_begin(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "archive_ref",
            "observed_generation",
            "claim_attempt",
            "observed_at",
        ],
    )?;
    let archive_ref = browser_registry_string(payload, "archive_ref", 96)?;
    let observed_generation = browser_registry_positive_i64(payload, "observed_generation")?;
    let claim_attempt = browser_registry_positive_i64(payload, "claim_attempt")?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let intent = store.begin_browser_session_archive_intent(
        archive_ref,
        observed_generation,
        claim_attempt,
        observed_at,
    )?;
    Ok(json!({
        "ok": true,
        "archive_ref": intent.archive_ref,
        "state": intent.state,
        "claim_attempt": intent.claim_attempt,
    }))
}

fn extension_browser_archive_complete(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "archive_ref",
            "observed_generation",
            "claim_attempt",
            "command_accepted",
            "browser_online",
            "resource_available",
            "rejected",
            "stable_resource_ref_observed",
            "lifecycle_observed",
            "observed_at",
        ],
    )?;
    let archive_ref = browser_registry_string(payload, "archive_ref", 96)?;
    let observed_generation = browser_registry_positive_i64(payload, "observed_generation")?;
    let claim_attempt = browser_registry_positive_i64(payload, "claim_attempt")?;
    let command_accepted = browser_registry_bool(payload, "command_accepted")?;
    let browser_online = browser_registry_bool(payload, "browser_online")?;
    let resource_available = browser_registry_bool(payload, "resource_available")?;
    let rejected = browser_registry_bool(payload, "rejected")?;
    let stable_resource_ref_observed =
        browser_registry_bool(payload, "stable_resource_ref_observed")?;
    let lifecycle_observed = browser_registry_bool(payload, "lifecycle_observed")?;
    let delivery_state = if command_accepted
        && browser_online
        && resource_available
        && !rejected
        && stable_resource_ref_observed
        && lifecycle_observed
    {
        BrowserDeliveryState::Applied
    } else if !command_accepted {
        BrowserDeliveryState::NotApplied
    } else if !browser_online {
        BrowserDeliveryState::BrowserOffline
    } else if !resource_available {
        BrowserDeliveryState::ResourceUnavailable
    } else if rejected {
        BrowserDeliveryState::Rejected
    } else {
        BrowserDeliveryState::Uncertain
    };
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let intent = store.complete_browser_session_archive_intent(
        archive_ref,
        observed_generation,
        claim_attempt,
        delivery_state,
        observed_at,
    )?;
    Ok(json!({
        "ok": true,
        "archive_ref": intent.archive_ref,
        "state": intent.state,
        "retryable": intent.state == "pending",
    }))
}

/// Trusted Extension IPC: settle one exact applied browser dispatch with the
/// finalized worker assistant turn. This is not a public MCP tool and adds no
/// Edge contract surface. Matching is exact (provider + session + accepted
/// user-message ref + generation owner); missing/unknown identity skips.
fn extension_browser_dispatch_result(
    state: &AppState,
    payload: &Value,
    observed_at: i64,
) -> Result<Value, String> {
    browser_registry_allow_fields(
        payload,
        &[
            "operation",
            "dispatch_id",
            "provider",
            "session_ref",
            "expected_generation",
            "accepted_user_message_ref",
            "assistant_message_ref",
            "assistant_text",
            "observed_at",
        ],
    )?;
    let dispatch_id = browser_registry_string(payload, "dispatch_id", 96)?;
    let provider = browser_registry_string(payload, "provider", 32)?;
    let session_ref = browser_registry_string(payload, "session_ref", 96)?;
    let expected_generation = browser_registry_positive_i64(payload, "expected_generation")?;
    let accepted_user_message_ref =
        browser_registry_string(payload, "accepted_user_message_ref", 512)?;
    let assistant_message_ref = browser_registry_string(payload, "assistant_message_ref", 512)?;
    let assistant_text =
        browser_registry_string(payload, "assistant_text", MAX_BROWSER_RESULT_TEXT_BYTES)?;
    let mut store = state
        .state_store
        .lock()
        .map_err(|_| "browser_registry_store_unavailable".to_owned())?;
    let record = store.settle_browser_dispatch_result_for_dispatch(
        dispatch_id,
        BrowserDispatchResultInput {
            provider,
            session_ref,
            expected_generation,
            accepted_user_message_ref,
            assistant_message_ref,
            assistant_text,
            observed_at,
        },
    )?;
    Ok(json!({
        "ok": true,
        "dispatch_id": record.dispatch.dispatch_id,
        "provider": record.dispatch.provider,
        "session_ref": record.dispatch.target_session_ref,
        "result_settled": record.dispatch.result_assistant_message_ref.is_some(),
        "result_turn_message_id": record.turn_message_id,
        "result_evidence_id": record.evidence_id,
        "replayed": record.replayed,
    }))
}

fn browser_registry_allow_fields(payload: &Value, allowed: &[&str]) -> Result<(), String> {
    let object = payload
        .as_object()
        .ok_or_else(|| "browser_registry_invalid_json".to_owned())?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("browser_registry_params_invalid".to_owned());
    }
    Ok(())
}

fn browser_registry_string<'a>(
    payload: &'a Value,
    field: &str,
    max_bytes: usize,
) -> Result<&'a str, String> {
    let value = payload
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("browser_{field}_required"))?;
    if value.is_empty()
        || value.len() > max_bytes
        || value != value.trim()
        || value.chars().any(char::is_control)
    {
        return Err(format!("browser_{field}_invalid"));
    }
    Ok(value)
}

fn browser_registry_optional_string<'a>(
    payload: &'a Value,
    field: &str,
    max_bytes: usize,
) -> Result<Option<&'a str>, String> {
    match payload.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.is_empty()
                || value.len() > max_bytes
                || value != value.trim()
                || value.chars().any(char::is_control)
            {
                return Err(format!("browser_{field}_invalid"));
            }
            Ok(Some(value))
        }
        Some(_) => Err(format!("browser_{field}_invalid")),
    }
}

fn browser_registry_bool(payload: &Value, field: &str) -> Result<bool, String> {
    payload
        .get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("browser_{field}_invalid"))
}

fn browser_registry_positive_i64(payload: &Value, field: &str) -> Result<i64, String> {
    match payload.get(field).and_then(Value::as_i64) {
        Some(value) if value >= 1 => Ok(value),
        _ => Err(format!("browser_{field}_invalid")),
    }
}

fn browser_registry_http_store_error(code: &str) -> Response {
    let status = if code.ends_with("_not_found") {
        StatusCode::NOT_FOUND
    } else if code.contains("stale_")
        || code.contains("_ambiguous")
        || code.contains("_conflict")
        || code.contains("_mismatch")
        || code.contains("_hierarchy_")
        || code.contains("_parent_")
        || code == "browser_device_identity_unavailable"
    {
        StatusCode::CONFLICT
    } else if code == "browser_registry_store_unavailable" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    };
    browser_registry_http_error(status, code)
}

fn browser_registry_http_error(status: StatusCode, code: &str) -> Response {
    json_response(status, &json!({"ok": false, "code": code}))
}

fn browser_endpoint_http_json(endpoint: crate::state_store::BrowserEndpointRecord) -> Value {
    json!({
        "endpoint_ref": endpoint.endpoint_ref,
        "device_id": endpoint.device_id,
        "browser_family": endpoint.browser_family,
        "extension_version": endpoint.extension_version,
        "consent": {
            "webchat_control": true,
            "tool_bridge": endpoint.tool_bridge_allowed,
            "tool_bridge_workstation_mutation": endpoint.tool_bridge_mutation_allowed,
            "revision": endpoint.consent_revision,
        },
        "consent_revision": endpoint.consent_revision,
        "first_observed_at": endpoint.first_observed_at,
        "last_observed_at": endpoint.last_observed_at,
    })
}

fn browser_resource_http_json(resource: crate::state_store::BrowserResourceRecord) -> Value {
    json!({
        "resource_ref": resource.resource_ref,
        "endpoint_ref": resource.endpoint_ref,
        "provider": resource.provider,
        "kind": resource.kind,
        "parent_ref": resource.parent_ref,
        "display_label": resource.display_label,
        "observation_generation": resource.observation_generation,
        "first_observed_at": resource.first_observed_at,
        "last_observed_at": resource.last_observed_at,
    })
}

async fn get_extension_fleet(State(state): State<AppState>) -> Response {
    if !state.trusted_extension_ipc {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let result = match run_business_blocking(|| {
        let paths = RuntimePaths::discover()?;
        crate::worker::extension_fleet_snapshot(&paths)
    })
    .await
    {
        Ok(result) => result,
        Err(_) => return business_blocking_overloaded_response("/extension/fleet"),
    };
    match result {
        Ok(Ok(payload)) => json_response(StatusCode::OK, &payload),
        Ok(Err(error)) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok": false, "code": "device_inventory_unavailable", "error": error}),
        ),
        Err(error) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok": false, "code": "device_inventory_unavailable", "error": error.to_string()}),
        ),
    }
}

async fn post_extension_continuity_turn(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body.len() > MAX_REQUEST_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"ok": false, "error": "invalid_json"}),
            );
        }
    };
    let required = |name: &str| {
        payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let Some(continuity_id) = required("continuity_id") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "continuity_id_required"}),
        );
    };
    let Some(conversation_id) = required("conversation_id") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "conversation_id_required"}),
        );
    };
    let Some(message_id) = required("message_id") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "message_id_required"}),
        );
    };
    let Some(role) = required("role") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "role_required"}),
        );
    };
    let Some(text) = required("text") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "text_required"}),
        );
    };
    if continuity_id.len() > 160
        || conversation_id.len() > 256
        || message_id.len() > 256
        || text.len() > 64 * 1024
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "continuity_field_too_large"}),
        );
    }
    let observed_at = payload
        .get("observed_at")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX)
        });
    let workspace_id = payload.get("workspace_id").and_then(Value::as_str);
    let project_id = payload.get("project_id").and_then(Value::as_str);
    let title = payload.get("title").and_then(Value::as_str);
    let fingerprint = payload.get("fingerprint").and_then(Value::as_str);
    let ExtensionContinuityScopeFields {
        session_ref,
        provider,
        account_ref,
        space_ref,
    } = match parse_extension_continuity_scope_fields(&payload) {
        Ok(fields) => fields,
        Err(response) => return *response,
    };
    let continuity_id = continuity_id.to_owned();
    let conversation_id = conversation_id.to_owned();
    let message_id = message_id.to_owned();
    let role = role.to_owned();
    let text = text.to_owned();
    let workspace_id = workspace_id.map(str::to_owned);
    let project_id = project_id.map(str::to_owned);
    let title = title.map(str::to_owned);
    let fingerprint = fingerprint.map(str::to_owned);
    let state_store = state.state_store.clone();
    // #1038: the store is a std Mutex over SQLite (busy_timeout 5 s); keep
    // the wait and the write off the async workers like the other store routes.
    match run_business_blocking(move || {
        let appended = match state_store.lock() {
            Ok(mut store) => {
                match resolve_extension_continuity_scope(
                    &store,
                    session_ref.as_deref(),
                    provider.as_deref(),
                    account_ref.as_deref(),
                    space_ref.as_deref(),
                ) {
                    Ok(resolved_scope) => {
                        let scope = resolved_scope.as_scope();
                        store.append_continuity_turn_scoped(
                            ContinuityTurnInput {
                                continuity_id: &continuity_id,
                                conversation_id: &conversation_id,
                                workspace_id: workspace_id.as_deref(),
                                project_id: project_id.as_deref(),
                                title: title.as_deref(),
                                message_id: &message_id,
                                role: &role,
                                text: &text,
                                fingerprint: fingerprint.as_deref(),
                                observed_at,
                            },
                            scope,
                        )
                    }
                    Err(error) => Err(error),
                }
            }
            Err(_) => Err("continuity_store_lock_poisoned".to_owned()),
        };
        match appended {
            Ok((inserted, owner)) => {
                let canonicalized = owner != continuity_id;
                json_response(
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "continuity_id": owner,
                        "inserted": inserted,
                        "canonicalized": canonicalized,
                    }),
                )
            }
            Err(error) => json_response(
                if matches!(
                    error.as_str(),
                    "continuity_binding_ambiguous"
                        | "continuity_account_mismatch"
                        | "continuity_session_unknown"
                        | "continuity_account_scope_unavailable"
                ) {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                },
                &json!({"ok": false, "error": error}),
            ),
        }
    })
    .await
    {
        Ok(res) => res.unwrap_or_else(continuity_task_failed),
        Err(_) => business_blocking_overloaded_response("/extension/continuity/turn"),
    }
}

enum ExtensionContinuityScope {
    None,
    Resolved(crate::state_store::ResolvedContinuityScope),
    Explicit {
        provider: String,
        account_ref: String,
        space_ref: Option<String>,
    },
}

impl ExtensionContinuityScope {
    fn as_scope(&self) -> Option<crate::state_store::ContinuityAccountScope<'_>> {
        match self {
            Self::None => None,
            Self::Resolved(resolved) => Some(resolved.as_scope()),
            Self::Explicit {
                provider,
                account_ref,
                space_ref,
            } => Some(crate::state_store::ContinuityAccountScope {
                provider,
                account_ref,
                space_ref: space_ref.as_deref(),
                session_ref: None,
            }),
        }
    }

    fn session_ref(&self) -> Option<(&str, &str, &str)> {
        match self {
            Self::Resolved(resolved) => Some((
                &resolved.provider,
                &resolved.session_ref,
                &resolved.account_ref,
            )),
            _ => None,
        }
    }
}

struct ExtensionContinuityScopeFields {
    session_ref: Option<String>,
    provider: Option<String>,
    account_ref: Option<String>,
    space_ref: Option<String>,
}

fn parse_extension_continuity_scope_fields(
    payload: &Value,
) -> Result<ExtensionContinuityScopeFields, Box<Response>> {
    let optional = |name: &str| {
        payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let session_ref = optional("session_ref");
    let provider = optional("provider");
    let account_ref = optional("account_ref").or_else(|| optional("account"));
    let space_ref = optional("space_ref");
    if session_ref.as_ref().is_some_and(|v| v.len() > 160)
        || provider.as_ref().is_some_and(|v| v.len() > 32)
        || account_ref.as_ref().is_some_and(|v| v.len() > 256)
        || space_ref.as_ref().is_some_and(|v| v.len() > 256)
    {
        return Err(Box::new(json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "continuity_field_too_large"}),
        )));
    }
    Ok(ExtensionContinuityScopeFields {
        session_ref,
        provider,
        account_ref,
        space_ref,
    })
}

fn resolve_extension_continuity_scope(
    store: &crate::state_store::StateStore,
    session_ref: Option<&str>,
    provider: Option<&str>,
    account_ref: Option<&str>,
    space_ref: Option<&str>,
) -> Result<ExtensionContinuityScope, String> {
    if let Some(session_ref) = session_ref {
        let Some(resolved) = store.resolve_continuity_scope_for_session(session_ref)? else {
            return Err("continuity_session_unknown".to_owned());
        };
        if provider.is_some_and(|p| p != resolved.provider)
            || account_ref.is_some_and(|a| a != resolved.account_ref)
        {
            return Err("continuity_account_mismatch".to_owned());
        }
        return Ok(ExtensionContinuityScope::Resolved(resolved));
    }
    if let Some(account_ref) = account_ref {
        let account_resource = match store.browser_resource(account_ref) {
            Ok(value) => value,
            Err(error) if error == "browser_resource_ref_invalid" => None,
            Err(error) => return Err(error),
        };
        let Some(resource) = account_resource else {
            return Err("continuity_account_scope_unavailable".to_owned());
        };
        if resource.kind != "account" || provider.is_some_and(|p| p != resource.provider) {
            return Err("continuity_account_mismatch".to_owned());
        }
        return Ok(ExtensionContinuityScope::Explicit {
            provider: resource.provider,
            account_ref: account_ref.to_owned(),
            space_ref: space_ref.map(str::to_owned),
        });
    }
    Ok(ExtensionContinuityScope::None)
}

fn continuity_task_failed(error: tokio::task::JoinError) -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({"ok": false, "error": "continuity_store_task_failed", "message": error.to_string()}),
    )
}

async fn post_extension_continuity_resolve(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body.len() > MAX_REQUEST_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({"ok": false, "error": "invalid_json"}),
            );
        }
    };
    let requested_continuity_id = payload
        .get("continuity_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if requested_continuity_id.is_none() && conversation_id.is_none() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "continuity_id_or_conversation_id_required"}),
        );
    }
    if requested_continuity_id.is_some_and(|value| value.len() > 160)
        || conversation_id.is_some_and(|value| value.len() > 256)
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"ok": false, "error": "continuity_field_too_large"}),
        );
    }
    let ExtensionContinuityScopeFields {
        session_ref,
        provider,
        account_ref,
        space_ref,
    } = match parse_extension_continuity_scope_fields(&payload) {
        Ok(fields) => fields,
        Err(response) => return *response,
    };
    let requested_continuity_id = requested_continuity_id.map(str::to_owned);
    let conversation_id = conversation_id.map(str::to_owned);
    let state_store = state.state_store.clone();
    // #1038: same blocking isolation as the continuity turn route.
    match run_business_blocking(move || {
        let resolved = match state_store.lock() {
            Ok(store) => {
                let resolved_scope = match resolve_extension_continuity_scope(
                    &store,
                    session_ref.as_deref(),
                    provider.as_deref(),
                    account_ref.as_deref(),
                    space_ref.as_deref(),
                ) {
                    Ok(scope) => scope,
                    Err(error)
                        if matches!(
                            error.as_str(),
                            "continuity_account_mismatch"
                                | "continuity_session_unknown"
                                | "continuity_account_scope_unavailable"
                        ) =>
                    {
                        return json_response(
                            StatusCode::CONFLICT,
                            &json!({"ok": false, "error": error}),
                        );
                    }
                    Err(error) => {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            &json!({"ok": false, "error": error}),
                        );
                    }
                };
                let scope = resolved_scope.as_scope();
                let continuity_id = if let Some(continuity_id) = requested_continuity_id {
                    Some(continuity_id)
                } else if let Some(conversation_id) = conversation_id.as_deref() {
                    let (parsed_alias, identities) =
                        crate::mcp::continuity_conversation_identities(conversation_id);
                    if let (Some(reference), Some(s)) = (parsed_alias.as_ref(), scope)
                        && reference.provider != s.provider
                    {
                        return json_response(
                            StatusCode::NOT_FOUND,
                            &json!({"ok": false, "error": "continuity_not_found"}),
                        );
                    }
                    let mut matched_id: Option<String> = None;
                    for identity in &identities {
                        match store.continuity_for_conversation_scoped(identity, scope) {
                            Ok(Some(value)) => {
                                if let Some(reference) = parsed_alias.as_ref()
                                    && identity == &reference.conversation_id
                                    && !store
                                        .continuity_chain_matches_url_provider(
                                            &value,
                                            reference.provider,
                                        )
                                        .unwrap_or(false)
                                {
                                    continue;
                                }
                                match matched_id.as_deref() {
                                    None => matched_id = Some(value),
                                    Some(prev) if prev == value => {}
                                    Some(_) => {
                                        return json_response(
                                            StatusCode::CONFLICT,
                                            &json!({"ok": false, "error": "continuity_ambiguous"}),
                                        );
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) if error == "continuity_binding_ambiguous" => {
                                return json_response(
                                    StatusCode::CONFLICT,
                                    &json!({"ok": false, "error": "continuity_ambiguous"}),
                                );
                            }
                            Err(error) => {
                                return json_response(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    &json!({"ok": false, "error": error}),
                                );
                            }
                        }
                    }
                    if matched_id.is_none() {
                        if let Some((prov, sess_ref, acct_ref)) = resolved_scope.session_ref() {
                            let matched_locator = store
                                .browser_resource_locator(sess_ref)
                                .ok()
                                .flatten()
                                .filter(|locator| {
                                    crate::mcp::browser_url_matches_locator(
                                        conversation_id,
                                        &locator.canonical_url,
                                    )
                                });
                            if let Some(locator) = matched_locator {
                                matched_id = match store.continuity_for_conversation_scoped(
                                    &locator.canonical_url,
                                    scope,
                                ) {
                                    Ok(Some(value)) => Some(value),
                                    Ok(None) => match store.continuity_for_provider_session_scoped(
                                        prov,
                                        sess_ref,
                                        Some(acct_ref),
                                    ) {
                                        Ok(value) => value,
                                        Err(error) if error == "continuity_binding_ambiguous" => {
                                            return json_response(
                                                StatusCode::CONFLICT,
                                                &json!({"ok": false, "error": "continuity_ambiguous"}),
                                            );
                                        }
                                        Err(error) => {
                                            return json_response(
                                                StatusCode::INTERNAL_SERVER_ERROR,
                                                &json!({"ok": false, "error": error}),
                                            );
                                        }
                                    },
                                    Err(error) if error == "continuity_binding_ambiguous" => {
                                        return json_response(
                                            StatusCode::CONFLICT,
                                            &json!({"ok": false, "error": "continuity_ambiguous"}),
                                        );
                                    }
                                    Err(error) => {
                                        return json_response(
                                            StatusCode::INTERNAL_SERVER_ERROR,
                                            &json!({"ok": false, "error": error}),
                                        );
                                    }
                                };
                            }
                        } else if let ExtensionContinuityScope::Explicit {
                            provider: expl_prov,
                            account_ref: expl_acct,
                            ..
                        } = &resolved_scope
                            && let Some(reference) = parsed_alias.as_ref()
                            && reference.provider == expl_prov.as_str()
                        {
                            match store.browser_session_ref_for_canonical_url_for_account(
                                &reference.canonical_url,
                                expl_prov,
                                expl_acct,
                            ) {
                                Ok(Some(sess_ref)) => {
                                    matched_id = match store.continuity_for_provider_session_scoped(
                                        expl_prov,
                                        &sess_ref,
                                        Some(expl_acct),
                                    ) {
                                        Ok(value) => value,
                                        Err(error) if error == "continuity_binding_ambiguous" => {
                                            return json_response(
                                                StatusCode::CONFLICT,
                                                &json!({"ok": false, "error": "continuity_ambiguous"}),
                                            );
                                        }
                                        Err(error) => {
                                            return json_response(
                                                StatusCode::INTERNAL_SERVER_ERROR,
                                                &json!({"ok": false, "error": error}),
                                            );
                                        }
                                    };
                                }
                                Ok(None) => {}
                                Err(error) if error == "browser_canonical_url_ambiguous" => {
                                    return json_response(
                                        StatusCode::CONFLICT,
                                        &json!({"ok": false, "error": "continuity_ambiguous"}),
                                    );
                                }
                                Err(error) => {
                                    return json_response(
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        &json!({"ok": false, "error": error}),
                                    );
                                }
                            }
                        }
                    }
                    matched_id
                } else {
                    None
                };
                match continuity_id {
                    Some(continuity_id) => store.continuity_resume_scoped(&continuity_id, 1, scope),
                    None => Ok(None),
                }
            }
            Err(_) => Err("continuity_store_lock_poisoned".to_owned()),
        };
        match resolved {
            Ok(Some(record)) => json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "continuity_id": record.continuity_id,
                    "status": record.status,
                    "updated_at": record.updated_at
                }),
            ),
            Ok(None) => json_response(
                StatusCode::NOT_FOUND,
                &json!({"ok": false, "error": "continuity_not_found"}),
            ),
            Err(error) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"ok": false, "error": error}),
            ),
        }
    })
    .await
    {
        Ok(res) => res.unwrap_or_else(continuity_task_failed),
        Err(_) => business_blocking_overloaded_response("/extension/continuity/resolve"),
    }
}

pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[derive(Debug, Clone, Default)]
struct PushFilters {
    agent: Option<String>,
    pane: Option<String>,
    workspace: Option<String>,
}

struct PushStreamState {
    cache: Arc<EventCache>,
    cursor_rx: tokio::sync::watch::Receiver<u64>,
    browser_actuation_rx: tokio::sync::watch::Receiver<u64>,
    cursor: u64,
    filters: PushFilters,
    statuses: HashMap<String, String>,
    first: bool,
    /// #768: set once this stream discovered a backend drift; the next poll ends
    /// it instead of continuing to publish on an unadmitted backend.
    fenced: bool,
    overload_retry: bool,
    admission_pool: &'static AdmissionPool,
    admitted: crate::runtime_adapter::RuntimeBackendSelection,
    admitted_config: crate::runtime_adapter::AdmittedBackendConfig,
    last_heartbeat: Instant,
    browser_actuation: BrowserActuationBroker,
    trusted_extension_ipc: bool,
    browser_endpoint_ref: Option<String>,
    endpoint_registered: bool,
    /// #629: identity and open time of this SSE stream, used only for the
    /// content-free `stream_open`/`stream_close` lifecycle log lines.
    stream_id: u64,
    opened_at: Instant,
}

impl PushStreamState {
    /// #632: a browser_endpoint_ref names a specific extension endpoint; only
    /// one that registered in this runtime generation counts as actively
    /// polling. Without an endpoint ref the stream is the global extension
    /// poll and keeps its previous behaviour. An endpoint ref that was supplied
    /// but did not register in this generation must neither note a poll nor
    /// receive actuation, because the broker records a poll on take.
    fn should_count_extension_poll(&self) -> bool {
        match self.browser_endpoint_ref.as_deref() {
            Some(_) => self.endpoint_registered,
            None => true,
        }
    }
}

/// #629: the stream future is dropped both on a normal end and on a client
/// disconnect, so the close side of the SSE timeline belongs in `Drop`.
impl Drop for PushStreamState {
    fn drop(&mut self) {
        if !self.trusted_extension_ipc {
            return;
        }
        let duration_ms = u64::try_from(self.opened_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut fields = vec![
            (
                "endpoint_ref",
                self.browser_endpoint_ref
                    .clone()
                    .unwrap_or_else(|| "-".to_owned()),
            ),
            ("stream_id", self.stream_id.to_string()),
            ("duration_ms", duration_ms.to_string()),
        ];
        if self.browser_endpoint_ref.is_some() {
            fields.push(("endpoint_registered", self.endpoint_registered.to_string()));
        }
        actuation::emit_browser_endpoint_event("stream_close", &fields);
    }
}

async fn push_state(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !request_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // #768 Phase 2 slice 2a: `/push/state` is a pure TUI snapshot. Under
    // `herdr-core` it is refused before `state.cache` is read at all.
    if admitted_backend_is_core(&state) {
        return core_tui_stream_refusal("/push/state", &state);
    }
    if admitted_backend_is_none(&state) {
        return none_terminal_not_configured_response("/push/state");
    }
    json_response(StatusCode::OK, &push_state_payload(&state.cache))
}

async fn post_extension_control_action(State(state): State<AppState>, body: Bytes) -> Response {
    if !state.trusted_extension_ipc {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "outcome": "rejected",
                "delivery_phase": "not_submitted",
                "code": "trusted_extension_ipc_required",
            }),
        );
    }
    // #768 Phase 2 slice 2a: this route executes through the TUI client/cache.
    // Under `herdr-core` it is refused before the body is parsed or
    // `browser_control::execute_action` is reached.
    if admitted_backend_is_core(&state) {
        return core_tui_pane_control_refusal("/extension/control/action", &state);
    }
    if admitted_backend_is_none(&state) {
        return none_terminal_not_configured_response("/extension/control/action");
    }
    if body.len() > MAX_REQUEST_BYTES {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "ok": false,
                "outcome": "rejected",
                "delivery_phase": "not_submitted",
                "code": "request_too_large",
            }),
        );
    }
    let request = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "outcome": "rejected",
                    "delivery_phase": "not_submitted",
                    "code": "invalid_request",
                    "message": "request body must be a JSON object",
                }),
            );
        }
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "outcome": "rejected",
                    "delivery_phase": "not_submitted",
                    "code": "invalid_json",
                    "message": error.to_string(),
                }),
            );
        }
    };
    let blocking_state = state.clone();
    let result = match run_business_blocking(move || {
        browser_control::execute_action(
            &blocking_state.client,
            &blocking_state.cache,
            &blocking_state.prompt,
            &request,
        )
    })
    .await
    {
        Ok(res) => res.unwrap_or_else(|error| {
            json!({
                "ok": false,
                "outcome": "uncertain",
                "delivery_phase": "uncertain",
                "code": "control_task_failed",
                "message": error.to_string(),
            })
        }),
        Err(_) => return business_blocking_overloaded_response("/extension/control/action"),
    };
    json_response(StatusCode::OK, &result)
}

async fn push_events(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !request_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // #768 Phase 2 slice 2: the push stream carries TUI snapshot/event-cursor
    // state, which `herdr-core` does not serve. Refuse before the hello frame.
    if admitted_backend_is_core(&state) {
        return core_tui_stream_refusal("/push/events", &state);
    }
    if admitted_backend_is_none(&state) {
        return none_terminal_not_configured_response("/push/events");
    }
    let filters = PushFilters {
        agent: query.get("agent").filter(|v| !v.is_empty()).cloned(),
        pane: query.get("pane").filter(|v| !v.is_empty()).cloned(),
        workspace: query.get("workspace").filter(|v| !v.is_empty()).cloned(),
    };
    let browser_endpoint_ref = if state.trusted_extension_ipc {
        match query
            .get("browser_endpoint_ref")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
        {
            Some(value) => {
                if crate::state_store::validate_browser_endpoint_ref(value).is_err() {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                Some(value.to_owned())
            }
            None => None,
        }
    } else {
        None
    };
    let endpoint_registered = browser_endpoint_ref
        .as_deref()
        .is_some_and(|value| browser_endpoint_registered_this_generation(&state, value));
    push_events_response(
        state.cache,
        filters,
        state.browser_actuation,
        state.trusted_extension_ipc,
        browser_endpoint_ref,
        endpoint_registered,
        (state.runtime_backend, state.admitted_config),
    )
}

async fn push_mcp_activity(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !request_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let now_ms = epoch_ms();
    let since_raw = query.get("since").or_else(|| query.get("since_ms"));
    let since_ms = since_raw.and_then(|value| value.parse::<u64>().ok());
    let until_ms = query
        .get("until")
        .or_else(|| query.get("until_ms"))
        .map(|value| value.parse::<u64>().ok())
        .unwrap_or(Some(now_ms));
    let (Some(since_ms), Some(until_ms)) = (since_ms, until_ms) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "reason": "bad_window",
                "message": "query since (ms) and optional until (ms) required; until >= since",
            }),
        );
    };
    if until_ms < since_ms {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "reason": "bad_window",
                "message": "query since (ms) and optional until (ms) required; until >= since",
            }),
        );
    }
    let clipped_since = since_ms.max(now_ms.saturating_sub(MAX_MCP_ACTIVITY_LOOKBACK_MS));
    let ua_includes = query
        .get("ua")
        .or_else(|| query.get("ua_includes"))
        .map(String::as_str)
        .unwrap_or("openai-mcp");
    let (count, records) = state.activity.query(clipped_since, until_ms, ua_includes);
    let tools = records
        .into_iter()
        .map(|record| {
            json!({
                "at": iso_from_ms(record.at_ms),
                "tool": record.tool,
                "call": record.call,
                "ua": record.user_agent,
                "status": record.status,
                "transport": record.transport,
                "timing_ms": record.timing_ms,
                "request_id": record.request_id,
            })
        })
        .collect::<Vec<_>>();
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "since": iso_from_ms(clipped_since),
            "until": iso_from_ms(until_ms),
            "since_ms": clipped_since,
            "until_ms": until_ms,
            "ua_includes": if ua_includes.is_empty() { Value::Null } else { json!(ua_includes) },
            "count": count,
            "tools": tools,
        }),
    )
}

fn push_state_payload(cache: &EventCache) -> Value {
    let digest = cache.digest_since(u64::MAX);
    let snapshot = cache.snapshot();
    let agents = push_agent_views(&digest.agents);
    let raw_panes = snapshot
        .get("panes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let panes = raw_panes
        .iter()
        .map(|pane| browser_control::pane_view(cache, pane))
        .collect::<Vec<_>>();
    json!({
        "boot_id": cache.boot_id(),
        "state_seq": digest.cursor,
        "server_time": iso_now(),
        "agents": agents,
        "workspaces": push_workspace_views(&digest.workspaces, &agents, &panes),
        "panes": panes,
    })
}

fn push_events_response(
    cache: Arc<EventCache>,
    filters: PushFilters,
    browser_actuation: BrowserActuationBroker,
    trusted_extension_ipc: bool,
    browser_endpoint_ref: Option<String>,
    endpoint_registered: bool,
    admission: (
        crate::runtime_adapter::RuntimeBackendSelection,
        crate::runtime_adapter::AdmittedBackendConfig,
    ),
) -> Response {
    push_events_response_with_pool(
        cache,
        filters,
        browser_actuation,
        trusted_extension_ipc,
        browser_endpoint_ref,
        endpoint_registered,
        admission,
        &HTTP_ADMISSION_POOL,
    )
}

#[allow(clippy::too_many_arguments)]
fn push_events_response_with_pool(
    cache: Arc<EventCache>,
    filters: PushFilters,
    browser_actuation: BrowserActuationBroker,
    trusted_extension_ipc: bool,
    browser_endpoint_ref: Option<String>,
    endpoint_registered: bool,
    admission: (
        crate::runtime_adapter::RuntimeBackendSelection,
        crate::runtime_adapter::AdmittedBackendConfig,
    ),
    admission_pool: &'static AdmissionPool,
) -> Response {
    let (admitted, admitted_config) = admission;
    // Subscribe before reading the initial digest so an event racing this setup
    // cannot be missed. At worst an already-included event causes one harmless
    // immediate no-op wake on the first loop iteration.
    let cursor_rx = cache.subscribe_cursor();
    let browser_actuation_rx = browser_actuation.subscribe_wake();
    let digest = cache.digest_since(u64::MAX);
    let agents = push_agent_views(&digest.agents);
    let statuses = agents
        .iter()
        .filter_map(|agent| {
            Some((
                agent.get("pane")?.as_str()?.to_owned(),
                agent.get("status")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let stream_id = NEXT_PUSH_STREAM.fetch_add(1, Ordering::Relaxed);
    let opened_at = Instant::now();
    if trusted_extension_ipc && browser_endpoint_ref.is_some() {
        actuation::emit_browser_endpoint_event(
            "stream_open",
            &[
                (
                    "endpoint_ref",
                    browser_endpoint_ref
                        .clone()
                        .unwrap_or_else(|| "-".to_owned()),
                ),
                ("stream_id", stream_id.to_string()),
                ("endpoint_registered", endpoint_registered.to_string()),
            ],
        );
    }
    let state = PushStreamState {
        cache,
        cursor_rx,
        browser_actuation_rx,
        cursor: digest.cursor,
        filters,
        statuses,
        first: true,
        fenced: false,
        overload_retry: false,
        admission_pool,
        admitted,
        admitted_config,
        last_heartbeat: Instant::now(),
        browser_actuation,
        trusted_extension_ipc,
        browser_endpoint_ref,
        endpoint_registered,
        stream_id,
        opened_at,
    };
    let events = stream::unfold(state, |mut state| async move {
        // The `hello` frame is admitted by the router entrypoint. Every later
        // frame re-checks admission after its wake (see the loop below), so a
        // drifted runtime is fenced here once and then ends the stream.
        if state.fenced {
            return None;
        }
        if state.first {
            state.first = false;
            if state.trusted_extension_ipc && state.should_count_extension_poll() {
                // The trusted Extension has already established the SSE stream.
                // Treat that initial hello request as live immediately instead
                // of forcing browser mutations to wait for the first 15s
                // heartbeat before the broker records a poll. A specific
                // endpoint ref only counts once it registered in this runtime
                // generation; an unregistered ref must not note any poll.
                state
                    .browser_actuation
                    .note_extension_poll(state.browser_endpoint_ref.as_deref());
            }
            let digest = state.cache.digest_since(u64::MAX);
            let all_agents = push_agent_views(&digest.agents);
            let panes = state
                .cache
                .snapshot()
                .get("panes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let workspaces = push_workspace_views(&digest.workspaces, &all_agents, &panes);
            let agents = all_agents
                .into_iter()
                .filter(|agent| push_filter_matches(&state.filters, agent))
                .collect::<Vec<_>>();
            let mut hello = json!({
                "protocol": "herdr-mcp-push/v1",
                "boot_id": state.cache.boot_id(),
                "server_time": iso_now(),
                "filters": push_filters_value(&state.filters),
                "agents": agents,
                "workspaces": workspaces,
            });
            if state.trusted_extension_ipc && state.browser_endpoint_ref.is_some() {
                hello["endpoint_registered"] = json!(state.endpoint_registered);
            }
            let mut body = format!("retry: 2000\n\n{}", sse_event("hello", &hello));
            if state.trusted_extension_ipc
                && state.should_count_extension_poll()
                && let Some(command) = state
                    .browser_actuation
                    .take_next_for_extension(state.browser_endpoint_ref.as_deref())
            {
                body.push_str(&sse_event("browser_actuation", &command));
            }
            return Some((Ok::<Bytes, Infallible>(Bytes::from(body)), state));
        }

        loop {
            let heartbeat_wait = SSE_HEARTBEAT.saturating_sub(state.last_heartbeat.elapsed());
            let select_wait = if state.overload_retry {
                heartbeat_wait.min(SSE_OVERLOAD_RETRY_WAIT)
            } else {
                heartbeat_wait
            };
            tokio::select! {
                changed = state.cursor_rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                }
                changed = state.browser_actuation_rx.changed(), if state.trusted_extension_ipc => {
                    if changed.is_err() {
                        return None;
                    }
                }
                _ = tokio::time::sleep(select_wait) => {}
            }
            // #768: the wait above can span a config change, and the wake may be
            // a queued browser command. Re-check admission after every wake,
            // before reading the digest, the pane view or the command queue, so
            // a drifted runtime publishes neither actuation nor pane state. This
            // is the same check the request entrypoint performs: a metadata
            // stamp per wake/heartbeat, re-parsing only after a config change.
            match verify_http_admission_on(
                state.admission_pool,
                &state.admitted,
                &state.admitted_config,
            )
            .await
            {
                Ok(()) => {
                    state.overload_retry = false;
                }
                Err(HttpAdmissionError::ConfigDrift(message)) => {
                    state.fenced = true;
                    let code = crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE;
                    return Some((
                        Ok::<Bytes, Infallible>(Bytes::from(sse_event(
                            "error",
                            &json!({"ok": false, "code": code, "message": message}),
                        ))),
                        state,
                    ));
                }
                Err(HttpAdmissionError::Overloaded(_)) => {
                    state.overload_retry = true;
                    if state.last_heartbeat.elapsed() >= SSE_HEARTBEAT {
                        state.last_heartbeat = Instant::now();
                        return Some((
                            Ok::<Bytes, Infallible>(Bytes::from_static(b": keepalive\n\n")),
                            state,
                        ));
                    }
                    continue;
                }
            }
            let digest = state.cache.digest_since(state.cursor);
            state.cursor = digest.cursor;
            let current_agents = push_agent_views(&digest.agents);
            let mut body = String::new();

            if state.trusted_extension_ipc {
                // The trusted extension is still actively polling this SSE body even
                // when there is no browser command to deliver. Refresh browser-control
                // liveness on every stream poll/heartbeat so an idle healthy stream
                // cannot age past the actuation broker's liveness window and be
                // misclassified as browser_offline between mutations.
                if state.should_count_extension_poll() {
                    state
                        .browser_actuation
                        .note_extension_poll(state.browser_endpoint_ref.as_deref());
                }
                if state.should_count_extension_poll()
                    && let Some(command) = state
                        .browser_actuation
                        .take_next_for_extension(state.browser_endpoint_ref.as_deref())
                {
                    body.push_str(&sse_event("browser_actuation", &command));
                }
            }

            for event in &digest.events {
                if let Some((name, data)) = push_browser_lifecycle_event(event, &state.cache)
                    && push_filter_matches(&state.filters, &data)
                {
                    body.push_str(&sse_event(name, &data));
                }
                if let Some(agent) = push_agent_from_event(event, &digest.agents) {
                    append_push_transition(&mut state, &agent, &mut body);
                }
            }

            // Reconcile against the current cache view after every cursor read.
            // This heals an event-ring gap without opening a second daemon
            // subscription and without replaying settled history.
            for agent in &current_agents {
                append_push_transition(&mut state, agent, &mut body);
            }

            if state.last_heartbeat.elapsed() >= SSE_HEARTBEAT {
                body.push_str(": keepalive\n\n");
                state.last_heartbeat = Instant::now();
            }
            if !body.is_empty() {
                return Some((Ok::<Bytes, Infallible>(Bytes::from(body)), state));
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"))
        .header(
            "cache-control",
            HeaderValue::from_static("no-cache, no-transform"),
        )
        .header("connection", HeaderValue::from_static("keep-alive"))
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(Body::from_stream(events))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn push_browser_lifecycle_event(
    event: &Value,
    cache: &EventCache,
) -> Option<(&'static str, Value)> {
    let raw = event.get("type").and_then(Value::as_str)?;
    let normalized = raw.replace('.', "_");
    let kind = normalized.strip_suffix("_event").unwrap_or(&normalized);
    let at = event.get("at").cloned().unwrap_or_else(|| json!(iso_now()));

    match kind {
        "pane_created"
        | "pane_updated"
        | "pane_focused"
        | "pane_moved"
        | "pane_agent_detected"
        | "pane_agent_status_changed" => {
            let event_pane = event.get("pane")?;
            let pane_id = event
                .get("pane_id")
                .and_then(Value::as_str)
                .or_else(|| event_pane.get("pane_id").and_then(Value::as_str))?;
            // Herdr lifecycle events can be narrower than the authoritative
            // snapshot. Resolve the current pane before deriving target fencing
            // so an incremental update cannot temporarily publish a weaker or
            // mismatched target_revision.
            let snapshot = cache.snapshot();
            let live_pane = snapshot
                .get("panes")
                .and_then(Value::as_array)
                .and_then(|panes| {
                    panes
                        .iter()
                        .find(|pane| pane.get("pane_id").and_then(Value::as_str) == Some(pane_id))
                })
                .unwrap_or(event_pane);
            let pane_data = browser_control::pane_view(cache, live_pane);
            let workspace = event
                .get("workspace_id")
                .and_then(Value::as_str)
                .or_else(|| pane_data.get("workspace_id").and_then(Value::as_str));
            Some((
                "pane_upsert",
                json!({
                    "pane": pane_id,
                    "pane_id": pane_id,
                    "workspace": workspace,
                    "pane_data": pane_data,
                    "at": at,
                }),
            ))
        }
        "pane_closed" | "pane_exited" => {
            let pane_id = event.get("pane_id").and_then(Value::as_str)?;
            Some((
                "pane_removed",
                json!({
                    "pane": pane_id,
                    "pane_id": pane_id,
                    "workspace": event.get("workspace_id").and_then(Value::as_str),
                    "at": at,
                }),
            ))
        }
        "workspace_created"
        | "workspace_updated"
        | "workspace_metadata_updated"
        | "workspace_renamed"
        | "workspace_moved"
        | "workspace_reordered" => {
            let workspace_data = event.get("workspace")?.clone();
            let workspace_id = event
                .get("workspace_id")
                .and_then(Value::as_str)
                .or_else(|| workspace_data.get("workspace_id").and_then(Value::as_str))?;
            Some((
                "workspace_upsert",
                json!({
                    "workspace": workspace_id,
                    "workspace_data": workspace_data,
                    "at": at,
                }),
            ))
        }
        "workspace_closed" => {
            let workspace_id = event.get("workspace_id").and_then(Value::as_str)?;
            Some((
                "workspace_removed",
                json!({
                    "workspace": workspace_id,
                    "at": at,
                }),
            ))
        }
        _ => None,
    }
}

fn append_push_transition(state: &mut PushStreamState, agent: &Value, body: &mut String) {
    let Some(pane) = agent.get("pane").and_then(Value::as_str) else {
        return;
    };
    let Some(status) = agent.get("status").and_then(Value::as_str) else {
        return;
    };
    let previous = state.statuses.get(pane).cloned();
    state.statuses.insert(pane.to_owned(), status.to_owned());
    if !push_filter_matches(&state.filters, agent) {
        return;
    }
    if status == "working" && previous.as_deref() != Some("working") {
        body.push_str(&sse_event("agent_working", agent));
    } else if SETTLED_AGENT_STATES.contains(&status) && previous.as_deref() == Some("working") {
        body.push_str(&sse_event("agent_settled", agent));
    }
}

fn push_agent_from_event(event: &Value, current_agents: &[Value]) -> Option<Value> {
    let pane_id = event.get("pane_id").and_then(Value::as_str).or_else(|| {
        event
            .get("pane")
            .and_then(|pane| pane.get("pane_id"))
            .and_then(Value::as_str)
    })?;
    let pane = event.get("pane").and_then(Value::as_object);
    let current = current_agents.iter().find(|agent| {
        agent.get("pane").and_then(Value::as_str) == Some(pane_id)
            || agent.get("pane_id").and_then(Value::as_str) == Some(pane_id)
    });
    let current_push = current.map(push_agent_view);
    let status = pane
        .and_then(|pane| pane.get("agent_status").or_else(|| pane.get("status")))
        .and_then(normalized_status)
        .or_else(|| {
            current_push
                .as_ref()
                .and_then(|agent| agent.get("status"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?;
    let field = |name: &str| {
        pane.and_then(|pane| pane.get(name).cloned())
            .or_else(|| {
                current_push
                    .as_ref()
                    .and_then(|agent| agent.get(name).cloned())
            })
            .unwrap_or(Value::Null)
    };
    let workspace = event
        .get("workspace_id")
        .cloned()
        .or_else(|| pane.and_then(|pane| pane.get("workspace_id").cloned()))
        .or_else(|| {
            current_push
                .as_ref()
                .and_then(|agent| agent.get("workspace").cloned())
        })
        .unwrap_or(Value::Null);
    Some(json!({
        "agent": pane.and_then(|pane| pane.get("agent").cloned()).or_else(|| current_push.as_ref().and_then(|agent| agent.get("agent").cloned())).unwrap_or(Value::Null),
        "pane": pane_id,
        "status": status,
        "workspace": workspace,
        "cwd": field("cwd"),
        "terminal_title": pane.and_then(|pane| pane.get("terminal_title").cloned()).or_else(|| current_push.as_ref().and_then(|agent| agent.get("terminal_title").cloned())).unwrap_or(Value::Null),
        "seq": pane.and_then(|pane| pane.get("state_change_seq").cloned()).or_else(|| current_push.as_ref().and_then(|agent| agent.get("seq").cloned())).unwrap_or(Value::Null),
        "at": event.get("at").cloned().unwrap_or_else(|| json!(iso_now())),
    }))
}

fn push_agent_views(agents: &[Value]) -> Vec<Value> {
    agents.iter().map(push_agent_view).collect()
}

fn push_agent_view(agent: &Value) -> Value {
    json!({
        "name": agent.get("name").cloned().or_else(|| agent.get("agent").cloned()).unwrap_or(Value::Null),
        "agent": agent.get("name").cloned().or_else(|| agent.get("agent").cloned()).unwrap_or(Value::Null),
        "pane": agent.get("pane").cloned().or_else(|| agent.get("pane_id").cloned()).unwrap_or(Value::Null),
        "status": agent.get("status").and_then(normalized_status).map(Value::String).unwrap_or(Value::Null),
        "workspace": agent.get("workspace").cloned().or_else(|| agent.get("workspace_id").cloned()).unwrap_or(Value::Null),
        "cwd": agent.get("cwd").cloned().or_else(|| agent.get("foreground_cwd").cloned()).unwrap_or(Value::Null),
        "started_at": agent.get("started_at").cloned().unwrap_or(Value::Null),
        "last_activity_at": agent.get("last_activity_at").cloned().unwrap_or(Value::Null),
        "terminal_title": agent.get("terminal_title").cloned().unwrap_or(Value::Null),
        "seq": agent.get("seq").cloned().or_else(|| agent.get("state_change_seq").cloned()).unwrap_or(Value::Null),
    })
}

fn normalized_status(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned).or_else(|| {
        value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn push_workspace_views(workspaces: &[Value], agents: &[Value], panes: &[Value]) -> Vec<Value> {
    let declared_project_keys = push_declared_project_keys(workspaces);
    workspaces
        .iter()
        .filter_map(|workspace| {
            let id = workspace
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| workspace.get("workspace_id").and_then(Value::as_str))?;
            let mut roots = Vec::<String>::new();
            if let Some(projects) = workspace.get("projects").and_then(Value::as_array) {
                for project in projects {
                    if let Some(root) = project.get("root").and_then(Value::as_str)
                        && !roots.iter().any(|known| known == root)
                    {
                        roots.push(root.to_owned());
                    }
                }
            }
            if roots.is_empty()
                && let Some(root) = workspace
                    .get("worktree")
                    .and_then(Value::as_object)
                    .and_then(|worktree| worktree.get("checkout_path"))
                    .and_then(Value::as_str)
                && !root.is_empty()
            {
                roots.push(root.to_owned());
            }
            if roots.is_empty()
                && let Some(cwd) = workspace.get("cwd").and_then(Value::as_str)
            {
                roots.push(cwd.to_owned());
            }
            if roots.is_empty() {
                for agent in agents {
                    if agent.get("workspace").and_then(Value::as_str) != Some(id) {
                        continue;
                    }
                    if let Some(cwd) = agent.get("cwd").and_then(Value::as_str)
                        && !roots.iter().any(|known| known == cwd)
                    {
                        roots.push(cwd.to_owned());
                    }
                }
            }
            if roots.is_empty() {
                for pane in panes {
                    if pane.get("workspace_id").and_then(Value::as_str) != Some(id) {
                        continue;
                    }
                    let cwd = pane
                        .get("cwd")
                        .and_then(Value::as_str)
                        .or_else(|| pane.get("foreground_cwd").and_then(Value::as_str));
                    if let Some(cwd) = cwd
                        && !roots.iter().any(|known| known == cwd)
                    {
                        roots.push(cwd.to_owned());
                    }
                }
            }
            let local_project_key = push_local_project_key(&roots, &declared_project_keys);
            Some(json!({
                "id": id,
                "label": workspace.get("label").cloned().unwrap_or(Value::Null),
                "roots": roots,
                "local_project_key": local_project_key,
            }))
        })
        .collect()
}

fn push_declared_project_keys(workspaces: &[Value]) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    for workspace in workspaces {
        let Some(worktree) = workspace.get("worktree").and_then(Value::as_object) else {
            continue;
        };
        let Some(repo_key) = worktree
            .get("repo_key")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let project_key = declared_git_project_key(repo_key);
        for root in ["checkout_path", "repo_root"]
            .into_iter()
            .filter_map(|field| worktree.get(field).and_then(Value::as_str))
            .filter(|value| !value.is_empty())
        {
            keys.insert(root.to_owned(), project_key.clone());
        }
    }
    keys
}

fn push_local_project_key(
    roots: &[String],
    declared_project_keys: &HashMap<String, String>,
) -> Option<String> {
    let keys = roots
        .iter()
        .filter(|root| !root.is_empty())
        .map(|root| project_key_from_declared_or_directory(root, declared_project_keys))
        .collect::<BTreeSet<_>>();
    (keys.len() == 1).then(|| keys.into_iter().next().unwrap())
}

fn declared_git_project_key(repo_key: &str) -> String {
    format!("git:{repo_key}")
}

/// In-memory fallback for one root. A declared `git:` key wins; otherwise the
/// label is `dir:<root>`. This function must not stat the root or invoke git.
/// `push_local_project_key_never_rediscovers_git_from_disk` is the regression
/// gate for that boundary.
fn project_key_from_declared_or_directory(
    root: &str,
    declared_project_keys: &HashMap<String, String>,
) -> String {
    declared_project_keys
        .get(root)
        .cloned()
        .unwrap_or_else(|| format!("dir:{root}"))
}

fn push_filter_matches(filters: &PushFilters, data: &Value) -> bool {
    if let Some(workspace) = &filters.workspace
        && data.get("workspace").and_then(Value::as_str) != Some(workspace.as_str())
    {
        return false;
    }
    if let Some(pane) = &filters.pane
        && data.get("pane").and_then(Value::as_str) != Some(pane.as_str())
    {
        return false;
    }
    if let Some(agent) = &filters.agent {
        let want = agent
            .split_once(':')
            .map(|(_, suffix)| suffix)
            .unwrap_or(agent);
        let actual = data
            .get("agent")
            .or_else(|| data.get("name"))
            .and_then(Value::as_str);
        if actual != Some(agent.as_str()) && actual != Some(want) {
            return false;
        }
    }
    true
}

fn push_filters_value(filters: &PushFilters) -> Value {
    json!({
        "agent": filters.agent,
        "pane": filters.pane,
        "workspace": filters.workspace,
    })
}

fn sse_event(event: &str, data: &Value) -> String {
    let data = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_owned());
    format!("event: {event}\ndata: {data}\n\n")
}

fn iso_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Process-wide start timestamp of this runtime generation.
static RUNTIME_STARTED_AT_MS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();

/// Bounded diagnostics for a rejected trusted-extension registry operation.
///
/// Only the stable operation label and the typed error code are logged: never
/// the conversation URL, the user or assistant text, or any identity carried in
/// the same payload. One line per minute keeps a hostile or looping caller from
/// turning a rejected observation into an unbounded log source.
const BROWSER_REGISTRY_LOG_INTERVAL_MS: u64 = 60_000;
static LAST_BROWSER_REGISTRY_LOG_MS: AtomicU64 = AtomicU64::new(0);

fn log_browser_registry_rejection(operation: &'static str, code: &str) {
    let now = epoch_ms();
    let last = LAST_BROWSER_REGISTRY_LOG_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < BROWSER_REGISTRY_LOG_INTERVAL_MS {
        return;
    }
    if LAST_BROWSER_REGISTRY_LOG_MS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    eprintln!("herdr-mcp: browser registry rejected operation={operation} code={code}");
}

fn runtime_started_at_ms() -> i64 {
    *RUNTIME_STARTED_AT_MS.get_or_init(|| i64::try_from(epoch_ms()).unwrap_or(i64::MAX))
}

/// Tolerated clock skew between an extension-supplied `observed_at` and the
/// runtime clock. Equals `BROWSER_EXTENSION_LIVE_WINDOW` (20s,
/// `mcp_http/actuation.rs:32`).
const BROWSER_ENDPOINT_OBSERVATION_SKEW_MS: i64 = 20_000;

/// #632: the state DB persists across runtime generations, so membership alone
/// is not enough; the endpoint must have been registered/observed in this
/// runtime generation.
fn browser_endpoint_registered_this_generation(state: &AppState, endpoint_ref: &str) -> bool {
    let Ok(store) = state.state_store.lock() else {
        return false;
    };
    match store.browser_endpoint(endpoint_ref) {
        Ok(Some(record)) => {
            record.last_observed_at
                >= runtime_started_at_ms() - BROWSER_ENDPOINT_OBSERVATION_SKEW_MS
        }
        _ => false,
    }
}

fn iso_from_ms(value: u64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(value) * 1_000_000)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

async fn health(State(state): State<AppState>) -> Response {
    // #768 Phase 2 slice 2a: a Core-admitted candidate has no TUI event cache,
    // so it reports an explicit `not_applicable` scope instead of the TUI
    // diagnostics. TUI health output is unchanged, and both backends expose
    // their process-admitted backend identity so `status`/`doctor` can observe
    // live admission without guessing from config alone.
    let mut payload = if admitted_backend_is_core(&state) {
        runtime_meta::health_fields_for_core(Some(&state.exec))
    } else if admitted_backend_is_none(&state) {
        runtime_meta::health_fields_for_none(Some(&state.exec))
    } else {
        runtime_meta::health_fields(&state.cache, Some(&state.exec))
    };
    let mut backend_summary = state.runtime_backend.summary_json();
    if let Some(object) = backend_summary.as_object_mut() {
        object.insert("process_admission".to_owned(), json!("admitted"));
    }
    payload.insert("runtime_backend".to_owned(), backend_summary);
    payload.insert(
        "mcp".to_owned(),
        json!({
            "url": format!("http://127.0.0.1:{}/mcp", state.listen_port),
            "local_auth": "loopback_open",
        }),
    );
    let tailnet_snapshot = state
        .tailnet_status
        .read()
        .map(|guard| serde_json::to_value(&*guard).unwrap_or_else(|_| json!({"state": "unknown"})))
        .unwrap_or_else(|_| json!({"state": "unknown"}));
    payload.insert("tailnet".to_owned(), tailnet_snapshot);
    if let Some(host_status) = &state.host_status
        && let Ok(guard) = host_status.read()
    {
        payload.insert("single_host".to_owned(), guard.health_json());
        if let Some(controller) = guard.tcc.as_ref() {
            payload.insert(
                "tcc_authorization".to_owned(),
                controller.snapshot().as_health_json(),
            );
        }
    }
    payload.insert("ok".to_owned(), json!(true));
    let payload = Value::Object(payload);
    json_response(StatusCode::OK, &payload)
}

async fn get_mcp(
    State(state): State<AppState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    if !mcp_request_authorized(&state, &headers, peer_addr) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Unauthorized"},
                "id": null
            }),
        );
    }
    // #768 Phase 2 slice 2: a `GET /mcp` stream is the TUI transport. Under
    // `herdr-core` it is refused before the first frame (no empty/success
    // stream, no TUI snapshot fallback).
    if admitted_backend_is_core(&state) {
        return core_tui_stream_refusal("/mcp", &state);
    }
    if is_stateless_client(&headers, None) {
        return persistent_sse_response();
    }
    if let Some(session) = session_id(&headers)
        && state.sessions.contains_touch(session)
    {
        return persistent_sse_response();
    }
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({
            "jsonrpc": "2.0",
            "error": {"code": -32000, "message": "Bad Request: session required for GET stream"},
            "id": null
        }),
    )
}

async fn delete_mcp(
    State(state): State<AppState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    if !mcp_request_authorized(&state, &headers, peer_addr) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Unauthorized"},
                "id": null
            }),
        );
    }
    if is_stateless_client(&headers, None) {
        return StatusCode::ACCEPTED.into_response();
    }
    let Some(session) = session_id(&headers) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32000, "message": "Bad Request: session required"},
                "id": null
            }),
        );
    };
    if state.sessions.remove(session) {
        StatusCode::ACCEPTED.into_response()
    } else {
        json_response(
            StatusCode::NOT_FOUND,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Session not found"},
                "id": null
            }),
        )
    }
}

fn handle_mcp_and_record_progress(
    state: &AppState,
    request: &Value,
    context: &RuntimeContext<'_>,
) -> Option<Value> {
    #[cfg(test)]
    if let Some(gate) = &state.dispatch_hang_gate {
        let (lock, cvar) = gate.as_ref();
        let mut hung = lock.lock().unwrap_or_else(|error| error.into_inner());
        while *hung {
            hung = cvar.wait(hung).unwrap_or_else(|error| error.into_inner());
        }
    }
    let response = mcp::handle(request, context);
    if response
        .as_ref()
        .is_some_and(|payload| payload.get("result").is_some())
    {
        state.mcp_success_count.fetch_add(1, Ordering::Release);
    }
    response
}

async fn post_mcp(
    State(state): State<AppState>,
    OptionalPeerAddr(peer_addr): OptionalPeerAddr,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started_at_ms = epoch_ms();
    if !mcp_request_authorized(&state, &headers, peer_addr) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Unauthorized"},
                "id": null
            }),
        );
    }
    if body.len() > MAX_REQUEST_BYTES {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32600, "message": "Request body too large"},
                "id": null
            }),
        );
    }
    if trusted_edge_runtime_generation_fence(&state, &headers).is_err() {
        let mut response = json_response(
            StatusCode::CONFLICT,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32002, "message": "Runtime generation mismatch"},
                "id": null
            }),
        );
        attach_runtime_generation_header(&mut response);
        return response;
    }
    if let Err(reason) = expected_runtime_identity_fence(&state, &headers) {
        let mut response = json_response(
            StatusCode::CONFLICT,
            &json!({
                "jsonrpc": "2.0",
                "error": {
                    "code": -32002,
                    "message": reason,
                    "data": {
                        "code": "runtime_identity_mismatch",
                        "delivery_state": "not_delivered",
                        "retryable": false,
                    }
                },
                "id": null
            }),
        );
        attach_runtime_generation_header(&mut response);
        return response;
    }
    let caller_webchat_control_grants = match trusted_edge_webchat_control_grants(&state, &headers)
    {
        Ok(grants) => grants,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller grant context"},
                    "id": null
                }),
            );
        }
    };
    let caller_page_assist_grants = match trusted_edge_page_assist_grants(&state, &headers) {
        Ok(grants) => grants,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller grant context"},
                    "id": null
                }),
            );
        }
    };
    let caller_webchat_authorization = match trusted_edge_webchat_authorization(&state, &headers) {
        Ok(authorization) => authorization,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller authorization context"},
                    "id": null
                }),
            );
        }
    };
    let caller_browser_session = match trusted_edge_browser_caller_session(&state, &headers) {
        Ok(session) => session,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller session context"},
                    "id": null
                }),
            );
        }
    };
    let caller_browser_on_other_device = match trusted_edge_caller_browser_on_other_device(
        &state, &headers,
    ) {
        Ok(flag) => flag,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller dispatch context"},
                    "id": null
                }),
            );
        }
    };
    let caller_relayed_source_turn = match trusted_edge_relayed_source_turn(&state, &headers) {
        Ok(relayed) => relayed,
        Err(()) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Invalid trusted caller relayed source turn context"},
                    "id": null
                }),
            );
        }
    };
    let (caller_lease_holder_id, caller_lease_epoch, caller_lease_token) =
        match caller_mutation_lease_headers(&headers) {
            Ok(triple) => triple,
            Err(()) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "jsonrpc": "2.0",
                        "error": {"code": -32600, "message": "Invalid mutation lease header context"},
                        "id": null
                    }),
                );
            }
        };
    let request: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if !value.is_array() => value,
        Ok(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32600, "message": "Batch requests are not supported by the Rust candidate"},
                    "id": null
                }),
            );
        }
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32700, "message": format!("Parse error: {error}")},
                    "id": null
                }),
            );
        }
    };

    let stateless = is_stateless_client(&headers, Some(&request));
    let request_session = session_id(&headers).map(str::to_owned);
    if !stateless
        && let Some(session) = request_session.as_deref()
        && !state.sessions.contains_touch(session)
    {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Session not found"},
                "id": request.get("id").cloned().unwrap_or(Value::Null)
            }),
        );
    }

    // 1.2 S0/S2: resolve the wire correlation id once so the executing
    // context (request ledger) and the envelope below agree on the same id.
    let wire_request_id = headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::observability::sanitize_request_id)
        .or_else(|| crate::observability::request_id_from_jsonrpc_id(request.get("id")));
    let context_request_id = wire_request_id.clone();

    let caller_transport_is_relay = relay_transport(&headers) == "relay"
        || (!state.trusted_extension_ipc
            && peer_addr.is_some_and(|peer| !peer.ip().to_canonical().is_loopback()));

    let blocking_state = state.clone();
    let blocking_request = request.clone();
    let request_cancellation = Arc::new(AtomicBool::new(false));
    let _request_cancellation_on_drop =
        RequestCancellationOnDrop(Arc::clone(&request_cancellation));
    let blocking_cancellation = Arc::clone(&request_cancellation);
    // Tool work runs on the blocking pool (`tokio-rt-worker`), not on the
    // thread that holds `test_env::lock()`. Capture that test's token here,
    // where the HTTP task is still on the test thread, and adopt it inside
    // the worker. No token means this call is not that test's work.
    #[cfg(test)]
    let lock_token = crate::test_env::lock_token_if_owned();
    let handled = match run_business_blocking(move || {
        #[cfg(test)]
        let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
        // 1.2 S0: per-request observability scope. The blocking thread that
        // executes the tool call also accumulates the backend admission
        // (`connect`) phase, so the envelope can report all three phases.
        crate::observability::reset_connect_ms();
        let dispatch_started_ms = epoch_ms();
        let context = RuntimeContext {
            client: &blocking_state.client,
            cache: &blocking_state.cache,
            exec: &blocking_state.exec,
            prompt: &blocking_state.prompt,
            skill: &blocking_state.skill,
            state_store: &blocking_state.state_store,
            // The workstation bearer authenticates only TCP transport. Browser business
            // authority is admitted exclusively from the trusted Unix IPC handoff above.
            caller_webchat_control_grants: &caller_webchat_control_grants,
            caller_webchat_authorization: caller_webchat_authorization.as_ref(),
            caller_browser_session: caller_browser_session.as_ref(),
            caller_page_assist_grants: &caller_page_assist_grants,
            caller_browser_on_other_device,
            caller_relayed_source_turn: caller_relayed_source_turn.as_ref(),
            caller_lease_holder_id: caller_lease_holder_id.as_deref(),
            caller_lease_epoch,
            caller_lease_token: caller_lease_token.as_deref(),
            local_device_id: blocking_state.local_device_id.as_deref(),
            caller_tailnet_device_id: None,
            browser_actuator: Some(&blocking_state.browser_actuation),
            browser_mutation_gate: Some(&blocking_state.browser_mutation_gate),
            browser_mutation_admission: Some(&blocking_state.browser_mutation_admission),
            wire_request_id: context_request_id.as_deref(),
            request_cancellation: Some(blocking_cancellation.as_ref()),
            runtime_backend: &blocking_state.runtime_backend,
            admitted_config: Some(&blocking_state.admitted_config),
            trusted_local_ipc: blocking_state.trusted_extension_ipc,
            caller_transport_is_relay,
        };
        let response = handle_mcp_and_record_progress(&blocking_state, &blocking_request, &context);
        (response, dispatch_started_ms)
    })
    .await
    {
        Ok(handled) => handled,
        Err(_) => {
            return mcp_blocking_overloaded_response(
                request.get("id").cloned().unwrap_or(Value::Null),
            );
        }
    };
    let (response, dispatch_started_ms) = match handled {
        Ok(handled) => handled,
        Err(_) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32603, "message": "Internal error"},
                    "id": request.get("id").cloned().unwrap_or(Value::Null)
                }),
            );
        }
    };
    let Some(mut response) = response else {
        return StatusCode::ACCEPTED.into_response();
    };
    // 1.2 S0: `queue` is wire receipt → execution start, `connect` is the
    // backend admission/connect phase recorded by the executing thread, and
    // `execute` is the remaining tool body. `transport` distinguishes a direct
    // local call from an Edge-forwarded frame; `request_id` is the correlation
    // id the frame carried, else the JSON-RPC id. No params or secret content
    // is recorded.
    let finished_ms = epoch_ms();
    let queue_ms = dispatch_started_ms.saturating_sub(started_at_ms);
    let connect_ms = crate::observability::connect_ms();
    let execute_ms = finished_ms
        .saturating_sub(dispatch_started_ms)
        .saturating_sub(connect_ms);
    let transport = relay_transport(&headers);
    let request_id = wire_request_id;
    let timing_ms = crate::observability::timing_ms(queue_ms, connect_ms, execute_ms);
    if request.get("method").and_then(Value::as_str) == Some("tools/call") {
        crate::observability::attach_tool_observability(
            &mut response,
            transport,
            request_id.as_deref(),
            &timing_ms,
        );
    }
    if stateless && request.get("method").and_then(Value::as_str) == Some("server/discover") {
        augment_openai_discover(&mut response);
    }
    let issued_session = if !stateless
        && request_session.is_none()
        && request.get("method").and_then(Value::as_str) == Some("initialize")
        && response.get("result").is_some()
    {
        match state.sessions.issue(state.cache.boot_id()) {
            Some(session) => Some(session),
            None => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "jsonrpc": "2.0",
                        "error": {"code": -32603, "message": "transport session registry unavailable"},
                        "id": request.get("id").cloned().unwrap_or(Value::Null)
                    }),
                );
            }
        }
    } else {
        None
    };
    let mut http_response = if wants_sse(&headers, &request) {
        sse_response(&response, issued_session.as_deref())
    } else {
        json_response_with_session(StatusCode::OK, &response, issued_session.as_deref())
    };
    attach_runtime_generation_header(&mut http_response);
    if request.get("method").and_then(Value::as_str) == Some("tools/call")
        && let Some(tool) = request.pointer("/params/name").and_then(Value::as_str)
    {
        let call = (tool == "herdr_call")
            .then(|| {
                request
                    .pointer("/params/arguments/method")
                    .and_then(Value::as_str)
            })
            .flatten()
            .map(str::to_owned);
        let user_agent = headers
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-")
            .to_owned();
        state.activity.record(McpActivityRecord {
            at_ms: started_at_ms,
            tool: tool.to_owned(),
            call,
            user_agent,
            status: http_response.status().as_u16(),
            transport,
            timing_ms,
            request_id,
        });
    }
    http_response
}

fn is_stateless_client(headers: &HeaderMap, request: Option<&Value>) -> bool {
    if headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("openai-mcp"))
    {
        return true;
    }
    request
        .and_then(|request| request.pointer("/params/clientInfo/name"))
        .and_then(Value::as_str)
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name == "chatgpt" || name.contains("openai") || name.contains("chatgpt")
        })
}

fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
}

fn augment_openai_discover(response: &mut Value) {
    let Some(versions) = response
        .pointer_mut("/result/supportedVersions")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    if !versions
        .iter()
        .any(|value| value == mcp::OPENAI_PROBE_PROTOCOL)
    {
        versions.push(json!(mcp::OPENAI_PROBE_PROTOCOL));
    }
}

/// 1.2 S0: `relay` when this frame arrived through the Edge relay, evidenced by
/// one of the trusted Edge headers the link attaches. Otherwise the runtime
/// served the call locally. Observability only — the security decisions stay in
/// `trusted_edge_*` / `request_authorized`.
fn relay_transport(headers: &HeaderMap) -> &'static str {
    let declared = headers
        .get(TRANSPORT_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("relay"));
    let relay = declared
        || TRUSTED_EDGE_CONTEXT_HEADERS
            .iter()
            .any(|name| headers.contains_key(*name));
    crate::observability::transport_label(if relay {
        crate::observability::TransportKind::Relay
    } else {
        crate::observability::TransportKind::Local
    })
}

fn wants_sse(headers: &HeaderMap, request: &Value) -> bool {
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    if !matches!(method, "initialize" | "tools/list") {
        return false;
    }
    headers
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

/// Shared admission for a trusted Edge header. An untrusted listener and a
/// missing header are absence. A non-UTF-8 or oversized value fails closed.
/// Payload structs stay hand-validated; do not switch them to
/// `#[serde(deny_unknown_fields)]` without an Edge forward-compat test.
fn trusted_edge_header_text<'a>(
    trusted_extension_ipc: bool,
    headers: &'a HeaderMap,
    name: &'static str,
    max_bytes: usize,
) -> Result<Option<&'a str>, ()> {
    if !trusted_extension_ipc {
        return Ok(None);
    }
    let Some(raw) = headers.get(name) else {
        return Ok(None);
    };
    let text = raw.to_str().map_err(|_| ())?;
    if text.len() > max_bytes {
        return Err(());
    }
    Ok(Some(text))
}

fn trusted_edge_header_json(
    trusted_extension_ipc: bool,
    headers: &HeaderMap,
    name: &'static str,
    max_bytes: usize,
) -> Result<Option<Value>, ()> {
    let Some(text) = trusted_edge_header_text(trusted_extension_ipc, headers, name, max_bytes)?
    else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_str(text).map_err(|_| ())?))
}

fn json_object_has_exact_keys(object: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
}

fn json_object_has_unknown_key(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    object.keys().any(|key| !allowed.contains(&key.as_str()))
}

fn trusted_edge_webchat_control_grants(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Vec<BrowserCallerGrant>, ()> {
    // The reserved handoff header is ignored on TCP even if a bearer-authenticated
    // client attempts to spoof it. Only the 0600 Unix IPC listener can elevate it.
    let Some(value) = trusted_edge_header_json(
        state.trusted_extension_ipc,
        headers,
        EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
        MAX_EDGE_WEBCHAT_CONTROL_GRANTS_HEADER_BYTES,
    )?
    else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or(())?;
    if items.len() > 32 {
        return Err(());
    }
    let mut grants = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object().ok_or(())?;
        // account_ref and device_id are optional: provider-scoped grants may
        // omit account_ref, and cross-device grants include device_id.
        const ALLOWED_GRANT_KEYS: &[&str] =
            &["endpoint_ref", "provider", "account_ref", "device_id"];
        if !object.contains_key("endpoint_ref")
            || !object.contains_key("provider")
            || json_object_has_unknown_key(object, ALLOWED_GRANT_KEYS)
        {
            return Err(());
        }
        let endpoint_ref = object
            .get("endpoint_ref")
            .and_then(Value::as_str)
            .ok_or(())?;
        let provider = object.get("provider").and_then(Value::as_str).ok_or(())?;
        let account_ref = match object.get("account_ref") {
            None => crate::mcp::WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT,
            Some(value) => value.as_str().ok_or(())?,
        };
        let device_id = match object.get("device_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) if valid_browser_grant_ref(raw, 128) && raw == raw.trim() => {
                Some(raw.clone())
            }
            _ => return Err(()),
        };
        // A wildcard endpoint is not per-endpoint authority. A pre-#713 Edge
        // still derives the `*/*/*` tuple from a wildcard Page Assist row, so
        // the row is dropped here instead of being treated as device scope.
        // The owner `allow-device` marker that would make it authoritative is
        // not verifiable on this path yet, so it confers nothing.
        if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
            continue;
        }
        if !valid_browser_grant_ref(endpoint_ref, 96)
            || !(valid_browser_grant_provider(provider)
                || provider == crate::mcp::WEBCHAT_CONTROL_ANY_PROVIDER)
            || !valid_browser_grant_ref(account_ref, 96)
        {
            return Err(());
        }
        grants.push(BrowserCallerGrant {
            endpoint_ref: endpoint_ref.to_owned(),
            provider: provider.to_owned(),
            account_ref: account_ref.to_owned(),
            device_id,
        });
    }
    Ok(grants)
}

fn trusted_edge_page_assist_grants(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Vec<PageAssistCallerGrant>, ()> {
    let Some(value) = trusted_edge_header_json(
        state.trusted_extension_ipc,
        headers,
        EDGE_PAGE_ASSIST_GRANTS_HEADER,
        MAX_EDGE_PAGE_ASSIST_GRANTS_HEADER_BYTES,
    )?
    else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or(())?;
    if items.len() > 32 {
        return Err(());
    }
    let mut grants = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object().ok_or(())?;
        if !json_object_has_exact_keys(object, &["endpoint_ref"]) {
            return Err(());
        }
        let endpoint_ref = object
            .get("endpoint_ref")
            .and_then(Value::as_str)
            .ok_or(())?;
        // Page Assist is per-endpoint authority only. A wildcard row would
        // derive device-wide WebChat control upstream, so it is dropped here.
        if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
            continue;
        }
        if !valid_browser_grant_ref(endpoint_ref, 96) {
            return Err(());
        }
        grants.push(PageAssistCallerGrant {
            endpoint_ref: endpoint_ref.to_owned(),
        });
    }
    Ok(grants)
}

fn trusted_edge_webchat_authorization(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<BrowserCallerAuthorization>, ()> {
    let Some(value) = trusted_edge_header_json(
        state.trusted_extension_ipc,
        headers,
        EDGE_WEBCHAT_AUTHORIZATION_HEADER,
        MAX_EDGE_WEBCHAT_AUTHORIZATION_HEADER_BYTES,
    )?
    else {
        return Ok(None);
    };
    let object = value.as_object().ok_or(())?;
    if !json_object_has_exact_keys(
        object,
        &["principal_ref", "connector_id", "grant_generation"],
    ) {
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
        || principal_ref.len() > 160
    {
        return Err(());
    }
    Ok(Some(BrowserCallerAuthorization {
        principal_ref: principal_ref.to_owned(),
        connector_id: connector_id.to_owned(),
        grant_generation,
    }))
}

fn trusted_edge_browser_caller_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<BrowserCallerSessionIdentity>, ()> {
    let Some(value) = trusted_edge_header_json(
        state.trusted_extension_ipc,
        headers,
        EDGE_BROWSER_CALLER_SESSION_HEADER,
        MAX_EDGE_BROWSER_CALLER_SESSION_HEADER_BYTES,
    )?
    else {
        return Ok(None);
    };
    let object = value.as_object().ok_or(())?;
    if !json_object_has_exact_keys(object, &["provider", "opaque_session_id"]) {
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
    Ok(Some(BrowserCallerSessionIdentity {
        provider: provider.to_owned(),
        opaque_session_id: opaque_session_id.to_owned(),
    }))
}

fn trusted_edge_caller_browser_on_other_device(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<bool, ()> {
    // #774: an Edge-side, non-secret dispatch marker. It is ignored on TCP even
    // if a bearer-authenticated client attempts to spoof it, and only the 0600
    // Unix IPC listener can elevate it. Absent means same-device or unknown, so
    // the dispatch keeps its current behavior.
    //
    // Exactly `true`. No device id, account ref, or endpoint may ride this
    // marker; anything else is a malformed trusted caller context.
    let Some(text) = trusted_edge_header_text(
        state.trusted_extension_ipc,
        headers,
        EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER,
        MAX_EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER_BYTES,
    )?
    else {
        return Ok(false);
    };
    if text != "true" {
        return Err(());
    }
    Ok(true)
}

fn trusted_edge_relayed_source_turn(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<RelayedSourceTurnEvidence>, ()> {
    // #775 / #921: ignored on TCP bearer listeners even if a client attempts to
    // spoof the header; only the 0600 Unix IPC listener can admit it.
    let Some(value) = trusted_edge_header_json(
        state.trusted_extension_ipc,
        headers,
        EDGE_RELAYED_SOURCE_TURN_HEADER,
        MAX_EDGE_RELAYED_SOURCE_TURN_HEADER_BYTES,
    )?
    else {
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
    if json_object_has_unknown_key(object, ALLOWED_KEYS) {
        return Err(());
    }
    let owning_device_id = object
        .get("owning_device_id")
        .and_then(Value::as_str)
        .filter(|v| valid_browser_grant_ref(v, 128) && *v == v.trim())
        .ok_or(())?;
    let session_ref = object
        .get("session_ref")
        .and_then(Value::as_str)
        .filter(|v| valid_browser_grant_ref(v, 96) && *v == v.trim())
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
                && v.saturating_sub(observed_at) <= mcp::RELAYED_SOURCE_TURN_MAX_TTL_MS
        })
        .ok_or(())?;
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .filter(|v| valid_browser_grant_provider(v))
        .ok_or(())?;
    let endpoint_ref = match object.get("endpoint_ref") {
        None | Some(Value::Null) => None,
        Some(Value::String(ep))
            if valid_browser_grant_ref(ep, 128)
                && ep == ep.trim()
                && ep != mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT =>
        {
            Some(ep.clone())
        }
        _ => return Err(()),
    };
    Ok(Some(RelayedSourceTurnEvidence {
        owning_device_id: owning_device_id.to_owned(),
        session_ref: session_ref.to_owned(),
        user_text_sha256,
        expected_generation,
        observed_at,
        expires_at,
        provider: provider.to_owned(),
        endpoint_ref,
    }))
}

type CallerMutationLeaseHeaders = (Option<String>, Option<i64>, Option<String>);

fn caller_mutation_lease_headers(headers: &HeaderMap) -> Result<CallerMutationLeaseHeaders, ()> {
    let holder_id = match headers.get(LEASE_HOLDER_HEADER) {
        None => None,
        Some(raw) => {
            let text = raw.to_str().map_err(|_| ())?.trim();
            if text.is_empty()
                || text.len() > MAX_LEASE_HEADER_BYTES
                || text.chars().any(char::is_control)
            {
                return Err(());
            }
            Some(text.to_owned())
        }
    };
    let lease_epoch = match headers.get(LEASE_EPOCH_HEADER) {
        None => None,
        Some(raw) => {
            let text = raw.to_str().map_err(|_| ())?.trim();
            if text.is_empty() || text.len() > 32 {
                return Err(());
            }
            let epoch = text.parse::<i64>().map_err(|_| ())?;
            if epoch < 1 {
                return Err(());
            }
            Some(epoch)
        }
    };
    let lease_token = match headers.get(LEASE_TOKEN_HEADER) {
        None => None,
        Some(raw) => {
            let text = raw.to_str().map_err(|_| ())?.trim();
            if text.is_empty()
                || text.len() > MAX_LEASE_HEADER_BYTES
                || text.chars().any(char::is_control)
            {
                return Err(());
            }
            Some(text.to_owned())
        }
    };
    Ok((holder_id, lease_epoch, lease_token))
}

fn trusted_edge_runtime_generation_fence(state: &AppState, headers: &HeaderMap) -> Result<(), ()> {
    if !state.trusted_extension_ipc
        || !TRUSTED_EDGE_CONTEXT_HEADERS
            .iter()
            .any(|name| headers.contains_key(*name))
    {
        return Ok(());
    }
    let expected = headers
        .get(EDGE_EXPECTED_RUNTIME_GENERATION_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or(())?;
    match state.runtime_generation.as_deref() {
        Some(current) if current == expected => Ok(()),
        _ => Err(()),
    }
}

/// Reads one optional identity pin. Absent → `Ok(None)`. Present → exactly one
/// value, visible ASCII after trimming surrounding whitespace, non-empty;
/// anything else is rejected rather than first-value-wins.
fn expected_identity_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, &'static str> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("Expected runtime identity header must not repeat");
    }
    first
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Some)
        .ok_or("Expected runtime identity header must be a non-empty value")
}

/// Fails closed with `delivery_state=not_delivered` when a caller pinned an
/// instance or runtime generation this process is not. Requests without the
/// headers are unaffected.
fn expected_runtime_identity_fence(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), &'static str> {
    let expected_instance = expected_identity_header(headers, EXPECTED_INSTANCE_HEADER)?;
    let expected_generation =
        expected_identity_header(headers, EXPECTED_RUNTIME_GENERATION_HEADER)?;
    if let Some(expected) = expected_instance
        && runtime_meta::runtime_instance_label() != expected
    {
        return Err("Runtime instance mismatch");
    }
    if let Some(expected) = expected_generation
        && state.runtime_generation.as_deref() != Some(expected)
    {
        return Err("Runtime generation mismatch");
    }
    Ok(())
}

fn valid_browser_grant_ref(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn valid_browser_grant_provider(value: &str) -> bool {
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

struct OptionalPeerAddr(Option<SocketAddr>);

impl<S> FromRequestParts<S> for OptionalPeerAddr
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr);
        Ok(Self(peer))
    }
}

fn request_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    state.trusted_extension_ipc || authorized(headers, &state.bearer_token)
}

/// Authorization gate for `/mcp` (`POST`/`GET`/`DELETE`).
///
/// - Trusted Unix extension IPC is always authorized.
/// - If an `Authorization` header is present, exact bearer validation applies
///   unchanged (valid token succeeds, invalid/malformed token returns 401).
/// - If no `Authorization` header is present, unauthenticated access is allowed
///   ONLY for direct loopback peers (`127.0.0.1` / `::1`) whose `Host` header
///   names loopback on this server's listening port (`127.0.0.1:<port>`,
///   `localhost:<port>`, or `[::1]:<port>`) and whose `Origin` header is either
///   absent or loopback (preventing DNS-rebinding and cross-site browser CSRF).
fn mcp_request_authorized(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> bool {
    if state.trusted_extension_ipc {
        return true;
    }
    if headers.contains_key(AUTHORIZATION) {
        return authorized(headers, &state.bearer_token);
    }
    loopback_mcp_unauthenticated_allowed(state.listen_port, headers, peer_addr)
}

fn loopback_mcp_unauthenticated_allowed(
    listen_port: u16,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> bool {
    let Some(peer) = peer_addr else {
        return false;
    };
    if !peer.ip().to_canonical().is_loopback() {
        return false;
    }
    if !is_loopback_host_header(headers, listen_port) {
        return false;
    }
    is_absent_or_loopback_origin_header(headers)
}

fn is_loopback_host_header(headers: &HeaderMap, listen_port: u16) -> bool {
    let mut values = headers.get_all(HOST).iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    let (host, port_str) = if let Some(rest) = raw.strip_prefix('[') {
        let Some((ipv6, suffix)) = rest.split_once("]:") else {
            return false;
        };
        if ipv6 != "::1" {
            return false;
        }
        (ipv6, suffix)
    } else {
        let Some((host, port_str)) = raw.rsplit_once(':') else {
            return false;
        };
        if !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")) {
            return false;
        }
        (host, port_str)
    };
    let _ = host;
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    port != 0 && (listen_port == 0 || port == listen_port)
}

fn is_absent_or_loopback_origin_header(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(ORIGIN).iter();
    let Some(first) = values.next() else {
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn authorized(headers: &HeaderMap, token: &[u8]) -> bool {
    let Some(value) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(provided) = value.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), token)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn attach_runtime_generation_header(response: &mut Response) {
    let Some(generation) = runtime_meta::runtime_generation() else {
        return;
    };
    if let Ok(value) = HeaderValue::from_str(&generation) {
        response
            .headers_mut()
            .insert(RUNTIME_GENERATION_HEADER, value);
    }
}

fn json_response(status: StatusCode, value: &Value) -> Response {
    json_response_with_session(status, value, None)
}

fn json_response_with_session(
    status: StatusCode,
    value: &Value,
    session_id: Option<&str>,
) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(session_id) = session_id {
        builder = builder.header("mcp-session-id", session_id);
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn sse_response(value: &Value, session_id: Option<&str>) -> Response {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    let body = format!("event: message\ndata: {json}\n\n");
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"))
        .header("cache-control", HeaderValue::from_static("no-cache"));
    if let Some(session_id) = session_id {
        builder = builder.header("mcp-session-id", session_id);
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn persistent_sse_response() -> Response {
    let events = stream::unfold(true, |first| async move {
        if first {
            return Some((
                Ok::<Bytes, Infallible>(Bytes::from_static(b": connected\n\n")),
                false,
            ));
        }
        tokio::time::sleep(SSE_HEARTBEAT).await;
        Some((
            Ok::<Bytes, Infallible>(Bytes::from_static(b": keepalive\n\n")),
            false,
        ))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"))
        .header(
            "cache-control",
            HeaderValue::from_static("no-cache, no-transform"),
        )
        .header("connection", HeaderValue::from_static("keep-alive"))
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(Body::from_stream(events))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Test-only isolated runtime harness that mirrors `serve_candidate` wiring:
/// - Loopback TCP listener mounting `loopback_candidate_router` (with the
///   loopback-private tailnet revocation sync & state routes),
/// - Tailnet TCP listener mounting `tailnet::tailnet_router` via
///   `tailnet::BoundedTailnetListener::new_for_local_test` sharing the exact
///   same `Arc<TailnetAdmissionState>`,
/// - Optional trusted Unix extension IPC listener mounting `candidate_router`
///   with `trusted_extension_ipc = true` (verifying `/internal/tailnet/*` is
///   unreachable from trusted IPC).
#[cfg(test)]
pub(crate) struct IsolatedTailnetRuntimeForSyncTest {
    pub(crate) loopback_addr: SocketAddr,
    pub(crate) tailnet_addr: SocketAddr,
    pub(crate) expected_tailnet_host: String,
    pub(crate) runtime_token: String,
    pub(crate) admission: Arc<crate::tailnet_auth::TailnetAdmissionState>,
    pub(crate) tailnet_status: Arc<RwLock<tailnet::TailnetRuntimeStatus>>,
    #[cfg(unix)]
    pub(crate) extension_ipc_socket: std::path::PathBuf,
    loopback_task: tokio::task::JoinHandle<()>,
    tailnet_task: tokio::task::JoinHandle<()>,
    #[cfg(unix)]
    extension_ipc_task: Option<(
        tokio::task::JoinHandle<()>,
        crate::extension_ipc::ExtensionIpcSocket,
    )>,
}

#[cfg(test)]
impl IsolatedTailnetRuntimeForSyncTest {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn(
        root: &std::path::Path,
        target_device_id: &str,
        self_node_stable_id: &str,
        self_user_id: &str,
        advertised_tailnet_ip: Ipv4Addr,
        advertised_tailnet_port: u16,
        synthetic_caller_ip: Ipv4Addr,
        runtime_generation: &str,
        instance_label: &str,
        clock: Arc<dyn crate::tailnet_auth::TailnetClock>,
        local_api: Arc<dyn crate::tailnet_localapi::TailscaleLocalApi>,
    ) -> Self {
        runtime_started_at_ms();
        let runtime_token = "a5c1-isolated-runtime-token".to_owned();
        let snapshot = json!({
            "workspaces": [],
            "panes": [],
            "agents": []
        });
        let client = HerdrClient::new(root.join("missing-herdr.sock"));
        let cache = Arc::new(EventCache::from_snapshot_for_test(snapshot));
        let state_store = Arc::new(Mutex::new(
            StateStore::open_in_dir(root, "state-a5c1").unwrap(),
        ));
        let prompt =
            PromptRegistry::with_runtime(state_store.clone(), cache.clone(), client.clone());

        let loopback_listener =
            tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
        let loopback_addr = loopback_listener.local_addr().unwrap();

        let tailnet_listener =
            tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
        let tailnet_addr = tailnet_listener.local_addr().unwrap();

        let floor_path = root.join(crate::tailnet_auth::REVOCATION_FLOOR_FILE_NAME);
        let admission = Arc::new(
            crate::tailnet_auth::TailnetAdmissionState::new(
                target_device_id.to_owned(),
                Some(floor_path),
                clock.clone(),
            )
            .unwrap(),
        );
        let tailnet_status = Arc::new(RwLock::new(tailnet::TailnetRuntimeStatus::listening(
            advertised_tailnet_ip,
            advertised_tailnet_port,
            self_node_stable_id.to_owned(),
            self_user_id.to_owned(),
            false,
            None,
        )));

        let app_state = AppState {
            client,
            cache,
            exec: ExecRegistry::new(root.join("exec")).unwrap(),
            prompt,
            skill: SkillService::new(),
            state_store,
            sessions: SessionRegistry::default(),
            activity: McpActivityRegistry::default(),
            bearer_token: Arc::<[u8]>::from(runtime_token.as_bytes().to_vec()),
            trusted_extension_ipc: false,
            listen_port: loopback_addr.port(),
            runtime_generation: Some(runtime_generation.to_owned()),
            local_device_id: Some(target_device_id.to_owned()),
            browser_actuation: BrowserActuationBroker::default(),
            browser_mutation_gate: Arc::new(RwLock::new(())),
            browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
            runtime_backend: crate::test_env::tui_backend_selection(),
            admitted_config: crate::test_env::pinned_tui_admission(root),
            tailnet_status: tailnet_status.clone(),
            host_status: None,
            mcp_success_count: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            dispatch_hang_gate: None,
        };

        let tailnet_private_state = TailnetPrivateState {
            bearer_token: app_state.bearer_token.clone(),
            listen_port: app_state.listen_port,
            runtime_generation: app_state.runtime_generation.clone(),
            instance_label: instance_label.to_owned(),
            local_device_id: app_state.local_device_id.clone(),
            runtime_backend: app_state.runtime_backend.clone(),
            admitted_config: app_state.admitted_config.clone(),
            tailnet_status: tailnet_status.clone(),
            tailnet_admission: Some(admission.clone()),
            host_status: None,
            cross_device_pool: Arc::new(RwLock::new(None)),
        };
        let loopback_app = loopback_candidate_router(app_state.clone(), tailnet_private_state);
        let loopback_task = tokio::spawn(async move {
            let _ = axum::serve(
                loopback_listener,
                loopback_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let expected_tailnet_host = format!("{advertised_tailnet_ip}:{}", tailnet_addr.port());
        let bounded = tailnet::BoundedTailnetListener::new_for_local_test(
            tailnet_listener,
            synthetic_caller_ip,
            local_api.clone(),
            self_user_id.to_owned(),
            clock,
        )
        .unwrap();
        let tailnet_state = tailnet::TailnetAppState::new(
            app_state.clone(),
            admission.clone(),
            local_api,
            self_user_id.to_owned(),
            expected_tailnet_host.clone(),
        );
        let tailnet_app = tailnet::tailnet_router(tailnet_state);
        let (_tailnet_shutdown_tx, tailnet_shutdown_rx) = tokio::sync::watch::channel(false);
        let tailnet_task = tokio::spawn(async move {
            let _keep_tx = _tailnet_shutdown_tx;
            tailnet::serve_tailnet(bounded, tailnet_app, tailnet_shutdown_rx).await;
        });

        #[cfg(unix)]
        let (extension_ipc_socket, extension_ipc_task) = {
            // A socket path must stay under `SUN_LEN`; `root` carries the whole
            // fixture label, so the socket takes the shared short base and keeps
            // its uniqueness from the pid plus a per-process sequence.
            static EXT_SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);
            let socket_path = crate::test_env::short_socket_base().join(format!(
                "ext-{}-{}.sock",
                std::process::id(),
                EXT_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let (ext_listener, guard) = ExtensionIpcSocket::bind(&socket_path).await.unwrap();
            let bounded_ext =
                BoundedExtensionIpcListener::new(ext_listener, EXTENSION_IPC_FRAME_TIMEOUT)
                    .unwrap();
            let mut ext_state = app_state.clone();
            ext_state.trusted_extension_ipc = true;
            let ext_app = candidate_router(ext_state);
            let task = tokio::spawn(async move {
                let _ = axum::serve(bounded_ext, ext_app).await;
            });
            (socket_path, Some((task, guard)))
        };

        Self {
            loopback_addr,
            tailnet_addr,
            expected_tailnet_host,
            runtime_token,
            admission,
            tailnet_status,
            #[cfg(unix)]
            extension_ipc_socket,
            loopback_task,
            tailnet_task,
            #[cfg(unix)]
            extension_ipc_task,
        }
    }

    pub(crate) fn set_tailnet_stopped(&self, state: &'static str, reason_code: &'static str) {
        if let Ok(mut guard) = self.tailnet_status.write() {
            let summary = self.admission.summary();
            let mut stopped = tailnet::TailnetRuntimeStatus::stopped(state, reason_code);
            stopped.revocation_initialized = summary.initialized;
            stopped.revocation_seq = summary.revocation_seq;
            *guard = stopped;
        }
    }

    #[cfg_attr(not(unix), allow(unused_mut))]
    pub(crate) fn shutdown(mut self) {
        self.loopback_task.abort();
        self.tailnet_task.abort();
        #[cfg(unix)]
        if let Some((task, guard)) = self.extension_ipc_task.take() {
            task.abort();
            drop(guard);
        }
    }
}

/// Test-only constructor for the real browser actuation broker. The mcp-level
/// `browser_page_action_call` tests need the actual queue/timeout settlement
/// behaviour rather than a fake actuator, so this exposes the private
/// short-duration constructor and marks `endpoint_ref` live before returning
/// the broker behind the `BrowserActuator` trait object the handler accepts.
#[cfg(test)]
pub(crate) fn test_browser_actuation_broker(
    timeout: Duration,
    endpoint_ref: &str,
) -> Arc<dyn crate::mcp::BrowserActuator> {
    let broker = BrowserActuationBroker::with_durations(timeout, timeout);
    broker.note_extension_poll(Some(endpoint_ref));
    Arc::new(broker)
}

#[cfg(test)]
pub(crate) fn test_watchdog_router(
    root: &std::path::Path,
    listen_port: u16,
    token: &str,
    hang_gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
) -> (Router, Arc<AtomicU64>) {
    runtime_started_at_ms();
    let mcp_success_count = Arc::new(AtomicU64::new(0));
    let state = AppState {
        client: HerdrClient::new(root.join("missing-herdr.sock")),
        cache: Arc::new(EventCache::detached()),
        exec: ExecRegistry::new(root.join("exec")).unwrap(),
        prompt: PromptRegistry::with_store(Arc::new(Mutex::new(
            StateStore::open_in_dir(root, "state-watchdog-prompt").unwrap(),
        ))),
        skill: SkillService::new(),
        state_store: Arc::new(Mutex::new(
            StateStore::open_in_dir(root, "state-watchdog").unwrap(),
        )),
        sessions: SessionRegistry::default(),
        activity: McpActivityRegistry::default(),
        bearer_token: Arc::<[u8]>::from(token.as_bytes().to_vec()),
        trusted_extension_ipc: false,
        listen_port,
        runtime_generation: Some("rust-watchdog-test".to_owned()),
        local_device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
        browser_actuation: BrowserActuationBroker::default(),
        browser_mutation_gate: Arc::new(RwLock::new(())),
        browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
        runtime_backend: crate::test_env::tui_backend_selection(),
        admitted_config: crate::test_env::pinned_tui_admission(root),
        tailnet_status: Arc::new(RwLock::new(tailnet::TailnetRuntimeStatus::disabled())),
        host_status: None,
        mcp_success_count: mcp_success_count.clone(),
        dispatch_hang_gate: hang_gate,
    };
    (candidate_router(state), mcp_success_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::BrowserActuator;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn control_request(body: Value) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri("/extension/control/action")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    fn test_root(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!(
            "herdr-mcp-http-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    fn assert_dispatch_diagnostic(diagnostic: &Value, message: &str, latest: Option<&str>) {
        let object = diagnostic.as_object().expect("diagnostic object");
        assert_eq!(object.len(), 3);
        let canonical = mcp::canonical_source_turn_text(message);
        assert_eq!(
            object["canonical_prefix"],
            canonical.chars().take(24).collect::<String>()
        );
        assert_eq!(
            object["canonical_sha256_prefix"],
            &mcp::source_turn_sha256(message)[..12]
        );
        assert_eq!(
            object["latest_source_turn_sha256_prefix"],
            latest
                .map(|value| Value::String(mcp::source_turn_sha256(value)[..12].to_owned()))
                .unwrap_or(Value::Null)
        );
        let encoded = diagnostic.to_string();
        assert!(
            object["canonical_prefix"]
                .as_str()
                .is_some_and(|value| value.chars().count() <= 24)
        );
        if canonical.chars().count() > 24 {
            assert!(!encoded.contains(&canonical));
        }
        for forbidden in ["session_ref", "opaque_session_id", "token", "locator"] {
            assert!(
                !encoded.contains(forbidden),
                "diagnostic leaked {forbidden}"
            );
        }
    }

    /// user operator | Given a candidate backend | When the worker plan is
    /// derived | Then only a TUI backend starts TUI workers, and `herdr-core`
    /// starts none of them.
    #[test]
    fn candidate_worker_plan_starts_tui_workers_only_for_a_tui_backend() {
        use crate::runtime_adapter::RuntimeBackend;
        let core = CandidateWorkerPlan::for_backend(RuntimeBackend::HerdrCore);
        assert_eq!(
            core,
            CandidateWorkerPlan {
                tui_event_cache: false,
                tui_exec_client: false,
                tui_prompt_tracker: false,
                work_compactor: false,
                tui_schema_prewarm: false,
            }
        );
        assert!(!core.starts_tui_workers());
        assert!(CandidateWorkerPlan::for_backend(RuntimeBackend::Tui).starts_tui_workers());
    }

    /// user operator | Given a `herdr-core` candidate and a live TUI socket |
    /// When the candidate workers are built | Then nothing connects to that
    /// socket, no TUI tracker is started and the cache stays not-ready; the TUI
    /// plan does connect, proving the sentinel observes real connections.
    #[cfg(unix)]
    #[test]
    fn core_candidate_workers_open_no_tui_connection() {
        use crate::runtime_adapter::RuntimeBackend;
        use std::time::{Duration, Instant};

        let root = test_root("s2b-candidate-workers");
        std::fs::create_dir_all(&root).unwrap();
        // A Unix socket path must stay under `SUN_LEN`; keep it in a short temp
        // directory instead of the deep per-test root used for state files.
        let socket_dir = std::env::temp_dir().join(format!(
            "s2b-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ));
        std::fs::create_dir_all(&socket_dir).unwrap();
        let _sock_guard_socket_dir = crate::test_env::TempUnixSocketGuard::dir(&socket_dir);
        let socket_path = socket_dir.join("h.sock");
        let _sock_guard_socket_path = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let store = Arc::new(Mutex::new(
            StateStore::open_in_dir(&root, "state.db").unwrap(),
        ));
        let client = HerdrClient::new(socket_path.clone());

        let (core_cache, _core_exec, core_prompt) = candidate_workers(
            CandidateWorkerPlan::for_backend(RuntimeBackend::HerdrCore),
            &client,
            &store,
            &root.join("exec-core"),
            None,
            None,
            None,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            listener.accept().is_err(),
            "herdr-core must not connect to the TUI event socket"
        );
        assert!(!core_prompt.has_tui_runtime(), "no TUI tracker/client");
        assert!(
            !core_cache.wait_ready(Duration::from_millis(100)),
            "the detached cache must stay not-ready"
        );

        // The same helper with the TUI plan really connects, so the sentinel is
        // not vacuous.
        let (_tui_cache, _tui_exec, tui_prompt) = candidate_workers(
            CandidateWorkerPlan::for_backend(RuntimeBackend::Tui),
            &client,
            &store,
            &root.join("exec-tui"),
            None,
            None,
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut connected = false;
        while Instant::now() < deadline {
            if listener.accept().is_ok() {
                connected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(connected, "the TUI plan must connect to the TUI socket");
        assert!(tui_prompt.has_tui_runtime());
        std::fs::remove_dir_all(socket_dir).ok();
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn runtime_generation_header_reflects_service_process_identity() {
        let _guard = crate::test_env::lock();
        let previous = env::var_os("HERDR_MCP_RUNTIME_GENERATION");
        unsafe { env::set_var("HERDR_MCP_RUNTIME_GENERATION", "rust-generation-proof") };
        let mut response = json_response(StatusCode::OK, &json!({"ok": true}));
        attach_runtime_generation_header(&mut response);
        assert_eq!(
            response
                .headers()
                .get(RUNTIME_GENERATION_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("rust-generation-proof")
        );
        unsafe {
            match previous {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_GENERATION", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_GENERATION"),
            }
        }
    }

    #[test]
    fn browser_lifecycle_maps_pane_create_and_remove() {
        let cache = EventCache::from_snapshot_for_test(json!({"panes": []}));
        let created = json!({
            "type": "pane.created",
            "at": "2026-08-27T10:00:00Z",
            "workspace_id": "w1",
            "pane_id": "w1:p2",
            "pane": {
                "pane_id": "w1:p2",
                "workspace_id": "w1",
                "cwd": "/repo",
                "agent": null
            }
        });
        let (name, data) = push_browser_lifecycle_event(&created, &cache).expect("pane create");
        assert_eq!(name, "pane_upsert");
        assert_eq!(data["pane"], "w1:p2");
        assert_eq!(data["workspace"], "w1");
        assert_eq!(data["pane_data"]["cwd"], "/repo");

        let removed = json!({
            "type": "pane.closed",
            "at": "2026-08-27T10:00:01Z",
            "workspace_id": "w1",
            "pane_id": "w1:p2"
        });
        let (name, data) = push_browser_lifecycle_event(&removed, &cache).expect("pane remove");
        assert_eq!(name, "pane_removed");
        assert_eq!(data["pane_id"], "w1:p2");
        assert_eq!(data["workspace"], "w1");
    }

    #[test]
    fn browser_lifecycle_maps_workspace_create_and_remove() {
        let cache = EventCache::from_snapshot_for_test(json!({"panes": []}));
        let created = json!({
            "type": "workspace_created_event",
            "at": "2026-08-27T10:01:00Z",
            "workspace_id": "w2",
            "workspace": {
                "workspace_id": "w2",
                "label": "repo-two"
            }
        });
        let (name, data) =
            push_browser_lifecycle_event(&created, &cache).expect("workspace create");
        assert_eq!(name, "workspace_upsert");
        assert_eq!(data["workspace"], "w2");
        assert_eq!(data["workspace_data"]["label"], "repo-two");

        let removed = json!({
            "type": "workspace.closed",
            "at": "2026-08-27T10:01:01Z",
            "workspace_id": "w2"
        });
        let (name, data) =
            push_browser_lifecycle_event(&removed, &cache).expect("workspace remove");
        assert_eq!(name, "workspace_removed");
        assert_eq!(data["workspace"], "w2");
    }

    #[tokio::test]
    async fn extension_control_is_local_only_and_fences_stale_targets() {
        let root = test_root("browser-control-route");
        let snapshot = json!({
            "workspaces": [{"id": "w1", "label": "repo"}],
            "panes": [{
                "workspace_id": "w1",
                "pane_id": "w1:p1",
                "revision": 4,
                "agent": "codex",
                "agent_status": "working",
                "agent_session": {"agent": "codex", "kind": "id", "source": "herdr:codex", "value": "opaque-session"}
            }],
            "agents": []
        });
        let tcp_state = test_state_with_snapshot(&root.join("tcp"), snapshot.clone());
        let pane = tcp_state.cache.snapshot()["panes"][0].clone();
        let revision = browser_control::target_revision(&tcp_state.cache, &pane).unwrap();
        let request = json!({
            "action": "steer",
            "target": {"pane_id": "w1:p1", "target_revision": revision},
            "args": {"text": "keep compatibility"},
            "idempotency_key": "browser-control-test"
        });
        let response = candidate_router(tcp_state)
            .oneshot(control_request(request.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let mut extension_state = test_state_with_snapshot(&root.join("extension"), snapshot);
        extension_state.trusted_extension_ipc = true;
        let app = candidate_router(extension_state.clone());
        let response = app.clone().oneshot(control_request(request)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["outcome"], "session_not_resolved");
        assert_eq!(result["delivery_phase"], "not_submitted");
        assert_eq!(result["detail"]["prompt_fallback"], false);

        let stale = json!({
            "action": "agent_prompt",
            "target": {"pane_id": "w1:p1", "target_revision": "btr1_stale"},
            "args": {"text": "do work"},
            "idempotency_key": "browser-control-stale"
        });
        let response = app.oneshot(control_request(stale)).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["outcome"], "stale_target");
        assert_eq!(result["delivery_phase"], "not_submitted");
        assert!(
            result["target"]["target_revision"]
                .as_str()
                .unwrap()
                .starts_with("btr1_")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn test_state(root: &std::path::Path) -> AppState {
        test_state_with_snapshot(
            root,
            json!({
                "workspaces": [],
                "panes": [],
                "agents": []
            }),
        )
    }

    fn test_state_with_snapshot(root: &std::path::Path, snapshot: Value) -> AppState {
        runtime_started_at_ms();
        AppState {
            client: HerdrClient::new(root.join("missing-herdr.sock")),
            cache: Arc::new(EventCache::from_snapshot_for_test(snapshot)),
            exec: ExecRegistry::new(root.join("exec")).unwrap(),
            prompt: PromptRegistry::with_store(Arc::new(Mutex::new(
                StateStore::open_in_dir(root, "state-test-prompt").unwrap(),
            ))),
            skill: SkillService::new(),
            state_store: Arc::new(Mutex::new(
                StateStore::open_in_dir(root, "state-test").unwrap(),
            )),
            sessions: SessionRegistry::default(),
            activity: McpActivityRegistry::default(),
            bearer_token: Arc::<[u8]>::from(b"test-token".to_vec()),
            trusted_extension_ipc: false,
            listen_port: 8772,
            runtime_generation: Some("rust-caller-grant-proof".to_owned()),
            local_device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
            browser_actuation: BrowserActuationBroker::default(),
            browser_mutation_gate: Arc::new(RwLock::new(())),
            browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
            runtime_backend: crate::test_env::tui_backend_selection(),
            admitted_config: crate::test_env::pinned_tui_admission(root),
            tailnet_status: Arc::new(RwLock::new(tailnet::TailnetRuntimeStatus::disabled())),
            host_status: None,
            mcp_success_count: Arc::new(AtomicU64::new(0)),
            dispatch_hang_gate: None,
        }
    }

    /// #768: model a candidate that admitted the backend its test env window
    /// selects, re-pinning both halves of the admission together.
    fn adopt_env_admitted_backend(state: &mut AppState) {
        state.runtime_backend = crate::test_env::admitted_backend_selection();
        state.admitted_config = crate::test_env::ambient_admission();
        if let Some(socket) = state.runtime_backend.herdr_core_socket.clone() {
            state.prompt.set_core_socket_for_test(socket);
        }
    }

    /// Serves the herdr-core line protocol for the narrow execution routes
    /// (#935). It is stateful (real files, real `machine.exec`) so `POST /mcp`
    /// can be driven end-to-end through the same public tools the TUI backend
    /// serves. The terminal methods are still answered so a route that wrongly
    /// created or addressed a terminal would not silently pass (#936).
    #[cfg(unix)]
    fn spawn_core_execution_fixture(socket: &std::path::Path) {
        spawn_recording_core_fixture(socket, None);
    }

    /// Same fixture, but records every non-`hello` request and models a
    /// herdr-core process cwd that is *not* the herdr-mcp process cwd, so a
    /// regression that leaves path/cwd resolution to `hc` becomes observable.
    ///
    /// Returns the recorded `(method, params)` pairs.
    #[cfg(unix)]
    fn spawn_recording_core_fixture(
        socket: &std::path::Path,
        core_cwd: Option<&std::path::Path>,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>> {
        spawn_inspect_core_fixture(socket, core_cwd, true)
    }

    #[cfg(unix)]
    fn spawn_inspect_core_fixture(
        socket: &std::path::Path,
        core_cwd: Option<&std::path::Path>,
        advertise_terminal_list: bool,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::thread;

        let listener = UnixListener::bind(socket).unwrap();
        let recorded: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = recorded.clone();
        let core_cwd = core_cwd.map(std::path::Path::to_path_buf);
        thread::spawn(move || {
            // One bounded burst is enough: each tool call negotiates one or two
            // connections (admission + route) and the test makes a few dozen.
            for _ in 0..256 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let id = request["id"].clone();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let params = request["params"].clone();
                    if method != "hello" {
                        sink.lock().unwrap().push((method.clone(), params.clone()));
                    }
                    let mut result = core_fixture_result_at(&method, &params, core_cwd.as_deref());
                    if method == "hello" && !advertise_terminal_list {
                        result["methods"]
                            .as_array_mut()
                            .unwrap()
                            .retain(|method| method.as_str() != Some("terminal.list"));
                    }
                    writeln!(
                        stream,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    )
                    .unwrap();
                    let _ = stream.flush();
                }
            }
        });
        recorded
    }

    /// Resolve a fixture-relative path against the *herdr-core* process cwd, the
    /// way `hc` itself would. A route that sends a relative path therefore reads
    /// or writes a different file than the one it validated.
    #[cfg(unix)]
    fn fixture_resolve(raw: &str, core_cwd: Option<&std::path::Path>) -> std::path::PathBuf {
        let path = std::path::PathBuf::from(raw);
        match (path.is_relative(), core_cwd) {
            (true, Some(cwd)) => cwd.join(path),
            _ => path,
        }
    }

    #[cfg(unix)]
    fn core_fixture_result_at(
        method: &str,
        params: &Value,
        core_cwd: Option<&std::path::Path>,
    ) -> Value {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        match method {
            "hello" => json!({
                "generation": 1,
                "version": "fixture-1",
                "framed": false,
                "methods": [
                    "hello",
                    "server.status",
                    "terminal.list",
                    "terminal.get",
                    "terminal.read",
                    "terminal.run",
                    "terminal.kill",
                    "terminal.send",
                    "machine.exec",
                    "file.read",
                    "file.write",
                    "file.edit",
                    "events.subscribe"
                ],
                "features": []
            }),
            "server.status" => json!({"live": 7, "finished": 3}),
            "terminal.list" => json!({"terminals": [{
                "address": "unowned", "argv": ["sensitive-terminal-sentinel"],
                "labels": {"secret": "sensitive-terminal-sentinel"}, "status": "private"
            }]}),
            "file.read" => {
                let path = fixture_resolve(params["path"].as_str().unwrap_or_default(), core_cwd);
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let lines: Vec<&str> = text.split('\n').collect();
                let offset = params["offset"].as_u64().unwrap_or(1).max(1) as usize;
                let limit = params["limit"].as_u64().unwrap_or(2_000) as usize;
                let start = (offset - 1).min(lines.len());
                let end = start.saturating_add(limit).min(lines.len());
                json!({
                    "text": lines[start..end].join("\n"),
                    "first": if end > start { offset } else { 0 },
                    "last": if end > start { (offset + (end - start) - 1) as u64 } else { 0 },
                    "lines": lines.len(),
                })
            }
            "file.write" => {
                let path = fixture_resolve(params["path"].as_str().unwrap_or_default(), core_cwd);
                let data = base64::engine::general_purpose::STANDARD
                    .decode(params["data"].as_str().unwrap_or_default())
                    .unwrap();
                std::fs::write(&path, &data).unwrap();
                json!({"path": path.to_string_lossy(), "bytes": data.len()})
            }
            "file.edit" => {
                let path = fixture_resolve(params["path"].as_str().unwrap_or_default(), core_cwd);
                let mut text = std::fs::read_to_string(&path).unwrap();
                for edit in params["edits"].as_array().cloned().unwrap_or_default() {
                    let old = edit["old"].as_str().unwrap_or_default();
                    let new = edit["new"].as_str().unwrap_or_default();
                    text = text.replacen(old, new, 1);
                }
                std::fs::write(&path, &text).unwrap();
                json!({"path": path.to_string_lossy(), "bytes": text.len()})
            }
            "machine.exec" => {
                let cwd = params["cwd"]
                    .as_str()
                    .map(|cwd| fixture_resolve(cwd, core_cwd));
                let mut command = match params["line"].as_str() {
                    Some(line) => {
                        let mut command = std::process::Command::new("sh");
                        command.arg("-c").arg(line);
                        command
                    }
                    None => {
                        let argv: Vec<String> = params["argv"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_owned))
                            .collect();
                        let mut command = std::process::Command::new(&argv[0]);
                        command.args(&argv[1..]);
                        command
                    }
                };
                if let Some(cwd) = cwd {
                    command.current_dir(cwd);
                }
                match command.output() {
                    Ok(output) => json!({
                        "code": output.status.code(),
                        "stdout": encode(&output.stdout),
                        "stderr": encode(&output.stderr),
                        "timed_out": false,
                        "truncated": false,
                        "ms": 1,
                    }),
                    Err(error) => json!({
                        "code": 127,
                        "stdout": "",
                        "stderr": encode(error.to_string().as_bytes()),
                        "timed_out": false,
                        "truncated": false,
                        "ms": 1,
                    }),
                }
            }
            "terminal.run" => json!({
                "address": "t1",
                "state": "live",
                "cwd": params["cwd"].clone(),
                "argv": params["argv"].clone(),
                "labels": {},
                "name": params["name"].clone(),
                "parent": Value::Null,
                "turn": 0,
                "created_ms": 1,
            }),
            "terminal.read" => {
                json!({"text": "fixture-screen\n", "complete": true, "how": "screen"})
            }
            "terminal.kill" => json!({
                "address": "t1",
                "state": "finished",
                "reason": "killed",
                "signal": 1,
            }),
            "terminal.send" => json!({"terminal": params["terminal"].clone(), "turn": 1}),
            other => json!({"code": "unexpected_fixture_method", "method": other}),
        }
    }

    async fn post_mcp_payload(app: &Router, body: Value, extra: Vec<(&str, &str)>) -> Value {
        let mut headers = vec![("user-agent", "openai-mcp/1.0")];
        headers.extend(extra);
        let request = rpc_request(Method::POST, "/mcp", Some(body), &headers);
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    }

    /// Raw wire body (SSE or JSON) for assertions about responses that are not
    /// plain JSON, such as `initialize`.
    async fn post_mcp_raw(app: &Router, body: Value) -> String {
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(body),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn call_public_tool(app: &Router, name: &str, arguments: Value) -> Value {
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc": "2.0",
                "id": 922,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        payload["result"]["content"][0]
            .get("text")
            .and_then(Value::as_str)
            .map(|text| serde_json::from_str(text).unwrap())
            .unwrap_or_else(|| payload.clone())
    }

    /// Raw `(status, payload)` for a `tools/call` that may be refused at the
    /// entrypoint, e.g. a drifted backend returning 409 instead of the 200 a
    /// served call produces.
    #[cfg_attr(not(unix), allow(dead_code))]
    async fn public_tool_response(
        app: &Router,
        name: &str,
        arguments: Value,
    ) -> (StatusCode, Value) {
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc": "2.0",
                "id": 922,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// 1.2 S0: every tool result envelope carries `transport`,
    /// `timing_ms{queue,connect,execute}` and `request_id` with stable types,
    /// for a local call and for a forwarded (relay) call alike. Non-tool
    /// responses stay untouched.
    #[test]
    fn tool_result_envelope_carries_stable_transport_timing_and_request_id() {
        let _guard = crate::test_env::lock();
        let root = test_root("s0-envelope");
        let app = candidate_router(test_state(&root));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let call = |id: u64| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {"name": "herdr_methods", "arguments": {}}
                })
            };
            let local = post_mcp_payload(&app, call(922), Vec::new()).await;
            let result = &local["result"];
            assert_eq!(result["transport"], json!("local"), "{local}");
            assert!(result["timing_ms"]["queue"].is_u64(), "{local}");
            assert!(result["timing_ms"]["connect"].is_u64(), "{local}");
            assert!(result["timing_ms"]["execute"].is_u64(), "{local}");
            assert_eq!(result["request_id"], json!("922"), "{local}");

            let forwarded = post_mcp_payload(
                &app,
                call(923),
                vec![
                    ("x-herdr-transport", "relay"),
                    ("x-herdr-request-id", "edge-req-7"),
                ],
            )
            .await;
            let result = &forwarded["result"];
            assert_eq!(result["transport"], json!("relay"), "{forwarded}");
            assert_eq!(result["request_id"], json!("edge-req-7"), "{forwarded}");
            assert!(result["timing_ms"]["queue"].is_u64(), "{forwarded}");
            assert!(result["timing_ms"]["connect"].is_u64(), "{forwarded}");
            assert!(result["timing_ms"]["execute"].is_u64(), "{forwarded}");

            // Non-tool responses stay untouched (initialize answers as SSE).
            let initialize = post_mcp_raw(
                &app,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {"protocolVersion": "2025-11-25"}
                }),
            )
            .await;
            assert!(!initialize.contains("\"transport\""), "{initialize}");
            assert!(!initialize.contains("timing_ms"), "{initialize}");
        });
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn public_inspect_hides_unowned_terminals_with_or_without_list_capability() {
        let _guard = crate::test_env::lock();
        let root = test_root("inspect-terminal-privacy");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for advertised in [true, false] {
            let socket = std::path::PathBuf::from(format!(
                "/tmp/herdr-inspect-{}-{}-{}.sock",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                advertised,
            ));
            let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
            let recorded = spawn_inspect_core_fixture(&socket, None, advertised);
            std::fs::write(config_dir.join("config.json"), json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": socket.to_string_lossy()}
            }).to_string()).unwrap();
            // #936: each iteration models one candidate that admitted this
            // herdr-core config at startup.
            let mut state = test_state_with_snapshot(
                &root.join("tcp"),
                json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
            );
            adopt_env_admitted_backend(&mut state);
            let app = candidate_router(state);
            runtime.block_on(async {
                let inspected = call_public_tool(&app, "herdr_inspect", json!({})).await;
                assert_eq!(inspected["ok"], true, "{inspected}");
                assert_eq!(inspected["terminals"], json!([]));
                assert_eq!(
                    inspected["terminal_details"],
                    "unavailable_without_ownership"
                );
                assert_eq!(inspected["herdr_core"]["live_terminals"], 7);
                assert_eq!(inspected["herdr_core"]["finished_terminals"], 3);
                assert_eq!(
                    inspected["herdr_core"]["terminal_counts_scope"],
                    "global, not visibility-filtered"
                );
                assert_eq!(
                    inspected["herdr_core"]["capabilities"]["server_status"],
                    true
                );
                assert!(
                    !inspected
                        .to_string()
                        .contains("sensitive-terminal-sentinel")
                );
                let calls = recorded.lock().unwrap();
                assert!(
                    calls.iter().any(|(method, _)| method == "server.status"),
                    "{calls:?}"
                );
                assert!(
                    !calls.iter().any(|(method, _)| method == "terminal.list"),
                    "{calls:?}"
                );
            });
            std::fs::remove_file(socket).ok();
        }
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn public_nested_tui_methods_fail_closed_on_herdr_core() {
        // Backend selection is process-global; isolate the probe from parallel
        // tests that may resolve the default TUI backend without an env lock.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "mcp_http::tests::public_nested_tui_methods_child_probe",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env_remove("HERDR_MCP_CONFIG_DIR")
            .env_remove("HERDR_MCP_RUNTIME_BACKEND")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "nested backend child probe failed: stdout={stdout} stderr={stderr}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child probe launched by public_nested_tui_methods_fail_closed_on_herdr_core"]
    fn public_nested_tui_methods_child_probe() {
        use std::os::unix::net::UnixListener;
        let _guard = crate::test_env::lock();
        let root = test_root("nested-backend-isolation");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/hc-nested-{}-{unique}.sock",
            std::process::id()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let tui_socket = std::path::PathBuf::from(format!(
            "/tmp/tui-nested-{}-{unique}.sock",
            std::process::id()
        ));
        let _sock_guard_tui_socket = crate::test_env::TempUnixSocketGuard::file(&tui_socket);
        spawn_core_execution_fixture(&core_socket);
        let listener = UnixListener::bind(&tui_socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::write(config_dir.join("config.json"), json!({
            "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
        }).to_string()).unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("state"),
            json!({
                "workspaces": [{"workspace_id": "w1", "cwd": root.to_string_lossy()}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root.to_string_lossy()}],
                "agents": []
            }),
        );
        state.client = HerdrClient::new(&tui_socket);
        // #936: this probe starts on the `herdr-core` config written above.
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for (method, params) in [
                ("herdr_mcp.agent.task.dispatch", json!({"target": "w1:p1", "text": "do work", "idempotency_key": "nested-dispatch"})),
                ("herdr_mcp.codex_session.resume", json!({"project_root": root.to_string_lossy(), "session_id": "12345678-1234-1234-1234-123456789abc", "pane_id": "w1:p1", "name": "codex"})),
                ("herdr_mcp.codex_session.list", json!({"project_root": root.to_string_lossy()})),
                ("herdr_mcp.codex_session.read", json!({"project_root": root.to_string_lossy()})),
                ("herdr_mcp.agent.task.status", json!({"task_id": "existing"})),
                ("herdr_mcp.agent.task.inbox", json!({})),
                ("herdr_mcp.agent.task.report", json!({"task_id": "existing"})),
                ("herdr_mcp.agent.task.reconcile", json!({"task_id": "existing"})),
                ("herdr_mcp.agent.task.gate.create", json!({"task_id": "existing"})),
                ("herdr_mcp.agent.task.gate.status", json!({"gate_id": "existing"})),
                ("herdr_mcp.agent.task.gate.resolve", json!({"gate_id": "existing"})),
                ("herdr_mcp.agent.task.gate.cancel", json!({"gate_id": "existing"})),
                ("herdr_mcp.exec.wait", json!({"session_id": "old"})),
                ("artifact.import", json!({"artifact_id": "test", "path": root.join("output").to_string_lossy()})),
                ("work.pickup", json!({"pane": "w1:p1"})),
                ("herdr_mcp.skill.list", json!({})),
                ("herdr_mcp.skill.describe", json!({})),
                ("herdr_mcp.skill.load", json!({})),
                ("herdr_mcp.planning.advise", json!({})),
                ("herdr_mcp.github.status", json!({})),
                ("herdr_mcp.cleanup.preview", json!({})),
            ] {
                let result = call_public_tool(&app, "herdr_call", json!({"method": method, "params": params})).await;
                assert_eq!(result["code"], "runtime_capability_unsupported", "{method}: {result}");
                assert_eq!(result["required_capability"], "tui_backend_isolation", "{method}: {result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{method}: {result}");
            }
            for method in [
                " herdr_mcp.agent.task.dispatch",
                "herdr_mcp.agent.task.dispatch ",
                "HERDR_MCP.AGENT.TASK.DISPATCH",
                "herdr_mcp.Agent.task.dispatch",
                " herdr_mcp.codex_session.resume ",
                "HERDR_MCP.CODEX_SESSION.RESUME",
                " artifact.import ",
            ] {
                let result = call_public_tool(&app, "herdr_call", json!({"method": method, "params": {"target": "w1:p1", "text": "do work"}})).await;
                assert_eq!(result["ok"], false, "{method}: {result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{method}: {result}");
                assert!(matches!(result["code"].as_str(), Some("runtime_capability_unsupported" | "herdr_core_method_prohibited")), "{method}: {result}");
            }
            let skill = call_public_tool(&app, "herdr_skill", json!({})).await;
            assert_eq!(skill["required_capability"], "tui_backend_isolation", "{skill}");
            let text_write_target = root.join("home").join("core-blocked-write.txt");
            for text_write_method in [
                "herdr_mcp.text.write",
                " herdr_mcp.text.write ",
                "HERDR_MCP.TEXT.WRITE",
            ] {
                let text_write = call_public_tool(
                    &app,
                    "herdr_call",
                    json!({
                        "method": text_write_method,
                        "params": {
                            "path": text_write_target.to_string_lossy(),
                            "content": "hello",
                            "sha256": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
                        }
                    }),
                )
                .await;
                assert_eq!(text_write["ok"], false, "{text_write_method}: {text_write}");
                assert_eq!(
                    text_write["code"], "runtime_capability_unsupported",
                    "{text_write_method}: {text_write}"
                );
                assert_eq!(
                    text_write["required_capability"], "public_tool_policy_parity",
                    "{text_write_method}: {text_write}"
                );
                assert_eq!(
                    text_write["delivery_state"], "not_delivered",
                    "{text_write_method}: {text_write}"
                );
            }
            assert!(
                !text_write_target.exists(),
                "refused herdr_mcp.text.write must not touch the filesystem"
            );
            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            assert_eq!(methods["ok"], true, "{methods}");
            let method_rows = methods["methods"].as_array().unwrap();
            for blocked_local in [
                "herdr_mcp.skill.list",
                "herdr_mcp.planning.advise",
                "herdr_mcp.github.status",
                "herdr_mcp.cleanup.preview",
                "herdr_mcp.exec.wait",
                "herdr_mcp.text.write",
            ] {
                let row = method_rows
                    .iter()
                    .find(|entry| entry["method"] == blocked_local)
                    .unwrap_or_else(|| panic!("missing local schema {blocked_local}: {methods}"));
                assert_eq!(row["servable"], false, "{blocked_local}: {row}");
                assert_eq!(row["blocked_on_backend"], true, "{blocked_local}: {row}");
            }
            let text_read_row = method_rows
                .iter()
                .find(|entry| entry["method"] == "herdr_mcp.text.read")
                .unwrap_or_else(|| panic!("missing herdr_mcp.text.read schema: {methods}"));
            assert_eq!(text_read_row["servable"], true, "{text_read_row}");
            assert_eq!(
                text_read_row["blocked_on_backend"], false,
                "{text_read_row}"
            );
            let list = call_public_tool(&app, "herdr_call", json!({"method": "artifact.list", "params": {}})).await;
            assert_eq!(list["ok"], true, "{list}");
            assert_eq!(list["artifacts"], json!([]));
            let continuity = call_public_tool(&app, "herdr_call", json!({"method": "continuity.list", "params": {}})).await;
            assert_eq!(continuity["ok"], true, "{continuity}");
            assert_eq!(continuity["candidates"], json!([]));
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            // #991: admission pins the startup inputs, so a later
            // `HERDR_MCP_RUNTIME_BACKEND` mutation is ignored. A live runtime
            // can still be drifted the only way startup inputs can move: an
            // edit to the pinned config file. It fails closed and asks for a
            // restart without ever re-admitting onto the TUI socket.
            std::fs::write(
                config_dir.join("config.json"),
                br#"{"runtime":{"backend":"tui"}}"#,
            )
            .unwrap();
            unsafe { env::set_var("HERDR_MCP_RUNTIME_BACKEND", "tui") };
            for method in ["herdr_mcp.agent.task.dispatch", "herdr_mcp.codex_session.resume"] {
                let (status, result) = public_tool_response(
                    &app,
                    "herdr_call",
                    json!({"method": method, "params": {}}),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "{method}: {result}");
                assert_eq!(result["code"], "invalid_runtime_backend", "{method}: {result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{method}: {result}");
                assert!(
                    result["message"].as_str().unwrap().contains("restart the runtime"),
                    "{method}: {result}"
                );
            }
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_file(core_socket).ok();
        std::fs::remove_file(tui_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn public_mcp_tools_fail_closed_when_selected_backend_lacks_or_forbids_them() {
        let _guard = crate::test_env::lock();
        let root = test_root("runtime-backend-admission");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("tui-only-marker.txt"), "fixture\n").unwrap();
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        // Unix socket paths must stay under SUN_LEN, so this fixture socket
        // lives directly in /tmp instead of the longer test root.
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-922-core-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        std::fs::remove_file(&core_socket).ok();
        spawn_core_execution_fixture(&core_socket);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let snapshot = json!({
            "workspaces": [{"workspace_id": "w_fixture", "cwd": project.to_string_lossy()}],
            "panes": [{"pane_id": "p_fixture", "workspace_id": "w_fixture", "cwd": project.to_string_lossy()}],
            "agents": [],
            "tabs": []
        });
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        // #936: this router admits the `herdr-core` selection configured above,
        // exactly like a candidate that started with that config.
        let mut state = test_state_with_snapshot(&root.join("tcp-core"), snapshot.clone());
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);

        // 1. Explicit herdr-core must not execute herdr_fs_list through the TUI snapshot.
        // The environment guard is process-global, so this test drives the HTTP
        // router on a current-thread runtime instead of holding the guard across
        // an async test's awaits.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let fs_list = call_public_tool(
                &app,
                "herdr_fs_list",
                json!({"path": project.to_string_lossy()}),
            )
            .await;
            // The fixture terminal has no proven local cwd, so the TUI pane
            // in the snapshot must not authorize this directory.
            assert_eq!(fs_list["ok"], false, "{fs_list}");
            assert_eq!(fs_list["reason"], "outside_managed_roots", "{fs_list}");

            for (tool, arguments) in [
                (
                    "herdr_fs_grep",
                    json!({"root": project.to_string_lossy(), "pattern": "fixture"}),
                ),
                (
                    "herdr_fs_image",
                    json!({"path": project.join("tui-only-marker.txt").to_string_lossy()}),
                ),
                (
                    "herdr_fs_patch",
                    json!({"root": project.to_string_lossy(), "patch": ""}),
                ),
                (
                    "herdr_git",
                    json!({"root": project.to_string_lossy(), "action": "status"}),
                ),
            ] {
                let rejected = call_public_tool(&app, tool, arguments).await;
                assert_eq!(rejected["ok"], false, "{tool}: {rejected}");
                assert_eq!(
                    rejected["reason"], "outside_managed_roots",
                    "{tool}: {rejected}"
                );
            }

            // `herdr_since` still has no Core route: `events.subscribe` is
            // advertised by the fixture, so it reaches the explicit TUI-route
            // gate instead of the capability table.
            let rejected = call_public_tool(&app, "herdr_since", json!({"cursor": 0})).await;
            assert_eq!(rejected["ok"], false, "herdr_since");
            assert_eq!(
                rejected["code"], "runtime_capability_unsupported",
                "herdr_since"
            );
            assert_eq!(
                rejected["required_capability"], "public_tool_route",
                "herdr_since"
            );
            assert_eq!(rejected["retryable"], false, "herdr_since");
            assert_eq!(rejected["delivery_state"], "not_delivered", "herdr_since");

            // The backend-aware inspect path is still served.
            let inspect = call_public_tool(&app, "herdr_inspect", json!({})).await;
            assert_eq!(inspect["ok"], true);
            assert_eq!(inspect["runtime_backend"]["selected"], "herdr-core");

            // Raw `herdr_call` forwarding is restricted to the read-only
            // allowlist on herdr-core, never the TUI socket: `pane.list` is a
            // TUI-only method and is refused before `hc` is contacted.
            let forwarded = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "pane.list", "params": {}}),
            )
            .await;
            assert_eq!(forwarded["ok"], false);
            assert_eq!(forwarded["code"], "herdr_core_method_prohibited");
            assert_eq!(forwarded["runtime_backend"], "herdr-core");
            assert_eq!(forwarded["delivery_state"], "not_delivered");

            // 2. An invalid backend selection fails closed at the same public
            //    entry. #991: admission reads the pinned startup inputs, so a
            //    later `HERDR_MCP_RUNTIME_BACKEND` mutation is ignored; the
            //    drift lands through the pinned config file instead.
            unsafe { env::set_var("HERDR_MCP_RUNTIME_BACKEND", "auto") };
            std::fs::write(
                config_dir.join("config.json"),
                br#"{"runtime":{"backend":"bogus"}}"#,
            )
            .unwrap();
            let (status, invalid) = public_tool_response(
                &app,
                "herdr_fs_list",
                json!({"path": project.to_string_lossy()}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{invalid}");
            assert_eq!(invalid["ok"], false);
            assert_eq!(invalid["code"], "invalid_runtime_backend");
            assert_eq!(invalid["retryable"], false);
            assert_eq!(invalid["delivery_state"], "not_delivered");

            // 3. Default TUI selection keeps the existing behavior byte-for-byte,
            //    but only for a runtime that admitted TUI: the live `herdr-core`
            //    router must not follow the config back to TUI (#936).
            std::fs::write(
                config_dir.join("config.json"),
                br#"{"runtime":{"backend":"tui"}}"#,
            )
            .unwrap();
            unsafe {
                env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
                env::remove_var("HERDR_MCP_CONFIG_DIR");
            }
            let (status, switched) = public_tool_response(
                &app,
                "herdr_fs_list",
                json!({"path": project.to_string_lossy()}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{switched}");
            assert_eq!(switched["ok"], false);
            assert_eq!(switched["code"], "invalid_runtime_backend");
            assert_eq!(switched["retryable"], false);
            assert_eq!(switched["delivery_state"], "not_delivered");
            assert!(
                switched["message"]
                    .as_str()
                    .unwrap()
                    .contains("restart the runtime"),
                "{switched}"
            );
            let tui_app =
                candidate_router(test_state_with_snapshot(&root.join("tcp-tui"), snapshot));
            let tui_list = call_public_tool(
                &tui_app,
                "herdr_fs_list",
                json!({"path": project.to_string_lossy()}),
            )
            .await;
            assert_eq!(tui_list["ok"], true);
            assert_eq!(tui_list["count"], 1);
        });

        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// #768 Phase 2 slice 2: the root-lease gate in front of `herdr-core`
    /// execution-class routes. With no lease the existing refusal is unchanged;
    /// an active root lease refuses the route as `single_writer_lease_conflict`
    /// before dispatch; a backend drift still reports `invalid_runtime_backend`
    /// first (#941 stays the first check). No request byte reaches Core.
    #[cfg(unix)]
    #[test]
    fn core_execution_routes_pass_the_root_lease_gate_before_dispatch() {
        use crate::state_store::mutation_leases::MutationLeaseAcquireInput;

        let _guard = crate::test_env::lock();
        let root = test_root("core-exec-lease-gate");
        let project = root.join("project");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-execgate-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let recorded = spawn_recording_core_fixture(&core_socket, None);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let exec_args = json!({
            "root": project.to_string_lossy(),
            "command": "true",
            "steps": [],
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // 1. No root lease: the gate passes and the request stops at the
            //    admitted Core capability fence. C3 made `herdr_exec` servable,
            //    so the fence is now Core's `herdr-app` layout document
            //    (`doc.get`), which this recording fixture does not advertise;
            //    the request is still `not_delivered` with no business RPC.
            let allowed = call_public_tool(&app, "herdr_exec", exec_args.clone()).await;
            assert_eq!(allowed["ok"], false, "{allowed}");
            assert_eq!(
                allowed["code"], "runtime_capability_unsupported",
                "{allowed}"
            );
            assert_eq!(allowed["required_capability"], "doc_get", "{allowed}");
            assert_eq!(allowed["delivery_state"], "not_delivered", "{allowed}");

            // 2. Active root lease: refused before dispatch with the shared
            //    single-writer conflict envelope.
            // Acquire against the real clock: the enforcement path compares
            // `expires_at` with `mutation_lease_now_ms()`, so a synthetic past
            // timestamp would already be expired and prove nothing.
            let acquired_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            store
                .lock()
                .unwrap()
                .acquire_mutation_lease(MutationLeaseAcquireInput {
                    project_root: &project.to_string_lossy(),
                    lane_key: Some("*"),
                    holder_id: "other-writer",
                    intent: None,
                    lease_token: None,
                    ttl_seconds: Some(600),
                    workspace_id: None,
                    pane_id: None,
                    branch: None,
                    now_ms: acquired_at,
                })
                .unwrap();
            for (tool, arguments) in [
                ("herdr_exec", exec_args.clone()),
                (
                    "herdr_exec_start",
                    json!({"root": project.to_string_lossy(), "command": "true"}),
                ),
            ] {
                let blocked = call_public_tool(&app, tool, arguments).await;
                assert_eq!(blocked["ok"], false, "{tool}: {blocked}");
                assert_eq!(
                    blocked["code"], "single_writer_lease_conflict",
                    "{tool}: {blocked}"
                );
                assert_eq!(
                    blocked["delivery_state"], "not_delivered",
                    "{tool}: {blocked}"
                );
                assert_eq!(blocked["retryable"], false, "{tool}: {blocked}");
            }

            // 3. #941 stays first: a drifted backend reports
            //    invalid_runtime_backend even while the lease is held. #991:
            //    the drift lands through the pinned config file; a later env
            //    mutation alone is ignored.
            unsafe { env::set_var("HERDR_MCP_RUNTIME_BACKEND", "auto") };
            std::fs::write(
                config_dir.join("config.json"),
                br#"{"runtime":{"backend":"bogus"}}"#,
            )
            .unwrap();
            let (status, drift) = public_tool_response(&app, "herdr_exec", exec_args).await;
            assert_eq!(status, StatusCode::CONFLICT, "{drift}");
            assert_eq!(drift["code"], "invalid_runtime_backend", "{drift}");
            assert_eq!(drift["delivery_state"], "not_delivered", "{drift}");
        });
        assert!(
            recorded.lock().unwrap().is_empty(),
            "lease/public refusals must not reach herdr-core"
        );
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// #768 Phase 2 slice 3: `workstation.preflight` must never wrap a
    /// `herdr-core` failure into `ok: true`. The Core envelope propagates
    /// unchanged (`not_delivered`, `fallback_allowed:false`), while a TUI router
    /// keeps its normal preflight.
    #[cfg(unix)]
    #[test]
    fn herdr_core_preflight_propagates_fail_closed_core_envelopes() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-preflight-failclosed");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        // Unix socket paths must stay under SUN_LEN, so this intentionally
        // absent endpoint lives directly in /tmp instead of the deep per-test
        // root (whose label+PID+nanos name alone spends most of the budget).
        let missing_socket = PathBuf::from(format!(
            "/tmp/hc-preflight-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_missing_socket =
            crate::test_env::TempUnixSocketGuard::file(&missing_socket);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": missing_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let preflight = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "workstation.preflight", "params": {"endpoint_limit": 0}}),
            )
            .await;
            assert_eq!(preflight["ok"], false, "{preflight}");
            assert!(
                matches!(
                    preflight["code"].as_str(),
                    Some("herdr_core_unreachable" | "herdr_core_socket_error")
                ),
                "{preflight}"
            );
            assert_eq!(preflight["delivery_state"], "not_delivered", "{preflight}");
            assert_eq!(preflight["fallback_allowed"], false, "{preflight}");
            assert_eq!(preflight["retryable"], false, "{preflight}");
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// #768 Phase 2 slice 3: `herdr_methods`, `herdr_inspect` and the forwarded
    /// `server.status` all address the same admitted client, and their surfaces
    /// are explicit observation projections (never authorization/ownership).
    /// A same-node, wrong-PID conditional target is rejected after connect but
    /// before the admission hello, with zero bytes written.
    #[cfg(unix)]
    #[test]
    fn herdr_core_read_only_routes_share_one_client_and_project_observations() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-slice3-observations");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = PathBuf::from(format!(
            "/tmp/hc-slice3-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let log = root.join("calls.log");
        let core = start_core_child(&core_socket, &log);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            assert_eq!(methods["ok"], true, "{methods}");
            assert!(
                methods["capability_projection"]
                    .as_str()
                    .is_some_and(|value| value.contains("not authorization")),
                "{methods}"
            );
            let inspected = methods["methods"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["method"] == "server.status")
                .expect("server.status is declared");
            assert_eq!(inspected["declared_only"], true, "{inspected}");
            let core_id = methods["herdr_core"]["core_id"].clone();
            let target = methods["herdr_core"]["target_ref"]
                .as_str()
                .unwrap()
                .to_owned();

            let inspect = call_public_tool(&app, "herdr_inspect", json!({})).await;
            assert_eq!(inspect["ok"], true, "{inspect}");
            assert!(
                inspect["terminal_ownership"]
                    .as_str()
                    .is_some_and(|value| value.contains("not_asserted")),
                "{inspect}"
            );

            let status = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "server.status", "params": {"expected_core_target": target}}),
            )
            .await;
            assert_eq!(status["ok"], true, "{status}");
            assert_eq!(status["result"]["live"], 7, "{status}");

            // Same node, wrong peer PID: refused after connect, before hello.
            let baseline = std::fs::read_to_string(&log).unwrap();
            let wrong_pid = hc_target_segment_bumped(&target, 1);
            let rejected = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "server.status", "params": {"expected_core_target": wrong_pid}}),
            )
            .await;
            assert_eq!(rejected["code"], "herdr_core_target_changed", "{rejected}");
            assert_eq!(rejected["delivery_state"], "not_delivered", "{rejected}");
            assert_eq!(rejected["fallback_allowed"], false, "{rejected}");
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                baseline,
                "a pre-hello peer-PID mismatch must write no request byte"
            );
            // The same admitted client/identity answered every read-only route.
            assert_eq!(core_id, json!("fixture-core-a"), "{methods}");
            assert_eq!(
                inspect["herdr_core"]["core_id"], core_id,
                "herdr_methods and herdr_inspect must report the same Core identity: {inspect}"
            );
        });
        drop(core);
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// The public route refuses operations whose policy or identity contracts
    /// cannot be preserved and never delivers them to herdr-core.
    #[cfg(unix)]
    #[test]
    fn herdr_core_public_routes_fail_closed_without_delivery() {
        let _guard = crate::test_env::lock();
        let root = test_root("herdr-core-policy-contract");
        let project = root.join("project");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let file = project.join("notes.txt");
        std::fs::write(&file, "original\n").unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-contract-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let recorded = spawn_recording_core_fixture(&core_socket, None);
        std::fs::write(config_dir.join("config.json"), json!({
            "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
        }).to_string()).unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        // #936: this router admits the `herdr-core` config written above.
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // C3 made `herdr_exec` servable, so the surviving refusal is the
            // admitted Core capability fence: this fixture advertises no
            // `doc.get` layout document, and the request is still refused
            // before any business RPC.
            let exec_result = call_public_tool(
                &app,
                "herdr_exec",
                json!({"root": project.to_string_lossy(), "command": "true", "steps": []}),
            )
            .await;
            assert_eq!(exec_result["code"], "runtime_capability_unsupported", "herdr_exec: {exec_result}");
            assert_eq!(exec_result["required_capability"], "doc_get", "herdr_exec: {exec_result}");
            assert_eq!(exec_result["delivery_state"], "not_delivered", "herdr_exec: {exec_result}");
            // C3 sessions are servable now and stay inside this process: a
            // caller-supplied id only ever addresses a session this runtime
            // registered, never a Core terminal address.
            for (tool, arguments) in [
                ("herdr_exec_read", json!({"session_id": "t1", "offset": 10})),
                ("herdr_exec_kill", json!({"session_id": "t1"})),
            ] {
                let result = call_public_tool(&app, tool, arguments).await;
                assert_eq!(result["ok"], false, "{tool}: {result}");
                assert_eq!(result["reason"], "session_not_found", "{tool}: {result}");
            }
            // C4 made `herdr_prompt` servable on Core for explicitly addressed
            // Core targets (`core:<terminal>` / `core_ref_v1|...`); bare targets
            // like `"t1"` are refused before any Core RPC with `invalid_params`.
            for arguments in [
                json!({"target": "t1", "text": "continue"}),
                json!({"target": "t1", "text": "continue", "inject_task_identity": false}),
                json!({"target": "t1", "text": "continue", "steer": true}),
            ] {
                let result = call_public_tool(&app, "herdr_prompt", arguments).await;
                assert_eq!(result["ok"], false, "{result}");
                assert_eq!(result["code"], "invalid_params", "{result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{result}");
                assert_eq!(result["fallback_allowed"], false, "{result}");
            }
            for method in ["doc.get", "terminal.get", "terminal.list", "terminal.read", "terminal.wait", " TERMINAL.READ ", "machine.exec", "file.read", "terminal.send"] {
                let result = call_public_tool(&app, "herdr_call", json!({"method": method, "params": {"terminal": "t1", "path": file.to_string_lossy()}})).await;
                assert_eq!(result["code"], "herdr_core_method_prohibited", "{method}: {result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{method}: {result}");
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "original\n");
            assert!(recorded.lock().unwrap().is_empty(), "refused calls must not reach herdr-core");
            // `herdr_exec_start` is servable too, so it must be measured apart:
            // Core may only be asked for root topology (`terminal.list`), never
            // for `file.*`, `machine.exec`, or `terminal.run`, and this fixture
            // proves no managed root.
            let start = call_public_tool(
                &app,
                "herdr_exec_start",
                json!({"root": project.to_string_lossy(), "command": "true"}),
            )
            .await;
            assert_eq!(start["ok"], false, "herdr_exec_start: {start}");
            assert_eq!(start["reason"], "outside_managed_roots", "herdr_exec_start: {start}");
            assert_eq!(
                recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(method, _)| method.clone())
                    .collect::<Vec<_>>(),
                vec!["terminal.list".to_owned()],
                "exec_start must ask Core for topology only"
            );
            recorded.lock().unwrap().clear();
            for (tool, arguments) in [
                ("herdr_fs_read", json!({"path": file.to_string_lossy()})),
                ("herdr_fs_write", json!({"path": file.to_string_lossy(), "content": "changed"})),
                ("herdr_fs_edit", json!({"path": file.to_string_lossy(), "old_string": "original", "new_string": "changed"})),
                ("herdr_fs_patch", json!({"root": project.to_string_lossy(), "patch": "*** Begin Patch\n*** Add File: x.txt\n+x\n*** End Patch\n"})),
                ("herdr_git", json!({"root": project.to_string_lossy(), "action": "status"})),
            ] {
                let denied = call_public_tool(&app, tool, arguments).await;
                assert_eq!(denied["ok"], false, "{tool}: {denied}");
                assert_eq!(denied["reason"], "outside_managed_roots", "{tool}: {denied}");
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "original\n");
            let fs_methods: Vec<String> = recorded
                .lock()
                .unwrap()
                .iter()
                .map(|(method, _)| method.clone())
                .collect();
            assert_eq!(
                fs_methods,
                vec!["terminal.list".to_owned(); 5],
                "file/git tools must ask Core for topology only: {fs_methods:?}"
            );
            let status = call_public_tool(&app, "herdr_call", json!({"method": "server.status", "params": {}})).await;
            assert_eq!(status["ok"], true, "{status}");

            // A second independent public request can bind its inspection to
            // the Unix listener identified by the previous methods request.
            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            assert_eq!(methods["ok"], true, "{methods}");
            let target = methods["herdr_core"]["target_ref"].as_str().unwrap();
            let matched = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "server.status", "params": {
                    "expected_core_target": target
                }}),
            ).await;
            assert_eq!(matched["ok"], true, "{matched}");
            assert_eq!(matched["result"]["live"], 7);
            assert!(recorded.lock().unwrap().last().unwrap().1.get("expected_core_target").is_none());

            let changed = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": "server.status", "params": {
                    "expected_core_target": hc_target_segment_bumped(target, 2)
                }}),
            ).await;
            assert_eq!(changed["code"], "herdr_core_target_changed", "{changed}");
            assert_eq!(changed["delivery_state"], "not_delivered");
            assert_eq!(changed["fallback_allowed"], false);
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    fn spawn_mutable_terminal_fixture(
        socket: &std::path::Path,
        terminals: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::thread;

        let listener = UnixListener::bind(socket).unwrap();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = recorded.clone();
        thread::spawn(move || {
            for _ in 0..256 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let id = request["id"].clone();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    if method != "hello" {
                        sink.lock().unwrap().push(method.clone());
                    }
                    let result = match method.as_str() {
                        "hello" => json!({
                            "generation": 1,
                            "version": "fixture-c1",
                            "framed": false,
                            "core": {"id": "core-c1", "name": "fixture"},
                            "methods": [
                                "hello",
                                "server.status",
                                "terminal.list",
                                "file.read",
                                "file.write",
                                "file.edit"
                            ],
                            "features": []
                        }),
                        "terminal.list" => json!({
                            "terminals": terminals.lock().unwrap().clone(),
                            "hidden_finished": 0,
                            "machines": []
                        }),
                        "server.status" => json!({"live": 1, "finished": 0}),
                        _ => json!({"unexpected_method": method}),
                    };
                    writeln!(
                        stream,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    )
                    .unwrap();
                    let _ = stream.flush();
                }
            }
        });
        recorded
    }

    #[cfg(unix)]
    fn live_core_terminal(address: &str, cwd: &std::path::Path, pid: u32) -> Value {
        let cwd = cwd.to_string_lossy().to_string();
        json!({
            "address": address,
            "state": "live",
            "cwd": cwd,
            "created_ms": 10,
            "keep": true,
            "labels": {
                "herdr_mcp_managed": "true",
                "herdr.space": "label-is-not-membership"
            },
            "foreground": {"pid": pid, "name": "test", "argv": [], "cwd": cwd}
        })
    }

    /// Core read-only file tools run in this runtime against a temp project
    /// whose cwd was proven by `terminal.list`. `file.*` is not called, and a
    /// managed label does not decide the root.
    #[cfg(unix)]
    #[test]
    fn core_fs_read_list_grep_image_use_terminal_topology_not_hc_files() {
        exercise_core_reads(false);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn user_ordinary_requests_finish_while_protected_probe_is_parked() {
        // Given a private process so parking the production slot cannot affect other tests.
        const CHILD: &str = "HERDR_TEST_PARK_PATH_PROBE";
        if env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        exercise_core_reads(true);
    }

    /// user keeps ordinary file reads and health checks alive even with symlinked HOME |
    /// Given a parked protected probe slot and HOME set to a symlink to the same dir |
    /// When an ordinary workspace root is validated and file/inspect/health run |
    /// Then all succeed (200 OK, not 409) without re-probing HOME, while drift still fences health.
    #[cfg(target_os = "macos")]
    #[test]
    fn user_ordinary_requests_finish_while_protected_probe_is_parked_with_symlinked_home() {
        const CHILD: &str = "HERDR_TEST_PARK_PATH_PROBE_SYMLINK_HOME";
        if env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        exercise_core_reads_with_home(true, true);
    }

    #[cfg(unix)]
    fn exercise_core_reads(park: bool) {
        exercise_core_reads_with_home(park, false);
    }

    #[cfg(unix)]
    fn exercise_core_reads_with_home(park: bool, symlink_home: bool) {
        let _guard = crate::test_env::lock();
        let root = test_root("core-fs-read");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let previous_home = env::var_os("HOME");
        if symlink_home {
            let home_real = root.join("home-real");
            let home_link = root.join("home-link");
            std::fs::create_dir_all(&home_real).unwrap();
            std::os::unix::fs::symlink(&home_real, &home_link).unwrap();
            unsafe {
                env::set_var("HOME", &home_link);
            }
        }
        let project = root.join("project");
        let outside_dir = root.join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&project)
                .status()
                .unwrap()
                .success()
        );
        let notes = project.join("notes.txt");
        std::fs::write(&notes, "alpha-marker\n").unwrap();
        let image_path = project.join("dot.png");
        {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
                .unwrap();
            std::fs::write(&image_path, bytes).unwrap();
        }
        let outside = outside_dir.join("secret.txt");
        std::fs::write(&outside, "nope\n").unwrap();
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-c1-read-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let terminals = std::sync::Arc::new(std::sync::Mutex::new(vec![live_core_terminal(
            "t-live",
            &project,
            std::process::id(),
        )]));
        let recorded = spawn_mutable_terminal_fixture(&core_socket, terminals);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let previous_broker = env::var_os("HERDR_MCP_TCC_BROKER");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
            env::remove_var("HERDR_MCP_TCC_BROKER");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({
                "workspaces": [{"workspace_id": "w_tui", "cwd": outside_dir.to_string_lossy()}],
                "panes": [{"pane_id": "p_tui", "workspace_id": "w_tui", "cwd": outside_dir.to_string_lossy()}],
                "agents": [],
                "tabs": []
            }),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            #[cfg(target_os = "macos")]
            let _release = park.then(|| {
                use crate::macos_permissions::{
                    BoundedRealPath, bounded_real_path, park_path_probe,
                };
                let release = park_path_probe();
                let alias = root.join("alias");
                std::os::unix::fs::symlink(&project, &alias).unwrap();
                assert_eq!(
                    bounded_real_path(&alias.join("notes.txt")),
                    BoundedRealPath::TimedOut
                );
                assert_eq!(
                    bounded_real_path(&project.join("missing")),
                    BoundedRealPath::NotFound
                );
                release
            });
            // When admission must revalidate an ordinary workspace root.
            if park {
                std::fs::write(
                    config_dir.join("config.json"),
                    json!({
                        "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket},
                        "workspace_roots": [project]
                    })
                    .to_string(),
                )
                .unwrap();
            }
            let read = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": notes.to_string_lossy()}),
            )
            .await;
            assert_eq!(read["ok"], true, "{read}");
            assert_eq!(read["content"], "alpha-marker\n", "{read}");

            if park {
                // Then read, inspect and health complete before release, and drift still fences health.
                let inspect = call_public_tool(&app, "herdr_inspect", json!({})).await;
                assert_eq!(inspect["ok"], true, "{inspect}");
                let health = || {
                    app.clone().oneshot(
                        Request::builder()
                            .uri("/health")
                            .body(Body::empty())
                            .unwrap(),
                    )
                };
                assert_eq!(health().await.unwrap().status(), StatusCode::OK);
                std::fs::write(
                    config_dir.join("config.json"),
                    r#"{"runtime":{"backend":"tui"}}"#,
                )
                .unwrap();
                assert_eq!(
                    health().await.unwrap().status(),
                    StatusCode::SERVICE_UNAVAILABLE
                );
                return;
            }

            let listed = call_public_tool(
                &app,
                "herdr_fs_list",
                json!({"path": project.to_string_lossy()}),
            )
            .await;
            assert_eq!(listed["ok"], true, "{listed}");
            let names = listed["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|entry| entry["name"].as_str())
                .collect::<Vec<_>>();
            assert!(names.contains(&"notes.txt"), "{listed}");

            let grep = call_public_tool(
                &app,
                "herdr_fs_grep",
                json!({"root": project.to_string_lossy(), "pattern": "alpha-marker"}),
            )
            .await;
            assert_eq!(grep["ok"], true, "{grep}");
            assert!(grep.to_string().contains("alpha-marker"), "{grep}");

            let image = call_public_tool(
                &app,
                "herdr_fs_image",
                json!({"path": image_path.to_string_lossy()}),
            )
            .await;
            assert_eq!(image["ok"], true, "{image}");
            assert_eq!(image["mime_type"], "image/png", "{image}");

            let denied = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": outside.to_string_lossy()}),
            )
            .await;
            let tui_snapshot = json!({
                "panes": [{"pane_id": "w1:p1", "cwd": project.to_string_lossy()}],
                "agents": [],
                "workspaces": []
            });
            let tui_denied =
                crate::fs_tools::read(&tui_snapshot, &json!({"path": outside.to_string_lossy()}));
            assert_eq!(denied["ok"], false, "{denied}");
            assert_eq!(
                denied["reason"], tui_denied["reason"],
                "{denied} vs {tui_denied}"
            );
            assert_eq!(denied["reason"], "outside_managed_roots");

            // C3 made `herdr_exec` servable, but this profile advertises no
            // `doc.get` layout document, so the workspace fence still refuses
            // it before Core is asked for anything beyond the handshake.
            let exec = call_public_tool(
                &app,
                "herdr_exec",
                json!({"root": project.to_string_lossy(), "command": "true", "steps": []}),
            )
            .await;
            assert_eq!(exec["code"], "runtime_capability_unsupported", "{exec}");
            assert_eq!(exec["required_capability"], "doc_get", "{exec}");
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "alpha-marker\n");

            let methods = recorded.lock().unwrap().clone();
            assert!(
                methods.iter().all(|method| method == "terminal.list"),
                "Core file tools must not call file.*: {methods:?}"
            );
            assert_eq!(methods.len(), 5, "{methods:?}");
        });
        unsafe {
            match previous_home {
                Some(value) => env::set_var("HOME", value),
                None => env::remove_var("HOME"),
            }
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
            match previous_broker {
                Some(value) => env::set_var("HERDR_MCP_TCC_BROKER", value),
                None => env::remove_var("HERDR_MCP_TCC_BROKER"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// A terminal that leaves a project, disappears, or is remote, finished,
    /// or label-only does not keep the old root readable.
    #[cfg(unix)]
    #[test]
    fn core_fs_read_refuses_when_terminal_root_changes_or_is_ineligible() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-fs-refuse");
        let project_a = root.join("project-a");
        let project_b = root.join("project-b");
        for project in [&project_a, &project_b] {
            std::fs::create_dir_all(project).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(project)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let file_a = project_a.join("a.txt");
        let file_b = project_b.join("b.txt");
        std::fs::write(&file_a, "aaa\n").unwrap();
        std::fs::write(&file_b, "bbb\n").unwrap();
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-c1-refuse-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let pid = std::process::id();
        let terminals = std::sync::Arc::new(std::sync::Mutex::new(vec![live_core_terminal(
            "t-live", &project_a, pid,
        )]));
        let _recorded = spawn_mutable_terminal_fixture(&core_socket, terminals.clone());
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let previous_broker = env::var_os("HERDR_MCP_TCC_BROKER");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
            env::remove_var("HERDR_MCP_TCC_BROKER");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let first = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_a.to_string_lossy()}),
            )
            .await;
            assert_eq!(first["ok"], true, "{first}");

            *terminals.lock().unwrap() = vec![live_core_terminal("t-live", &project_b, pid)];
            let moved = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_a.to_string_lossy()}),
            )
            .await;
            assert_eq!(moved["reason"], "outside_managed_roots", "{moved}");
            let moved_to = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_b.to_string_lossy()}),
            )
            .await;
            assert_eq!(moved_to["ok"], true, "{moved_to}");

            terminals.lock().unwrap().clear();
            let gone = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_b.to_string_lossy()}),
            )
            .await;
            assert_eq!(gone["reason"], "outside_managed_roots", "{gone}");

            let mut remote = live_core_terminal("rohan/t9", &project_a, pid);
            remote["created_ms"] = json!(10);
            let mut finished = live_core_terminal("t-finished", &project_a, pid);
            finished["state"] = json!("finished");
            finished["foreground"] = Value::Null;
            let label_only = json!({
                "address": "t-label",
                "state": "live",
                "labels": {"herdr.space": "project-a", "herdr_mcp_managed": "true"},
                "foreground": {"pid": pid, "name": "test", "argv": [], "cwd": project_a.to_string_lossy()}
            });
            *terminals.lock().unwrap() = vec![
                remote,
                finished,
                label_only,
                live_core_terminal("t-other", &project_b, pid),
            ];
            let remote_root = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_a.to_string_lossy()}),
            )
            .await;
            assert_eq!(remote_root["reason"], "outside_managed_roots", "{remote_root}");
            let other = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_b.to_string_lossy()}),
            )
            .await;
            assert_eq!(other["ok"], true, "{other}");
        });

        let mut owned = live_core_terminal("t-owned", &project_a, pid);
        owned["labels"] = json!({});
        let mut older = live_core_terminal("t-old", &project_a, pid);
        older["created_ms"] = json!(1);
        let mut spawned = live_core_terminal("t-new", &project_a, pid);
        spawned["created_ms"] = json!(50);
        let independent = live_core_terminal("t-other", &project_b, pid);
        let excluded = std::collections::BTreeSet::from(["t-owned".to_owned()]);
        let gaps = [crate::core_topology::SpawnGap {
            cwd: project_a.clone(),
            since_ms: 20,
        }];
        let list = json!({
            "terminals": [owned, older, spawned, independent]
        });
        let cwds = crate::core_topology::proven_local_cwds(&list, &excluded, &gaps);
        let ids = cwds.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, vec!["core:t-old", "core:t-other"], "{cwds:?}");

        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
            match previous_broker {
                Some(value) => env::set_var("HERDR_MCP_TCC_BROKER", value),
                None => env::remove_var("HERDR_MCP_TCC_BROKER"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// A receipt-lost `core:<template>` spawn persists a cwd-scoped `SpawnGap`
    /// on the existing task record so public `POST /mcp herdr_fs_read` and
    /// `core_topology::fs_snapshot` distrust unprovable new terminals in that
    /// directory while still admitting older terminals there and terminals in
    /// other directories.
    #[cfg(unix)]
    #[test]
    fn core_fs_read_excludes_new_terminal_in_receipt_lost_spawn_gap_via_public_entry() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::thread;

        let _guard = crate::test_env::lock();
        let root = test_root("core-fs-spawn-gap");
        let dir_x = root.join("project-x");
        let dir_y = root.join("project-y");
        for project in [&dir_x, &dir_y] {
            std::fs::create_dir_all(project).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(project)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let file_x = dir_x.join("x.txt");
        let file_y = dir_y.join("y.txt");
        std::fs::write(&file_x, "xxx\n").unwrap();
        std::fs::write(&file_y, "yyy\n").unwrap();

        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-c1-gap-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let terminals: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let run_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let listener = UnixListener::bind(&core_socket).unwrap();
            let terminals = terminals.clone();
            let run_calls = run_calls.clone();
            thread::spawn(move || {
                for _ in 0..128 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let id = request["id"].clone();
                        let method = request["method"].as_str().unwrap_or_default().to_owned();
                        if method == "terminal.run" {
                            run_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            // Simulate receipt loss: drop connection after receiving terminal.run.
                            break;
                        }
                        let result = match method.as_str() {
                            "hello" => json!({
                                "generation": 1,
                                "version": "fixture-c1-gap",
                                "framed": false,
                                "core": {"id": "core-c1-gap", "name": "fixture"},
                                "methods": [
                                    "hello",
                                    "server.status",
                                    "templates.list",
                                    "terminal.list",
                                    "terminal.run"
                                ],
                                "features": []
                            }),
                            "templates.list" => json!({
                                "templates": [
                                    {"name": "reviewer", "description": "rev", "command": "pi", "error": null}
                                ]
                            }),
                            "terminal.list" => json!({
                                "terminals": terminals.lock().unwrap().clone(),
                                "hidden_finished": 0,
                                "machines": []
                            }),
                            "server.status" => json!({"live": 1, "finished": 0}),
                            _ => json!({"unexpected_method": method}),
                        };
                        writeln!(
                            stream,
                            "{}",
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        )
                        .unwrap();
                        let _ = stream.flush();
                    }
                }
            });
        }

        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let previous_broker = env::var_os("HERDR_MCP_TCC_BROKER");
        let previous_write_roots = env::var_os("HERDR_MCP_WRITE_ROOTS");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
            env::remove_var("HERDR_MCP_TCC_BROKER");
            env::set_var(
                "HERDR_MCP_WRITE_ROOTS",
                format!("{},{}", dir_x.display(), dir_y.display()),
            );
        }

        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        state.prompt.set_core_socket_for_test(core_socket.clone());

        let before_spawn_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let spawn_args = json!({
            "spawn": {"kind": "core:reviewer", "cwd": dir_x},
            "text": "audit dir X",
            "idempotency_key": "k-c1-receipt-lost-x",
        });
        let lost = crate::prompt::run(&state.client, &state.prompt, &spawn_args);
        assert_eq!(lost["ok"], false, "{lost}");
        assert_eq!(lost["delivery_state"], "unknown", "{lost}");
        assert_eq!(lost["delivery_uncertain"], true, "{lost}");
        assert!(lost["submitted"].is_null(), "{lost}");
        assert_eq!(lost["task"]["lifecycle"], "delivery_uncertain", "{lost}");
        assert!(
            lost["task"].get("managed_core_terminal").is_none(),
            "{lost}"
        );
        // Delivery semantics after `terminal.run` stay unchanged: same-key replay does not re-send.
        let replay = crate::prompt::run(&state.client, &state.prompt, &spawn_args);
        assert_eq!(replay["delivery_state"], "unknown", "{replay}");
        assert_eq!(run_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A pre-spawn `not_delivered` failure in dir Y must NOT create a SpawnGap.
        let not_delivered = crate::prompt::run(
            &state.client,
            &state.prompt,
            &json!({
                "spawn": {"kind": "core:nonexistent", "cwd": dir_y},
                "text": "never sent",
                "idempotency_key": "k-c1-not-delivered-y",
            }),
        );
        assert_eq!(not_delivered["ok"], false, "{not_delivered}");
        assert_eq!(
            not_delivered["delivery_state"], "not_delivered",
            "{not_delivered}"
        );

        let prompt_for_snapshot = state.prompt.clone();
        let app = candidate_router(state);
        let pid = std::process::id();
        let after_spawn_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 1_000;
        let older_ms = before_spawn_ms.saturating_sub(10_000);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut new_in_x = live_core_terminal("t-new-x", &dir_x, pid);
            new_in_x["created_ms"] = json!(after_spawn_ms);
            let mut new_in_y = live_core_terminal("t-new-y", &dir_y, pid);
            new_in_y["created_ms"] = json!(after_spawn_ms);
            *terminals.lock().unwrap() = vec![new_in_x.clone(), new_in_y.clone()];

            // Public entry: new terminal in dir X is excluded by the persisted SpawnGap.
            let denied_x = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_x.to_string_lossy()}),
            )
            .await;
            assert_eq!(denied_x["ok"], false, "{denied_x}");
            assert_eq!(denied_x["reason"], "outside_managed_roots", "{denied_x}");

            // Public entry: terminal in other dir Y still contributes.
            let allowed_y = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_y.to_string_lossy()}),
            )
            .await;
            assert_eq!(allowed_y["ok"], true, "{allowed_y}");
            assert_eq!(allowed_y["content"], "yyy\n", "{allowed_y}");

            // Add an older terminal in dir X (created_ms < reservation time): X is now readable.
            let mut old_in_x = live_core_terminal("t-old-x", &dir_x, pid);
            old_in_x["created_ms"] = json!(older_ms);
            *terminals.lock().unwrap() = vec![new_in_x, old_in_x, new_in_y];

            let allowed_x = call_public_tool(
                &app,
                "herdr_fs_read",
                json!({"path": file_x.to_string_lossy()}),
            )
            .await;
            assert_eq!(allowed_x["ok"], true, "{allowed_x}");
            assert_eq!(allowed_x["content"], "xxx\n", "{allowed_x}");
        });

        // Verify `fs_snapshot` directly excludes `t-new-x` while keeping `t-old-x` and `t-new-y`.
        let core_client = crate::runtime_adapter::HerdrCoreClient::new(&core_socket);
        let snapshot =
            crate::core_topology::fs_snapshot(&core_client, &prompt_for_snapshot).unwrap();
        let pane_ids = snapshot["panes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|pane| pane["pane_id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(pane_ids, vec!["core:t-old-x", "core:t-new-y"], "{snapshot}");

        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
            match previous_broker {
                Some(value) => env::set_var("HERDR_MCP_TCC_BROKER", value),
                None => env::remove_var("HERDR_MCP_TCC_BROKER"),
            }
            match previous_write_roots {
                Some(value) => env::set_var("HERDR_MCP_WRITE_ROOTS", value),
                None => env::remove_var("HERDR_MCP_WRITE_ROOTS"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// Core write/edit/patch and read-only git run in-process against a temp
    /// Git root proven by `terminal.list`. Preserves overwrite/dirty/busy/unique
    /// edit/idempotency gates; `hc` never receives `file.write`/`file.edit`.
    #[cfg(unix)]
    #[test]
    fn core_fs_write_edit_patch_and_git_run_in_process_from_terminal_topology() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-fs-write-git");
        let project = root.join("project");
        let outside_dir = root.join("outside");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Herdr Test"],
            vec!["config", "user.email", "herdr@example.invalid"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&project)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let tracked = project.join("tracked.txt");
        std::fs::write(&tracked, "line-one\nline-two\n").unwrap();
        for args in [
            vec!["add", "tracked.txt"],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&project)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-c2-main-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let pid = std::process::id();
        let terminals = std::sync::Arc::new(std::sync::Mutex::new(vec![live_core_terminal(
            "t-live", &project, pid,
        )]));
        let recorded = spawn_mutable_terminal_fixture(&core_socket, terminals.clone());
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let previous_broker = env::var_os("HERDR_MCP_TCC_BROKER");
        let previous_write_roots = env::var_os("HERDR_MCP_WRITE_ROOTS");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
            env::remove_var("HERDR_MCP_TCC_BROKER");
            env::remove_var("HERDR_MCP_WRITE_ROOTS");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({
                "workspaces": [{"workspace_id": "w_tui", "cwd": outside_dir.to_string_lossy()}],
                "panes": [{"pane_id": "p_tui", "workspace_id": "w_tui", "cwd": outside_dir.to_string_lossy()}],
                "agents": [],
                "tabs": []
            }),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let created = project.join("created.txt");
            // 1. Write new file with client_request_id, then replay same key.
            let write_args = json!({
                "path": created.to_string_lossy(),
                "content": "hello\n",
                "client_request_id": "c2-write-1",
            });
            let written = call_public_tool(&app, "herdr_fs_write", write_args.clone()).await;
            assert_eq!(written["ok"], true, "{written}");
            assert_eq!(written["created"], true, "{written}");
            assert_eq!(std::fs::read_to_string(&created).unwrap(), "hello\n");
            let replayed = call_public_tool(&app, "herdr_fs_write", write_args).await;
            assert_eq!(replayed["ok"], true, "{replayed}");
            assert_eq!(replayed["deduplicated"], true, "{replayed}");

            // Overwrite confirmation gate preserved.
            let need_overwrite = call_public_tool(
                &app,
                "herdr_fs_write",
                json!({"path": created.to_string_lossy(), "content": "v2\n"}),
            )
            .await;
            assert_eq!(
                need_overwrite["reason"], "overwrite_confirmation_required",
                "{need_overwrite}"
            );

            // 2. Edit tracked file (unique match); then dirty confirmation required.
            let edited = call_public_tool(
                &app,
                "herdr_fs_edit",
                json!({
                    "path": tracked.to_string_lossy(),
                    "old_string": "line-one",
                    "new_string": "line-1",
                }),
            )
            .await;
            assert_eq!(edited["ok"], true, "{edited}");
            assert_eq!(
                std::fs::read_to_string(&tracked).unwrap(),
                "line-1\nline-two\n"
            );

            let need_dirty = call_public_tool(
                &app,
                "herdr_fs_edit",
                json!({
                    "path": tracked.to_string_lossy(),
                    "old_string": "line-two",
                    "new_string": "line-2",
                }),
            )
            .await;
            assert_eq!(
                need_dirty["reason"], "file_dirty_confirmation_required",
                "{need_dirty}"
            );

            // 3. Patch updates tracked file (with confirm_dirty) and adds a new file.
            let patched = call_public_tool(
                &app,
                "herdr_fs_patch",
                json!({
                    "root": project.to_string_lossy(),
                    "confirm_dirty": true,
                    "patch": concat!(
                        "*** Begin Patch\n",
                        "*** Update File: tracked.txt\n",
                        "@@\n",
                        " line-1\n",
                        "-line-two\n",
                        "+line-2\n",
                        "*** Add File: patched.txt\n",
                        "+from-patch\n",
                        "*** End Patch",
                    ),
                }),
            )
            .await;
            assert_eq!(patched["ok"], true, "{patched}");
            assert_eq!(
                std::fs::read_to_string(&tracked).unwrap(),
                "line-1\nline-2\n"
            );
            assert_eq!(
                std::fs::read_to_string(project.join("patched.txt")).unwrap(),
                "from-patch\n"
            );

            // Real `git diff` confirms exact working-tree content.
            let git_diff_out = std::process::Command::new("git")
                .args(["diff", "--", "tracked.txt"])
                .current_dir(&project)
                .output()
                .unwrap();
            assert!(git_diff_out.status.success());
            let git_diff_text = String::from_utf8_lossy(&git_diff_out.stdout);
            assert!(
                git_diff_text.contains("-line-one\n-line-two\n+line-1\n+line-2"),
                "{git_diff_text}"
            );

            // 4. Read-only `herdr_git` actions succeed; mutating action refused.
            for action in ["status", "diff", "log", "identity"] {
                let res = call_public_tool(
                    &app,
                    "herdr_git",
                    json!({"root": project.to_string_lossy(), "action": action}),
                )
                .await;
                assert_eq!(res["ok"], true, "herdr_git {action}: {res}");
                if action == "diff" {
                    assert!(
                        res["output"].as_str().unwrap_or("").contains("+line-2"),
                        "{res}"
                    );
                }
            }
            let disallowed_git = call_public_tool(
                &app,
                "herdr_git",
                json!({"root": project.to_string_lossy(), "action": "commit"}),
            )
            .await;
            assert_eq!(disallowed_git["ok"], false, "{disallowed_git}");
            assert_eq!(disallowed_git["code"], "invalid_params", "{disallowed_git}");

            // 5. Busy-agent check: a working Core agent on the same root blocks
            //    mutations until `confirm_busy: true`.
            {
                let mut busy = live_core_terminal("t-live", &project, pid);
                busy["reported"] = json!(true);
                busy["status"] = json!({"state": "working", "app": "claude"});
                *terminals.lock().unwrap() = vec![busy];
            }
            let busy_refused = call_public_tool(
                &app,
                "herdr_fs_write",
                json!({"path": project.join("busy.txt").to_string_lossy(), "content": "x\n"}),
            )
            .await;
            assert_eq!(busy_refused["reason"], "agent_working", "{busy_refused}");
            assert!(!project.join("busy.txt").exists());
            let busy_confirmed = call_public_tool(
                &app,
                "herdr_fs_write",
                json!({
                    "path": project.join("busy.txt").to_string_lossy(),
                    "content": "x\n",
                    "confirm_busy": true,
                }),
            )
            .await;
            assert_eq!(busy_confirmed["ok"], true, "{busy_confirmed}");
            assert_eq!(
                busy_confirmed["warnings"]["working"][0]["pane"], "core:t-live",
                "{busy_confirmed}"
            );

            let methods = recorded.lock().unwrap().clone();
            assert!(
                !methods.is_empty() && methods.iter().all(|method| method == "terminal.list"),
                "Core fs/git tools must only call terminal.list, never file.*: {methods:?}"
            );
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
            match previous_broker {
                Some(value) => env::set_var("HERDR_MCP_TCC_BROKER", value),
                None => env::remove_var("HERDR_MCP_TCC_BROKER"),
            }
            match previous_write_roots {
                Some(value) => env::set_var("HERDR_MCP_WRITE_ROOTS", value),
                None => env::remove_var("HERDR_MCP_WRITE_ROOTS"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// Core file mutations enforce root write leases, readonly mode, secret
    /// subtree denial, symlink confinement, broker unavailability, and
    /// committed-but-response-lost `unknown` delivery with zero replay.
    #[cfg(unix)]
    #[test]
    fn core_fs_mutations_enforce_lease_readonly_secret_symlink_and_unknown_delivery() {
        use crate::state_store::mutation_leases::{
            MutationLeaseAcquireInput, MutationLeaseAcquireOutcome, MutationLeaseReleaseInput,
        };
        use std::os::unix::fs::{PermissionsExt, symlink};

        let _guard = crate::test_env::lock();
        let root = test_root("core-fs-mut-guards");
        let project = root.join("project");
        let outside_dir = root.join("outside");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Herdr Test"],
            vec!["config", "user.email", "herdr@example.invalid"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&project)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let target = project.join("a.txt");
        let member = project.join("b.txt");
        let secret = project.join(".env");
        let outside_target = outside_dir.join("escape.txt");
        let symlink_escape = project.join("link.txt");
        std::fs::write(&target, "alpha\n").unwrap();
        std::fs::write(&member, "beta\n").unwrap();
        std::fs::write(&secret, "SECRET=1\n").unwrap();
        std::fs::write(&outside_target, "untouched\n").unwrap();
        symlink(&outside_target, &symlink_escape).unwrap();
        for args in [
            vec!["add", "a.txt", "b.txt"],
            vec!["commit", "-q", "-m", "baseline"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&project)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-c2-guard-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let pid = std::process::id();
        let terminals = std::sync::Arc::new(std::sync::Mutex::new(vec![live_core_terminal(
            "t-live", &project, pid,
        )]));
        let recorded = spawn_mutable_terminal_fixture(&core_socket, terminals);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {
                    "backend": "herdr-core",
                    "herdr_core_socket": core_socket.to_string_lossy(),
                }
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        let previous_broker = env::var_os("HERDR_MCP_TCC_BROKER");
        let previous_write_roots = env::var_os("HERDR_MCP_WRITE_ROOTS");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
            env::remove_var("HERDR_MCP_TCC_BROKER");
            env::remove_var("HERDR_MCP_WRITE_ROOTS");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // 1. Another holder owns the root write lease -> all three mutations refused.
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            let (lease, lease_token) = match store
                .lock()
                .unwrap()
                .acquire_mutation_lease(MutationLeaseAcquireInput {
                    project_root: &project.to_string_lossy(),
                    lane_key: Some("*"),
                    holder_id: "other-writer",
                    intent: None,
                    lease_token: None,
                    ttl_seconds: Some(600),
                    workspace_id: None,
                    pane_id: None,
                    branch: None,
                    now_ms,
                })
                .unwrap()
            {
                MutationLeaseAcquireOutcome::Acquired {
                    lease, lease_token, ..
                } => (lease, lease_token),
                MutationLeaseAcquireOutcome::Conflict { reason, .. } => {
                    panic!("unexpected lease conflict: {reason}")
                }
            };
            let patch_body = concat!(
                "*** Begin Patch\n",
                "*** Update File: a.txt\n",
                "@@\n",
                "-alpha\n",
                "+ALPHA\n",
                "*** Update File: b.txt\n",
                "@@\n",
                "-beta\n",
                "+BETA\n",
                "*** End Patch",
            );
            for (tool, args) in [
                (
                    "herdr_fs_write",
                    json!({"path": target.to_string_lossy(), "content": "x\n", "overwrite": true}),
                ),
                (
                    "herdr_fs_edit",
                    json!({"path": target.to_string_lossy(), "old_string": "alpha", "new_string": "ALPHA"}),
                ),
                (
                    "herdr_fs_patch",
                    json!({"root": project.to_string_lossy(), "patch": patch_body}),
                ),
            ] {
                let refused = call_public_tool(&app, tool, args).await;
                assert_eq!(refused["code"], "single_writer_lease_conflict", "{tool}: {refused}");
                assert_eq!(refused["delivery_state"], "not_delivered", "{tool}: {refused}");
            }
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");
            assert_eq!(std::fs::read_to_string(&member).unwrap(), "beta\n");
            assert!(
                recorded.lock().unwrap().is_empty(),
                "lease conflict must refuse before terminal.list"
            );

            // Read-only herdr_git stays allowed even while write lease is held.
            let status_under_lease = call_public_tool(
                &app,
                "herdr_git",
                json!({"root": project.to_string_lossy(), "action": "status"}),
            )
            .await;
            assert_eq!(status_under_lease["ok"], true, "{status_under_lease}");

            store
                .lock()
                .unwrap()
                .release_mutation_lease(MutationLeaseReleaseInput {
                    project_root: &lease.project_root,
                    lane_key: Some(&lease.lane_key),
                    holder_id: &lease.holder_id,
                    lease_epoch: lease.lease_epoch,
                    lease_token: Some(&lease_token),
                    now_ms: now_ms + 1,
                })
                .unwrap();

            // 2. Readonly mode refuses all three mutations without touching disk.
            let _ro = crate::test_env::readonly(true);
            for (tool, args) in [
                (
                    "herdr_fs_write",
                    json!({"path": target.to_string_lossy(), "content": "x\n", "overwrite": true}),
                ),
                (
                    "herdr_fs_edit",
                    json!({"path": target.to_string_lossy(), "old_string": "alpha", "new_string": "ALPHA"}),
                ),
                (
                    "herdr_fs_patch",
                    json!({"root": project.to_string_lossy(), "patch": patch_body}),
                ),
            ] {
                let refused = call_public_tool(&app, tool, args).await;
                assert_eq!(refused["reason"], "readonly_mode", "{tool}: {refused}");
            }
            drop(_ro);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");
            assert_eq!(std::fs::read_to_string(&member).unwrap(), "beta\n");

            // 3. Secret path and symlink escape refused without modifying target.
            let secret_refused = call_public_tool(
                &app,
                "herdr_fs_write",
                json!({"path": secret.to_string_lossy(), "content": "LEAK=2\n", "overwrite": true}),
            )
            .await;
            assert_eq!(secret_refused["reason"], "secret_path_denied", "{secret_refused}");
            assert_eq!(std::fs::read_to_string(&secret).unwrap(), "SECRET=1\n");

            let symlink_refused = call_public_tool(
                &app,
                "herdr_fs_edit",
                json!({"path": symlink_escape.to_string_lossy(), "old_string": "untouched", "new_string": "pwned"}),
            )
            .await;
            assert_eq!(symlink_refused["ok"], false, "{symlink_refused}");
            assert_eq!(std::fs::read_to_string(&outside_target).unwrap(), "untouched\n");

            // 4. Broker unavailable (missing binary / symlink refusal) is a
            //    pre-spawn refusal -> `not_delivered`, never `delivery_unknown`,
            //    no TUI/direct fallback, and the ledger releases the key so
            //    the same `client_request_id` retries cleanly once installed.
            unsafe { env::set_var("HERDR_MCP_TCC_BROKER", "1") };
            let missing_args = json!({
                "path": target.to_string_lossy(),
                "content": "via-missing\n",
                "overwrite": true,
                "client_request_id": "c2-missing-broker-1",
            });
            let missing_broker = call_public_tool(&app, "herdr_fs_write", missing_args.clone()).await;
            assert_eq!(missing_broker["ok"], false, "{missing_broker}");
            assert_eq!(missing_broker["code"], "broker_failed", "{missing_broker}");
            assert_eq!(
                missing_broker["delivery_state"], "not_delivered",
                "{missing_broker}"
            );
            assert_eq!(missing_broker["fallback_allowed"], false, "{missing_broker}");
            assert_ne!(
                missing_broker["safe_retry_mode"], "inspect_before_retry",
                "{missing_broker}"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");

            // Retrying with the same client_request_id while broker is still
            // missing stays `not_delivered`, never a `delivery_unknown` tombstone.
            let missing_retry = call_public_tool(&app, "herdr_fs_write", missing_args.clone()).await;
            assert_eq!(missing_retry["ok"], false, "{missing_retry}");
            assert_eq!(missing_retry["code"], "broker_failed", "{missing_retry}");
            assert_eq!(
                missing_retry["delivery_state"], "not_delivered",
                "{missing_retry}"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");

            // Pre-spawn validation refusal (symlink at broker path) also stays
            // `not_delivered` and keeps the key reusable.
            let broker_dir = config_dir.join("tcc-broker");
            std::fs::create_dir_all(&broker_dir).unwrap();
            let broker_bin = broker_dir.join("herdr-mcp-broker");
            let decoy_broker = root.join("decoy-broker");
            std::fs::write(&decoy_broker, "#!/bin/sh\nexit 0\n").unwrap();
            std::os::unix::fs::symlink(&decoy_broker, &broker_bin).unwrap();
            let symlink_broker = call_public_tool(&app, "herdr_fs_write", missing_args.clone()).await;
            assert_eq!(symlink_broker["ok"], false, "{symlink_broker}");
            assert_eq!(symlink_broker["code"], "broker_failed", "{symlink_broker}");
            assert_eq!(
                symlink_broker["delivery_state"], "not_delivered",
                "{symlink_broker}"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "alpha\n");
            std::fs::remove_file(&broker_bin).unwrap();

            // Once a working broker binary is present, retrying the exact same
            // `client_request_id` executes normally and settles as complete.
            let canonical_project = std::fs::canonicalize(&project).unwrap();
            let ok_runs = root.join("broker-ok-runs.log");
            std::fs::write(
                &broker_bin,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"__tcc-broker-stream\" ]; then exit 2; fi\ncat >/dev/null\nprintf 'ok\\n' >> '{}'\nprintf 'via-missing\\n' > '{}'\nprintf '{{\"ok\":true,\"path\":\"{}\",\"root\":\"{}\",\"repo_identity\":\"{}\",\"bytes\":12}}\\n'\n",
                    ok_runs.display(),
                    target.display(),
                    target.display(),
                    project.display(),
                    canonical_project.display(),
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&broker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&broker_bin, perms).unwrap();

            let retried_ok = call_public_tool(&app, "herdr_fs_write", missing_args.clone()).await;
            assert_eq!(retried_ok["ok"], true, "{retried_ok}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "via-missing\n");
            let replayed_ok = call_public_tool(&app, "herdr_fs_write", missing_args).await;
            assert_eq!(replayed_ok["ok"], true, "{replayed_ok}");
            assert_eq!(replayed_ok["deduplicated"], true, "{replayed_ok}");
            assert_eq!(
                std::fs::read_to_string(&ok_runs).unwrap().lines().count(),
                1,
                "post-recovery replay must deduplicate without running broker twice"
            );
            std::fs::remove_file(&broker_bin).unwrap();

            // 5. Simulated committed-but-response-lost via broker: writes disk,
            //    increments counter, then exits non-zero without replying ->
            //    unknown delivery and zero replay on same client_request_id.
            let counter_file = root.join("broker-runs.log");
            let committed_file = project.join("committed-lost.txt");
            std::fs::write(
                &broker_bin,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"__tcc-broker-stream\" ]; then exit 2; fi\ncat >/dev/null\nprintf 'run\\n' >> '{}'\nprintf 'committed\\n' > '{}'\nexit 1\n",
                    counter_file.display(),
                    committed_file.display(),
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&broker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&broker_bin, perms).unwrap();

            let lost_args = json!({
                "path": committed_file.to_string_lossy(),
                "content": "committed\n",
                "client_request_id": "c2-lost-reply-1",
            });
            let first = call_public_tool(&app, "herdr_fs_write", lost_args.clone()).await;
            assert_eq!(first["ok"], false, "{first}");
            assert_eq!(first["code"], "broker_failed", "{first}");
            assert_eq!(first["delivery_state"], "delivery_unknown", "{first}");
            assert_eq!(first["retryable"], false, "{first}");
            assert_eq!(first["fallback_allowed"], false, "{first}");
            assert_eq!(first["safe_retry_mode"], "inspect_before_retry", "{first}");
            assert_eq!(
                std::fs::read_to_string(&committed_file).unwrap(),
                "committed\n"
            );

            let second = call_public_tool(&app, "herdr_fs_write", lost_args).await;
            assert_eq!(second["ok"], false, "{second}");
            assert_eq!(second["code"], "delivery_unknown", "{second}");
            assert_eq!(second["delivery_state"], "delivery_unknown", "{second}");
            assert_eq!(second["state"], "unknown", "{second}");
            assert_eq!(second["retryable"], false, "{second}");
            assert_eq!(second["retry_safe"], false, "{second}");
            assert_eq!(second["safe_retry_mode"], "inspect_before_retry", "{second}");
            let runs = std::fs::read_to_string(&counter_file)
                .unwrap()
                .lines()
                .count();
            assert_eq!(runs, 1, "unknown delivery must never replay");

            // 6. Child started then killed by SIGKILL -> still `delivery_unknown`,
            //    no replay on same `client_request_id`.
            std::fs::remove_file(&broker_bin).unwrap();
            let killed_counter = root.join("broker-killed-runs.log");
            let killed_file = project.join("killed-midflight.txt");
            std::fs::write(
                &broker_bin,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"__tcc-broker-stream\" ]; then exit 2; fi\ncat >/dev/null\nprintf 'run\\n' >> '{}'\nkill -9 $$\n",
                    killed_counter.display(),
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&broker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&broker_bin, perms).unwrap();

            let killed_args = json!({
                "path": killed_file.to_string_lossy(),
                "content": "killed\n",
                "client_request_id": "c2-killed-child-1",
            });
            let killed_first = call_public_tool(&app, "herdr_fs_write", killed_args.clone()).await;
            assert_eq!(killed_first["ok"], false, "{killed_first}");
            assert_eq!(killed_first["code"], "broker_failed", "{killed_first}");
            assert_eq!(
                killed_first["delivery_state"], "delivery_unknown",
                "{killed_first}"
            );
            assert_eq!(
                killed_first["safe_retry_mode"], "inspect_before_retry",
                "{killed_first}"
            );
            let killed_second = call_public_tool(&app, "herdr_fs_write", killed_args).await;
            assert_eq!(killed_second["code"], "delivery_unknown", "{killed_second}");
            assert_eq!(killed_second["state"], "unknown", "{killed_second}");
            assert_eq!(killed_second["retry_safe"], false, "{killed_second}");
            assert_eq!(
                std::fs::read_to_string(&killed_counter)
                    .unwrap()
                    .lines()
                    .count(),
                1,
                "killed child must stay unknown with zero replay"
            );
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
            match previous_broker {
                Some(value) => env::set_var("HERDR_MCP_TCC_BROKER", value),
                None => env::remove_var("HERDR_MCP_TCC_BROKER"),
            }
            match previous_write_roots {
                Some(value) => env::set_var("HERDR_MCP_WRITE_ROOTS", value),
                None => env::remove_var("HERDR_MCP_WRITE_ROOTS"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    /// #768 Phase 2 slice 1: a caller-held root mutation lease never changes a
    /// `herdr-core` refusal. The refusal comes from the existing admission order
    /// (backend fence → policy → socket/target → capability) and the route
    /// table, so neither the lease nor `hello.methods` can widen it. Since C3
    /// made exec servable, the same lease must also not *narrow* a servable
    /// route: it may reach Core for root topology only.
    #[cfg(unix)]
    #[test]
    fn herdr_core_mutation_routes_ignore_a_held_root_lease() {
        use crate::state_store::mutation_leases::MutationLeaseAcquireInput;

        let _guard = crate::test_env::lock();
        let root = test_root("herdr-core-lease-bypass");
        let project = root.join("project");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let core_socket = std::path::PathBuf::from(format!(
            "/tmp/herdr-lease-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let recorded = spawn_recording_core_fixture(&core_socket, None);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("tcp"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let store = state.state_store.clone();
        let app = candidate_router(state);
        // Hold a real root mutation lease (`lane_key = "*"`) on the project.
        {
            let mut store = store.lock().unwrap();
            store
                .acquire_mutation_lease(MutationLeaseAcquireInput {
                    project_root: &project.to_string_lossy(),
                    lane_key: Some("*"),
                    holder_id: "caller-holder",
                    intent: None,
                    lease_token: None,
                    ttl_seconds: Some(600),
                    workspace_id: None,
                    pane_id: None,
                    branch: None,
                    now_ms: 1_000,
                })
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // The existing admission order (backend fence → policy →
            // socket/target → capability) still supplies the refusal for a
            // route C3 left gated; a lease that can no longer block must not
            // rewrite it. C3 made `herdr_exec` servable, so that fence is now
            // Core's `doc.get` layout document.
            let exec = call_public_tool(
                &app,
                "herdr_exec",
                json!({"root": project.to_string_lossy(), "command": "true", "steps": []}),
            )
            .await;
            assert_eq!(exec["ok"], false, "herdr_exec: {exec}");
            assert_eq!(exec["fallback_allowed"], false, "herdr_exec: {exec}");
            assert_eq!(exec["delivery_state"], "not_delivered", "herdr_exec: {exec}");
            assert_eq!(exec["required_capability"], "doc_get", "herdr_exec: {exec}");
            // `herdr_exec_start` is servable now as well: the expired lease
            // neither refuses it nor authorizes it, so it asks Core for root
            // topology and is refused because no managed root is proven.
            let start = call_public_tool(
                &app,
                "herdr_exec_start",
                json!({"root": project.to_string_lossy(), "command": "true"}),
            )
            .await;
            assert_eq!(start["ok"], false, "herdr_exec_start: {start}");
            assert_eq!(start["reason"], "outside_managed_roots", "herdr_exec_start: {start}");
            for method in ["file.write", "file.edit", "machine.exec"] {
                let result = call_public_tool(
                    &app,
                    "herdr_call",
                    json!({"method": method, "params": {"path": project.join("a.txt").to_string_lossy()}}),
                )
                .await;
                assert_eq!(
                    result["code"], "herdr_core_method_prohibited",
                    "{method}: {result}"
                );
                assert_eq!(result["fallback_allowed"], false, "{method}: {result}");
            }
        });
        assert_eq!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .map(|(method, _)| method.clone())
                .collect::<Vec<_>>(),
            vec!["terminal.list".to_owned()],
            "an expired lease must neither block nor authorize: Core is only asked for root topology"
        );
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_file(&core_socket).ok();
        std::fs::remove_dir_all(root).ok();
    }

    // A real OS child serves the Core protocol; separate launches have
    // distinct kernel peer PIDs even when the socket path is reused.
    #[cfg(unix)]
    #[test]
    #[ignore = "child Core protocol server started by public_core_restart_rejects_stale_target"]
    fn core_restart_protocol_child() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let socket = std::env::var("HERDR_TEST_RESTART_SOCKET").unwrap();
        let log = std::env::var("HERDR_TEST_RESTART_LOG").unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                // Record even a partial frame. The stale-target refusal must
                // close the connected socket without transmitting any byte.
                if reader.fill_buf().unwrap().is_empty() {
                    break;
                }
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap()
                    .write_all(b"received_bytes\n")
                    .unwrap();
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap();
                // Record all incoming RPCs, including admission hello. A stale
                // target must not deliver any request byte to the new listener.
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap()
                    .write_all(format!("{method}\n").as_bytes())
                    .unwrap();
                // A self-reported `core.id` keeps the post-hello identity
                // component of `target_ref` observable, so the same-PID /
                // different-`core.id` boundary is assertable (#946).
                let mut result = core_fixture_result_at(method, &request["params"], None);
                if method == "hello" {
                    result["core"] = json!({"id": "fixture-core-a", "name": "fixture"});
                }
                let envelope = json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": result
                });
                if writeln!(stream, "{envelope}").is_err() {
                    break;
                }
            }
        }
    }

    /// Rewrite one `:`-separated segment of an advisory `target_ref`
    /// (`unix:<pid>:<dev>:<ino>:<core_id>`).
    #[cfg(unix)]
    fn hc_target_segment_replaced(target: &str, index: usize, replacement: &str) -> String {
        let mut parts: Vec<String> = target.split(':').map(str::to_owned).collect();
        parts[index] = replacement.to_owned();
        parts.join(":")
    }

    /// Bump one numeric `target_ref` segment so a forged target keeps the real
    /// peer PID while changing the listener fingerprint.
    #[cfg(unix)]
    fn hc_target_segment_bumped(target: &str, index: usize) -> String {
        let value: u64 = target.split(':').nth(index).unwrap().parse().unwrap();
        hc_target_segment_replaced(target, index, &(value + 1).to_string())
    }

    /// A real OS child serving the Core protocol, used by the public-entrypoint
    /// conditional-target regressions. Each launch has its own kernel peer PID.
    #[cfg(unix)]
    struct CoreProcess {
        child: std::process::Child,
        socket: PathBuf,
    }

    #[cfg(unix)]
    impl Drop for CoreProcess {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    #[cfg(unix)]
    fn start_core_child(socket: &std::path::Path, log: &std::path::Path) -> CoreProcess {
        use std::process::{Command, Stdio};

        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp_http::tests::core_restart_protocol_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HERDR_TEST_RESTART_SOCKET", socket)
            .env("HERDR_TEST_RESTART_LOG", log)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = CoreProcess {
            child,
            socket: socket.to_owned(),
        };
        for _ in 0..200 {
            if socket.exists() {
                return server;
            }
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "Core child exited early"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("Core child failed to bind a socket");
    }

    #[cfg(unix)]
    struct ScratchGuard {
        root: PathBuf,
        previous_config_dir: Option<std::ffi::OsString>,
        previous_backend: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl ScratchGuard {
        fn new(root: PathBuf) -> Self {
            Self {
                root,
                previous_config_dir: env::var_os("HERDR_MCP_CONFIG_DIR"),
                previous_backend: env::var_os("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
    }

    #[cfg(unix)]
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            unsafe {
                match self.previous_config_dir.take() {
                    Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                    None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
                }
                match self.previous_backend.take() {
                    Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                    None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn public_core_restart_rejects_stale_target() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-restart");
        let _scratch = ScratchGuard::new(root.clone());
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        // Keep the macOS Unix socket path under the platform length limit.
        let socket = std::path::PathBuf::from(format!(
            "/tmp/hc-restart-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": socket}
            })
            .to_string(),
        )
        .unwrap();
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }

        let mut state = test_state_with_snapshot(
            &root.join("http"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let first_log = root.join("first-status.log");
        let first = start_core_child(&socket, &first_log);
        let first_pid = first.child.id();
        let old_target = runtime.block_on(async {
            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            assert_eq!(methods["ok"], true, "{methods}");
            let target = methods["herdr_core"]["target_ref"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(target.starts_with(&format!("unix:{}:", first.child.id())));
            let status = call_public_tool(
                &app,
                "herdr_call",
                json!({
                    "method": "server.status", "params": {"expected_core_target": target}
                }),
            )
            .await;
            assert_eq!(status["ok"], true, "{status}");
            target
        });
        assert!(
            std::fs::read_to_string(&first_log)
                .unwrap()
                .lines()
                .any(|method| method == "server.status")
        );
        drop(first);

        // Malformed target references are invalid params even with no socket
        // to connect to. Admission must reject them before attempting connect.
        runtime.block_on(async {
            for malformed in [
                "unix:not-a-pid:1:2:",
                "unix:42:not-a-device:2:",
                "unix:42:1:not-an-inode:",
            ] {
                let invalid = call_public_tool(
                    &app,
                    "herdr_call",
                    json!({
                        "method": "server.status",
                        "params": {"expected_core_target": malformed}
                    }),
                )
                .await;
                assert_eq!(invalid["code"], "invalid_params", "{malformed}: {invalid}");
                assert_eq!(invalid["delivery_state"], "not_delivered");
                assert_eq!(invalid["fallback_allowed"], false);
            }
        });

        let second_log = root.join("second-status.log");
        let second = start_core_child(&socket, &second_log);
        assert_ne!(
            second.child.id(),
            first_pid,
            "the Core must be a new process"
        );
        runtime.block_on(async {
            for invalid_target in [json!(""), json!(123)] {
                let invalid = call_public_tool(
                    &app,
                    "herdr_call",
                    json!({
                        "method": "server.status",
                        "params": {"expected_core_target": invalid_target}
                    }),
                )
                .await;
                assert_eq!(invalid["code"], "invalid_params", "{invalid}");
                assert_eq!(invalid["delivery_state"], "not_delivered");
                assert_eq!(invalid["fallback_allowed"], false);
                assert!(
                    !second_log.exists(),
                    "invalid conditional target must not transmit any bytes"
                );
            }
            let rejected = call_public_tool(
                &app,
                "herdr_call",
                json!({
                    "method": "server.status", "params": {"expected_core_target": old_target}
                }),
            )
            .await;
            assert_eq!(rejected["code"], "herdr_core_target_changed", "{rejected}");
            assert_eq!(rejected["delivery_state"], "not_delivered");
            assert_eq!(rejected["fallback_allowed"], false);
            assert_eq!(rejected["retryable"], false);
            assert!(
                !second_log.exists(),
                "stale target must not reach server.status"
            );

            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            let new_target = methods["herdr_core"]["target_ref"].as_str().unwrap();
            assert!(new_target.starts_with(&format!("unix:{}:", second.child.id())));
            assert_ne!(new_target, old_target);
            let accepted = call_public_tool(
                &app,
                "herdr_call",
                json!({
                    "method": "server.status", "params": {"expected_core_target": new_target}
                }),
            )
            .await;
            assert_eq!(accepted["ok"], true, "{accepted}");

            // Same peer PID, same socket path, different listener node
            // dev/ino: every pre-hello comparable fingerprint component must
            // refuse the request with zero request bytes delivered (#946).
            let accepted_bytes = std::fs::read_to_string(&second_log).unwrap();
            for (segment, forged) in [
                (2, hc_target_segment_bumped(new_target, 2)),
                (3, hc_target_segment_bumped(new_target, 3)),
            ] {
                let rejected = call_public_tool(
                    &app,
                    "herdr_call",
                    json!({
                        "method": "server.status", "params": {"expected_core_target": forged}
                    }),
                )
                .await;
                assert_eq!(
                    rejected["code"], "herdr_core_target_changed",
                    "segment {segment}: {rejected}"
                );
                assert_eq!(rejected["delivery_state"], "not_delivered", "segment {segment}");
                assert_eq!(rejected["fallback_allowed"], false, "segment {segment}");
                assert_eq!(
                    std::fs::read_to_string(&second_log).unwrap(),
                    accepted_bytes,
                    "a same-PID target_ref with a different listener dev/ino must be refused before any byte (segment {segment}): {forged}"
                );
            }

            // The self-reported `core.id` is observable only from the hello
            // reply, so a same-PID / same-node / different-`core.id` request is
            // refused *after* hello and before any `server.status` read. This is
            // the documented post-hello boundary, not a pre-hello guarantee.
            let core_mismatch = hc_target_segment_replaced(new_target, 4, "fixture-core-b");
            let refused = call_public_tool(
                &app,
                "herdr_call",
                json!({
                    "method": "server.status", "params": {"expected_core_target": core_mismatch}
                }),
            )
            .await;
            assert_eq!(refused["code"], "herdr_core_target_changed", "{refused}");
            assert_eq!(refused["delivery_state"], "not_delivered");
            assert_eq!(refused["fallback_allowed"], false);
            let after_core_mismatch = std::fs::read_to_string(&second_log).unwrap();
            let delivered = after_core_mismatch
                .strip_prefix(&accepted_bytes)
                .expect("the Core log only appends");
            let delivered: Vec<&str> = delivered.lines().collect();
            assert_eq!(
                delivered.iter().filter(|line| **line == "hello").count(),
                1,
                "core.id is only observable after hello: {delivered:?}"
            );
            assert!(
                !delivered.contains(&"server.status"),
                "a mismatched core.id must not be forwarded: {delivered:?}"
            );
        });
        let second_calls = std::fs::read_to_string(&second_log).unwrap();
        assert!(second_calls.lines().any(|method| method == "hello"));
        assert_eq!(
            second_calls
                .lines()
                .filter(|method| *method == "server.status")
                .count(),
            1
        );
        drop(second);
    }

    // #946 (droid 5cbd5704 P1): `herdr_call` accepts `params` as an object or
    // as a JSON string. Every `expected_core_target` must be extracted from both
    // shapes before any backend admission, so an unparsed field can never reach
    // the admission hello. Phase 1 runs with no listener at all, so an
    // `invalid_params` answer proves the rejection happened before `connect`;
    // phase 2 runs against a live listener and asserts zero bytes.
    #[cfg(unix)]
    #[test]
    fn public_core_conditional_target_shape_parity() {
        let _guard = crate::test_env::lock();
        let root = test_root("core-target-shape");
        let _scratch = ScratchGuard::new(root.clone());
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let socket = PathBuf::from(format!(
            "/tmp/hc-shape-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": socket}
            })
            .to_string(),
        )
        .unwrap();
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state_with_snapshot(
            &root.join("http"),
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let log = root.join("calls.log");

        // Phase 1: the socket path does not exist yet, so any accepted request
        // would answer `herdr_core_unreachable` instead of `invalid_params`.
        runtime.block_on(async {
            let illegal = "unix:not-a-pid:1:2:";
            let object_illegal =
                json!({"method": "server.status", "params": {"expected_core_target": illegal}});
            let string_illegal = json!({
                "method": "server.status",
                "params": json!({"expected_core_target": illegal}).to_string()
            });
            let object_foreign =
                json!({"method": "terminal.list", "params": {"expected_core_target": illegal}});
            let string_foreign = json!({
                "method": "terminal.list",
                "params": json!({"expected_core_target": illegal}).to_string()
            });
            for (label, arguments) in [
                ("object illegal target", object_illegal),
                ("string illegal target", string_illegal),
                ("object non-status method", object_foreign),
                ("string non-status method", string_foreign),
            ] {
                let result = call_public_tool(&app, "herdr_call", arguments).await;
                assert_eq!(result["code"], "invalid_params", "{label}: {result}");
                assert_eq!(
                    result["delivery_state"], "not_delivered",
                    "{label}: {result}"
                );
                assert_eq!(result["fallback_allowed"], false, "{label}: {result}");
            }
        });
        assert!(
            !socket.exists(),
            "no rejection may create a Core listener path"
        );

        // Phase 2: a live listener with a byte ledger. The string and object
        // forms must produce the same refusal with no delivered byte.
        let core = start_core_child(&socket, &log);
        let (target, baseline) = runtime.block_on(async {
            let methods = call_public_tool(&app, "herdr_methods", json!({})).await;
            assert_eq!(methods["ok"], true, "{methods}");
            let target = methods["herdr_core"]["target_ref"]
                .as_str()
                .unwrap()
                .to_owned();
            (target, std::fs::read_to_string(&log).unwrap())
        });
        assert!(target.starts_with(&format!("unix:{}:", core.child.id())));

        runtime.block_on(async {
            let stale_pid = hc_target_segment_bumped(&target, 1);
            let stale_dev = hc_target_segment_bumped(&target, 2);
            let stale_ino = hc_target_segment_bumped(&target, 3);
            let object = |expected: &str| {
                json!({"method": "server.status", "params": {"expected_core_target": expected}})
            };
            let string = |expected: &str| {
                json!({
                    "method": "server.status",
                    "params": json!({"expected_core_target": expected}).to_string()
                })
            };
            for (label, expected_code, arguments) in [
                ("object illegal target", "invalid_params", object("unix:not-a-pid:1:2:")),
                ("string illegal target", "invalid_params", string("unix:not-a-pid:1:2:")),
                ("object stale pid", "herdr_core_target_changed", object(&stale_pid)),
                ("string stale pid", "herdr_core_target_changed", string(&stale_pid)),
                ("object stale dev", "herdr_core_target_changed", object(&stale_dev)),
                ("string stale dev", "herdr_core_target_changed", string(&stale_dev)),
                ("object stale ino", "herdr_core_target_changed", object(&stale_ino)),
                ("string stale ino", "herdr_core_target_changed", string(&stale_ino)),
            ] {
                let result = call_public_tool(&app, "herdr_call", arguments).await;
                assert_eq!(result["code"], expected_code, "{label}: {result}");
                assert_eq!(result["delivery_state"], "not_delivered", "{label}: {result}");
                assert_eq!(result["fallback_allowed"], false, "{label}: {result}");
                assert_eq!(
                    std::fs::read_to_string(&log).unwrap(),
                    baseline,
                    "{label}: the live listener must not receive any byte"
                );
            }

            // Both shapes of the matched target still read normally, including
            // the trimmed/case-insensitive method form the forwarding layer uses.
            for (label, arguments) in [
                (
                    "object matched",
                    json!({"method": "server.status", "params": {"expected_core_target": target}}),
                ),
                (
                    "string matched",
                    json!({
                        "method": "server.status",
                        "params": json!({"expected_core_target": target}).to_string()
                    }),
                ),
                (
                    "string matched with padded method",
                    json!({
                        "method": " server.status ",
                        "params": json!({"expected_core_target": target}).to_string()
                    }),
                ),
            ] {
                let result = call_public_tool(&app, "herdr_call", arguments).await;
                assert_eq!(result["ok"], true, "{label}: {result}");
                assert_eq!(result["result"]["live"], 7, "{label}: {result}");
            }
        });
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|method| *method == "server.status")
                .count(),
            3,
            "every accepted shape forwards exactly one read: {calls}"
        );
        drop(core);
    }

    #[test]
    fn extension_consent_serializes_with_browser_mutation_gate() {
        let root = test_root("browser-consent-mutation-gate");
        let mut state = test_state(&root);
        state.trusted_extension_ipc = true;
        let profile_seed = "alpha4-consent-mutation-gate-profile";
        let registered = extension_browser_endpoint_register(
            &state,
            &json!({
                "profile_seed": profile_seed,
                "browser_family": "chrome",
                "extension_version": "0.1.90"
            }),
            10,
        )
        .unwrap();
        let endpoint_ref = registered["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let payload = json!({
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "expected_consent_revision": 0,
            "webchat_control_allowed": false,
            "tool_bridge_allowed": false,
            "tool_bridge_mutation_allowed": false
        });

        let gate_guard = state.browser_mutation_gate.read().unwrap();
        let worker_state = state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(extension_browser_endpoint_consent(
                &worker_state,
                &payload,
                11,
            ))
            .unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "trusted consent mutation must wait while browser actuation owns the gate"
        );
        drop(gate_guard);

        let result = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("consent mutation resumes after actuation gate release")
            .unwrap();
        assert_eq!(result["endpoint"]["consent"]["webchat_control"], true);
        assert_eq!(result["endpoint"]["consent_revision"], 1);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    fn rpc_request(
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(AUTHORIZATION, "Bearer test-token")
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder
            .body(match body {
                Some(body) => Body::from(body.to_string()),
                None => Body::empty(),
            })
            .unwrap()
    }

    #[tokio::test]
    async fn continuity_turn_route_is_trusted_ipc_only_and_persists_idempotently() {
        let root = test_root("continuity-turn-route");
        let payload = json!({
            "continuity_id": "hc:test",
            "conversation_id": "conv-1",
            "workspace_id": "w19",
            "project_id": "project-1",
            "title": "continuity test",
            "message_id": "msg-1",
            "role": "user",
            "text": "continue",
            "fingerprint": "fp-1",
            "observed_at": 1234
        });
        let request = || {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/continuity/turn")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };

        let tcp = candidate_router(test_state(&root.join("tcp")));
        let response = tcp.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let fleet = Request::builder()
            .method(Method::GET)
            .uri("/extension/fleet")
            .header(AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let response = tcp.oneshot(fleet).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);
        let response = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["inserted"], true);

        let response = app.clone().oneshot(request()).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["inserted"], false);
        assert_eq!(result["continuity_id"], "hc:test");
        assert_eq!(result["canonicalized"], false);

        let stale_writer = Request::builder()
            .method(Method::POST)
            .uri("/extension/continuity/turn")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "continuity_id": "hc:stale",
                    "conversation_id": "conv-1",
                    "workspace_id": "w20",
                    "project_id": "project-1",
                    "title": "stale local owner",
                    "message_id": "msg-2",
                    "role": "assistant",
                    "text": "continue on the canonical chain",
                    "observed_at": 1235
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(stale_writer).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["inserted"], true);
        assert_eq!(result["continuity_id"], "hc:test");
        assert_eq!(result["canonicalized"], true);

        let resolve = Request::builder()
            .method(Method::POST)
            .uri("/extension/continuity/resolve")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"continuity_id": "hc:test"}).to_string()))
            .unwrap();
        let response = app.clone().oneshot(resolve).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["continuity_id"], "hc:test");

        let resolve_by_conversation = Request::builder()
            .method(Method::POST)
            .uri("/extension/continuity/resolve")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"conversation_id": "conv-1"}).to_string()))
            .unwrap();
        let response = app.oneshot(resolve_by_conversation).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["continuity_id"], "hc:test");

        let resume = store
            .lock()
            .unwrap()
            .continuity_resume("hc:test", 32)
            .unwrap()
            .unwrap();
        assert_eq!(resume.turns.len(), 2);
        assert_eq!(resume.turns[0].text, "continue");
        assert_eq!(resume.turns[1].text, "continue on the canonical chain");
        assert!(
            store
                .lock()
                .unwrap()
                .continuity_resume("hc:stale", 32)
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// #1038: a continuity request waiting on a busy state store must not
    /// stall the async runtime. On a current-thread runtime, a blocking lock
    /// inside the handler would freeze every other task until it returned.
    #[tokio::test]
    async fn continuity_routes_wait_for_a_busy_store_without_stalling_the_runtime() {
        let root = test_root("continuity-busy-store");
        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);
        let post = |uri: &str, body: Value| {
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let turn = json!({
            "continuity_id": "hc:busy",
            "conversation_id": "conv-busy",
            "message_id": "msg-busy",
            "role": "user",
            "text": "continue while the store is busy",
            "observed_at": 1400
        });

        for (uri, body, expected) in [
            ("/extension/continuity/turn", turn, StatusCode::OK),
            (
                "/extension/continuity/resolve",
                json!({"conversation_id": "conv-busy"}),
                StatusCode::OK,
            ),
        ] {
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let holder_store = store.clone();
            let holder = std::thread::spawn(move || {
                let _guard = holder_store.lock().unwrap();
                held_tx.send(()).unwrap();
                // Bounded so a regression fails the assertion below instead
                // of hanging the suite.
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
            held_rx.recv().unwrap();

            let request = tokio::spawn(app.clone().oneshot(post(uri, body)));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !request.is_finished(),
                "{uri} finished while the store lock was held"
            );
            release_tx.send(()).unwrap();
            holder.join().unwrap();

            let response = request.await.unwrap().unwrap();
            assert_eq!(response.status(), expected, "{uri}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["ok"], true, "{uri}: {payload}");
            assert_eq!(payload["continuity_id"], "hc:busy", "{uri}: {payload}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn continuity_turn_accepts_journal_local_browser_identity() {
        let root = test_root("continuity-turn-browser-identity");
        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let account_ref = {
            let mut guard = store.lock().unwrap();
            let ep = guard
                .register_browser_endpoint(crate::state_store::BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "continuity-turn-browser-identity-seed",
                    browser_family: "ego",
                    extension_version: "0.1.264",
                    observed_at: 1200,
                })
                .unwrap();
            guard
                .observe_browser_provider(crate::state_store::BrowserProviderObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 1,
                    capabilities_json: r#"{"operations":["session.inspect"]}"#,
                    observed_at: 1200,
                })
                .unwrap();
            guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "journal-local-acct",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 1200,
                })
                .unwrap()
                .resource_ref
        };
        let app = candidate_router(extension_state);

        // provider/account/project from the extension continuity journal are
        // accepted (journal-local; see comment in post_extension_continuity_turn).
        let request = Request::builder()
            .method(Method::POST)
            .uri("/extension/continuity/turn")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "continuity_id": "hc:identity",
                    "conversation_id": "conv-identity",
                    "workspace_id": "w21",
                    "project_id": "project-1",
                    "title": "identity test",
                    "message_id": "msg-identity",
                    "role": "user",
                    "text": "continue with identity attached",
                    "provider": "chatgpt",
                    "account": account_ref,
                    "project": "g-p-project",
                    "observed_at": 1300
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["inserted"], true);

        let resume = store
            .lock()
            .unwrap()
            .continuity_resume("hc:identity", 32)
            .unwrap()
            .unwrap();
        assert_eq!(resume.turns.len(), 1);
        assert_eq!(resume.turns[0].text, "continue with identity attached");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn extension_continuity_turn_and_resolve_isolate_accounts_on_same_conversation() {
        let root = test_root("continuity-http-account-isolation");
        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let (sess_a, sess_b) = {
            let mut guard = store.lock().unwrap();
            let ep = guard
                .register_browser_endpoint(crate::state_store::BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "acc7-http-profile",
                    browser_family: "ego",
                    extension_version: "0.1.264",
                    observed_at: 100,
                })
                .unwrap();
            guard
                .observe_browser_provider(crate::state_store::BrowserProviderObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 1,
                    capabilities_json: r#"{"operations":["session.inspect"]}"#,
                    observed_at: 100,
                })
                .unwrap();
            let acct_a = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "http-acct-a",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let acct_b = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "http-acct-b",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let sess_a = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&acct_a.resource_ref),
                    native_identity: "http-sess-a",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let sess_b = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&acct_b.resource_ref),
                    native_identity: "http-sess-b",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            (sess_a.resource_ref, sess_b.resource_ref)
        };
        let app = candidate_router(extension_state);
        let post = |uri: &'static str, body: Value| {
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        let resp_a = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-acct-a",
                    "conversation_id": "shared-http-conv",
                    "workspace_id": "w1",
                    "session_ref": sess_a,
                    "message_id": "msg-a",
                    "role": "user",
                    "text": "turn from account A",
                    "observed_at": 1000
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp_a.status(), StatusCode::OK);
        let body_a: Value =
            serde_json::from_slice(&resp_a.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_a["continuity_id"], "hc:http-acct-a");

        // Account B on the same conversation_id gets its own chain instead of canonicalizing onto A.
        let resp_b = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-acct-b",
                    "conversation_id": "shared-http-conv",
                    "workspace_id": "w2",
                    "session_ref": sess_b,
                    "message_id": "msg-b",
                    "role": "user",
                    "text": "turn from account B",
                    "observed_at": 1001
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp_b.status(), StatusCode::OK);
        let body_b: Value =
            serde_json::from_slice(&resp_b.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_b["continuity_id"], "hc:http-acct-b");
        assert_eq!(body_b["canonicalized"], false);

        // Account B resolving A's continuity_id gets 404 continuity_not_found, while resolving
        // shared-http-conv under sess_b returns hc:http-acct-b.
        let resolve_b_forged = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "continuity_id": "hc:http-acct-a",
                    "session_ref": sess_b
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resolve_b_forged.status(), StatusCode::NOT_FOUND);

        let resolve_b_conv = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": "shared-http-conv",
                    "session_ref": sess_b
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resolve_b_conv.status(), StatusCode::OK);
        let resolved_b: Value = serde_json::from_slice(
            &resolve_b_conv
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(resolved_b["continuity_id"], "hc:http-acct-b");

        // Account A resolves its own chain cleanly.
        let resolve_a_conv = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": "shared-http-conv",
                    "session_ref": sess_a
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resolve_a_conv.status(), StatusCode::OK);
        let resolved_a: Value = serde_json::from_slice(
            &resolve_a_conv
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(resolved_a["continuity_id"], "hc:http-acct-a");

        // Account B passing Account A's continuity_id to /turn gets 409 continuity_account_mismatch.
        let forged_turn = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-acct-a",
                    "conversation_id": "shared-http-conv",
                    "workspace_id": "w2",
                    "session_ref": sess_b,
                    "message_id": "msg-b-forged",
                    "role": "assistant",
                    "text": "forged into A",
                    "observed_at": 1002
                }),
            ))
            .await
            .unwrap();
        assert_eq!(forged_turn.status(), StatusCode::CONFLICT);
        let forged_body: Value =
            serde_json::from_slice(&forged_turn.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(forged_body["error"], "continuity_account_mismatch");

        // Unknown session_ref fails closed on both turn and resolve with 409 continuity_session_unknown.
        let unknown_turn = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-unknown",
                    "conversation_id": "shared-http-conv",
                    "session_ref": "brs_nonexistent",
                    "message_id": "msg-unknown",
                    "role": "user",
                    "text": "unknown session",
                    "observed_at": 1003
                }),
            ))
            .await
            .unwrap();
        assert_eq!(unknown_turn.status(), StatusCode::CONFLICT);

        let unknown_resolve = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": "shared-http-conv",
                    "session_ref": "brs_nonexistent"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(unknown_resolve.status(), StatusCode::CONFLICT);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn extension_continuity_resolve_and_turn_reject_incomplete_scope_and_support_url_aliases()
    {
        let root = test_root("continuity-http-alias-and-incomplete-scope");
        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let proj_id = "g-p-33333333333333333333333333333333";
        let cgpt_conv = "conv-alias-http";
        let cgpt_canonical = format!("https://chatgpt.com/g/{proj_id}/c/{cgpt_conv}");
        let cgpt_vanity = format!("https://chatgpt.com/g/{proj_id}-my-slug/c/{cgpt_conv}?ref=1");
        let gem_hex = "fedcba9876543210";
        let gem_canonical = format!("https://gemini.google.com/app/{gem_hex}");
        let gem_alias = format!("https://gemini.google.com/u/1/app/{gem_hex}");

        let (sess_a, sess_b, sess_gem) = {
            let mut guard = store.lock().unwrap();
            let ep = guard
                .register_browser_endpoint(crate::state_store::BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "acc8-http-profile",
                    browser_family: "ego",
                    extension_version: "0.1.264",
                    observed_at: 100,
                })
                .unwrap();
            for provider in ["chatgpt", "gemini"] {
                guard
                    .observe_browser_provider(crate::state_store::BrowserProviderObservationInput {
                        endpoint_ref: &ep.endpoint_ref,
                        provider,
                        adapter_protocol_version: 1,
                        observation_generation: 1,
                        capabilities_json: r#"{"operations":["session.inspect"]}"#,
                        observed_at: 100,
                    })
                    .unwrap();
            }
            let acct_a = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "http-alias-acct-a",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let acct_b = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "http-alias-acct-b",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let sess_a = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&acct_a.resource_ref),
                    native_identity: "http-alias-sess-a",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let sess_b = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&acct_b.resource_ref),
                    native_identity: "http-alias-sess-b",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            guard
                .upsert_browser_resource_locator(&sess_a.resource_ref, &cgpt_canonical, 1, 100)
                .unwrap();
            guard
                .upsert_browser_resource_locator(&sess_b.resource_ref, &cgpt_canonical, 1, 100)
                .unwrap();

            let scope_a = guard
                .resolve_continuity_scope_for_session(&sess_a.resource_ref)
                .unwrap()
                .unwrap();
            let scope_b = guard
                .resolve_continuity_scope_for_session(&sess_b.resource_ref)
                .unwrap()
                .unwrap();
            // Bind A only under canonical URL without provider session binding so URL-alias
            // locator fallback is tested cleanly.
            guard
                .append_continuity_turn_scoped(
                    crate::state_store::ContinuityTurnInput {
                        continuity_id: "hc:http-alias-a",
                        conversation_id: &cgpt_canonical,
                        workspace_id: Some("w1"),
                        project_id: Some(proj_id),
                        title: None,
                        message_id: "msg-alias-a",
                        role: "user",
                        text: "turn A",
                        fingerprint: None,
                        observed_at: 1000,
                    },
                    Some(crate::state_store::ContinuityAccountScope {
                        provider: "chatgpt",
                        account_ref: &acct_a.resource_ref,
                        space_ref: None,
                        session_ref: None,
                    }),
                )
                .unwrap();
            guard
                .append_continuity_turn_scoped(
                    crate::state_store::ContinuityTurnInput {
                        continuity_id: "hc:http-alias-b",
                        conversation_id: &cgpt_canonical,
                        workspace_id: Some("w2"),
                        project_id: Some(proj_id),
                        title: None,
                        message_id: "msg-alias-b",
                        role: "user",
                        text: "turn B",
                        fingerprint: None,
                        observed_at: 1001,
                    },
                    Some(scope_b.as_scope()),
                )
                .unwrap();
            let _ = scope_a;

            let gem_acct = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "gemini",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "http-gem-acct",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            let sess_gem = guard
                .observe_browser_resource(crate::state_store::BrowserResourceObservationInput {
                    endpoint_ref: &ep.endpoint_ref,
                    provider: "gemini",
                    kind: "session",
                    parent_ref: Some(&gem_acct.resource_ref),
                    native_identity: "http-gem-sess",
                    display_label: None,
                    observation_generation: 1,
                    observed_at: 100,
                })
                .unwrap();
            guard
                .upsert_browser_resource_locator(&sess_gem.resource_ref, &gem_canonical, 1, 100)
                .unwrap();
            guard
                .append_continuity_turn_scoped(
                    crate::state_store::ContinuityTurnInput {
                        continuity_id: "hc:http-gem",
                        conversation_id: &gem_canonical,
                        workspace_id: Some("w-gem"),
                        project_id: None,
                        title: None,
                        message_id: "msg-gem",
                        role: "user",
                        text: "turn gem",
                        fingerprint: None,
                        observed_at: 1002,
                    },
                    Some(crate::state_store::ContinuityAccountScope {
                        provider: "gemini",
                        account_ref: &gem_acct.resource_ref,
                        space_ref: None,
                        session_ref: None,
                    }),
                )
                .unwrap();
            (
                sess_a.resource_ref,
                sess_b.resource_ref,
                sess_gem.resource_ref,
            )
        };
        let app = candidate_router(extension_state);
        let post = |uri: &'static str, body: Value| {
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        // Vanity URL alias resolves to Account A's chain under sess_a.
        let resp_cgpt = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": cgpt_vanity,
                    "session_ref": sess_a
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp_cgpt.status(), StatusCode::OK);
        let body_cgpt: Value =
            serde_json::from_slice(&resp_cgpt.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_cgpt["continuity_id"], "hc:http-alias-a");

        // Gemini /u/1/app/<hex16> URL alias resolves to hc:http-gem under sess_gem.
        let resp_gem = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": gem_alias,
                    "session_ref": sess_gem
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp_gem.status(), StatusCode::OK);
        let body_gem: Value =
            serde_json::from_slice(&resp_gem.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_gem["continuity_id"], "hc:http-gem");

        // Incomplete account_ref without provider and not in browser_resources must fail closed (409),
        // never silently degrade to unscoped lookup/write.
        let incomplete_resolve = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": cgpt_canonical,
                    "account_ref": "br_unknown_no_provider"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(incomplete_resolve.status(), StatusCode::CONFLICT);

        let incomplete_turn = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-alias-a",
                    "conversation_id": cgpt_canonical,
                    "account_ref": "br_unknown_no_provider",
                    "message_id": "msg-forged-incomplete",
                    "role": "user",
                    "text": "forged without provider",
                    "observed_at": 1005
                }),
            ))
            .await
            .unwrap();
        assert_eq!(incomplete_turn.status(), StatusCode::CONFLICT);

        // Item 4: provider given + unknown/invalid account_ref also fails closed (409).
        let with_prov_resolve = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": cgpt_canonical,
                    "provider": "chatgpt",
                    "account_ref": "br_unknown_with_provider"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(with_prov_resolve.status(), StatusCode::CONFLICT);
        let with_prov_resolve_body: Value = serde_json::from_slice(
            &with_prov_resolve
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(
            with_prov_resolve_body["error"],
            "continuity_account_scope_unavailable"
        );

        let with_prov_turn = app
            .clone()
            .oneshot(post(
                "/extension/continuity/turn",
                json!({
                    "continuity_id": "hc:http-alias-a",
                    "conversation_id": cgpt_canonical,
                    "provider": "chatgpt",
                    "account_ref": "br_unknown_with_provider",
                    "message_id": "msg-forged-with-provider",
                    "role": "user",
                    "text": "forged with provider",
                    "observed_at": 1006
                }),
            ))
            .await
            .unwrap();
        assert_eq!(with_prov_turn.status(), StatusCode::CONFLICT);

        // Item 5a: Claude URL sharing ChatGPT's conversation UUID must not return ChatGPT's chain.
        let claude_url_same_id = "https://claude.ai/chat/10101010-2020-4303-8404-505050505050";
        let cross_provider_scoped = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": claude_url_same_id,
                    "session_ref": sess_a
                }),
            ))
            .await
            .unwrap();
        assert_eq!(cross_provider_scoped.status(), StatusCode::NOT_FOUND);

        let cross_provider_unscoped = app
            .clone()
            .oneshot(post(
                "/extension/continuity/resolve",
                json!({
                    "conversation_id": claude_url_same_id
                }),
            ))
            .await
            .unwrap();
        assert_eq!(cross_provider_unscoped.status(), StatusCode::NOT_FOUND);
        let _ = sess_b;

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_registry_route_is_trusted_local_and_device_authoritative() {
        let root = test_root("browser-registry-route");
        let register = json!({
            "operation": "endpoint.register",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "browser_family": "chrome",
            "extension_version": "0.1.90",
            "observed_at": 1000
        });
        let request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/registry")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };

        let tcp = candidate_router(test_state(&root.join("tcp")));
        let response = tcp.oneshot(request(register.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        extension_state.local_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned());
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);

        let response = app
            .clone()
            .oneshot(request(register.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(
            result["endpoint"]["device_id"],
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(result["endpoint"]["consent"]["webchat_control"], true);
        assert!(!result.to_string().contains("extension-profile-seed"));
        let endpoint_ref = result["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let injected = json!({
            "operation": "endpoint.register",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "browser_family": "chrome",
            "extension_version": "0.1.90",
            "device_id": "dev_01M1E4VF6VGXAMGD0CN9WE8N7M"
        });
        let response = app.clone().oneshot(request(injected)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_registry_params_invalid");

        let consent = json!({
            "operation": "endpoint.consent",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "expected_consent_revision": 0,
            "webchat_control_allowed": true,
            "tool_bridge_allowed": true,
            "tool_bridge_mutation_allowed": false,
            "observed_at": 1001
        });
        let response = app.clone().oneshot(request(consent)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let consent_res: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(consent_res["endpoint"]["consent"]["revision"], 1);
        assert_eq!(consent_res["endpoint"]["consent_revision"], 1);

        let provider = json!({
            "operation": "provider.observe",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "adapter_protocol_version": 1,
            "observation_generation": 1,
            "capabilities": {"operations": ["identity.inspect", "space.list"]},
            "observed_at": 1002
        });
        let response = app.clone().oneshot(request(provider)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let account = json!({
            "operation": "resource.observe",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "account",
            "native_identity": "native-account-do-not-return",
            "display_label": "Work",
            "observation_generation": 1,
            "observed_at": 1003
        });
        let response = app.clone().oneshot(request(account)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert!(!result.to_string().contains("native-account-do-not-return"));
        assert!(result["resource"].get("native_identity_sha256").is_none());
        let account_ref = result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let space = json!({
            "operation": "resource.observe",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "space",
            "parent_ref": account_ref,
            "native_identity": "g-p-http-materialization",
            "display_label": "HTTP Project",
            "canonical_url": "https://chatgpt.com/g/g-p-http-materialization",
            "observation_generation": 1,
            "observed_at": 1003
        });
        let response = app.clone().oneshot(request(space)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let space_result: Value = serde_json::from_slice(&body).unwrap();
        let space_ref = space_result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let reservation_ref = {
            let mut guard = store.lock().unwrap();
            match guard
                .reserve_browser_session(crate::state_store::BrowserSessionReservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    account_ref: &account_ref,
                    space_ref: Some(&space_ref),
                    display_label: "HTTP materialization",
                    expected_generation: 1,
                    idempotency_key_digest: &"a".repeat(64),
                    request_digest: &"b".repeat(64),
                    created_at: 1003,
                    expires_at: 2000,
                })
                .unwrap()
            {
                crate::state_store::BrowserSessionReservation::Reserved(record) => {
                    record.reservation_ref
                }
                crate::state_store::BrowserSessionReservation::Existing(_) => unreachable!(),
            }
        };

        let provisional_session = json!({
            "operation": "resource.observe",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "session",
            "parent_ref": account_ref,
            "native_identity": "WEB:provisional-http-locator",
            "display_label": null,
            "canonical_url": "https://chatgpt.com/c/WEB:provisional-http-locator",
            "reservation_ref": reservation_ref,
            "observation_generation": 1,
            "observed_at": 1004
        });
        let response = app
            .clone()
            .oneshot(request(provisional_session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let reservation = store
            .lock()
            .unwrap()
            .browser_session_reservation(&reservation_ref)
            .unwrap()
            .unwrap();
        assert_eq!(reservation.state, "pending");
        assert!(reservation.session_ref.is_none());

        let session = json!({
            "operation": "resource.observe",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "session",
            "parent_ref": account_ref,
            "native_identity": "session-http-locator-1",
            "display_label": null,
            "canonical_url": "https://chatgpt.com/c/session-http-locator-1",
            "reservation_ref": reservation_ref,
            "observation_generation": 1,
            "observed_at": 1004
        });
        let response = app.clone().oneshot(request(session)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let session_result: Value = serde_json::from_slice(&body).unwrap();
        let session_ref = session_result["resource"]["resource_ref"].as_str().unwrap();
        assert_eq!(session_result["resource"]["parent_ref"], space_ref);
        assert_eq!(session_result["reservation"]["state"], "materialized");
        assert_eq!(session_result["reservation"]["session_ref"], session_ref);
        let locator = store
            .lock()
            .unwrap()
            .browser_resource_locator(session_ref)
            .unwrap()
            .unwrap();
        assert_eq!(
            locator.canonical_url,
            "https://chatgpt.com/c/session-http-locator-1"
        );
        assert_eq!(locator.observation_generation, 1);

        let source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": "https://chatgpt.com/c/session-http-locator-1",
            "user_text": "归档当前对话",
            "observed_at": 1005
        });
        let response = app.clone().oneshot(request(source_turn)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let source_result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(source_result["ok"], true);
        assert_eq!(source_result["session_ref"], session_ref);
        assert_eq!(source_result["expected_generation"], 1);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&mcp::source_turn_sha256("归档当前对话"), 1006)
                .unwrap(),
            (session_ref.to_owned(), 1)
        );
        assert!(
            !source_result.to_string().contains("归档当前对话"),
            "the trusted IPC response must not echo user plaintext"
        );

        let archive_ref = {
            let mut guard = store.lock().unwrap();
            match guard
                .reserve_browser_session_archive_intent(
                    session_ref,
                    &mcp::source_turn_sha256("归档当前对话"),
                    &mcp::browser_sha256("http-archive-request"),
                    &mcp::browser_sha256("http-archive-idempotency"),
                    1,
                    1006,
                )
                .unwrap()
            {
                crate::state_store::BrowserSessionArchiveIntentReservation::Reserved(record) => {
                    record.archive_ref
                }
                crate::state_store::BrowserSessionArchiveIntentReservation::Existing(_) => {
                    unreachable!()
                }
            }
        };
        let claim = json!({
            "operation": "archive.claim",
            "canonical_url": "https://chatgpt.com/c/session-http-locator-1",
            "observed_at": 1007
        });
        let response = app.clone().oneshot(request(claim.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let claim_result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(claim_result["claimed"], true);
        assert_eq!(claim_result["archive_ref"], archive_ref);
        assert_eq!(claim_result["session_ref"], session_ref);
        assert_eq!(claim_result["expected_generation"], 1);
        assert_eq!(claim_result["claim_attempt"], 1);

        let response = app.clone().oneshot(request(claim)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let second_claim: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(second_claim["claimed"], false);

        let begin = json!({
            "operation": "archive.begin",
            "archive_ref": archive_ref,
            "observed_generation": 1,
            "claim_attempt": 1,
            "observed_at": 1008
        });
        let response = app.clone().oneshot(request(begin)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let begin_result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(begin_result["state"], "uncertain");
        assert_eq!(begin_result["claim_attempt"], 1);

        let complete = json!({
            "operation": "archive.complete",
            "archive_ref": archive_ref,
            "observed_generation": 1,
            "claim_attempt": 1,
            "command_accepted": true,
            "browser_online": true,
            "resource_available": true,
            "rejected": false,
            "stable_resource_ref_observed": true,
            "lifecycle_observed": true,
            "observed_at": 1009
        });
        let response = app.clone().oneshot(request(complete)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let complete_result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(complete_result["state"], "applied");
        assert_eq!(complete_result["retryable"], false);

        // The trusted IPC observation is durable: a fresh store handle on the
        // same state file resolves it after the request completes.
        let mut reopened = StateStore::open(root.join("extension").join("state-test.db")).unwrap();
        assert_eq!(
            reopened
                .resolve_browser_source_turn(&mcp::source_turn_sha256("归档当前对话"), 1006)
                .unwrap(),
            (session_ref.to_owned(), 1)
        );

        let materialized = store
            .lock()
            .unwrap()
            .browser_session_reservation(&reservation_ref)
            .unwrap()
            .unwrap();
        assert_eq!(materialized.state, "materialized");
        assert_eq!(materialized.session_ref.as_deref(), Some(session_ref));

        let endpoint = store
            .lock()
            .unwrap()
            .browser_endpoint(&endpoint_ref)
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.device_id, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert!(endpoint.webchat_control_allowed);
        assert!(endpoint.tool_bridge_allowed);
        assert!(!endpoint.tool_bridge_mutation_allowed);
        assert_eq!(endpoint.consent_revision, 1);

        // Two-profile cross-profile mutation regression: Profile B cannot mutate Profile A
        let profile_b_seed = "extension-profile-seed-ffffffffffffffff";
        let reg_b = json!({
            "operation": "endpoint.register",
            "profile_seed": profile_b_seed,
            "browser_family": "chrome",
            "extension_version": "0.1.90",
            "observed_at": 1100
        });
        let response = app.clone().oneshot(request(reg_b)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let b_res: Value = serde_json::from_slice(&body).unwrap();
        let endpoint_ref_b = b_res["endpoint"]["endpoint_ref"].as_str().unwrap();
        assert_ne!(endpoint_ref_b, endpoint_ref);

        // Profile B attempts to mutate Profile A's consent (passes B seed but A endpoint_ref) -> fails
        let b_cross_consent = json!({
            "operation": "endpoint.consent",
            "profile_seed": profile_b_seed,
            "endpoint_ref": endpoint_ref,
            "expected_consent_revision": 1,
            "webchat_control_allowed": false,
            "tool_bridge_allowed": false,
            "tool_bridge_mutation_allowed": false,
            "observed_at": 1101
        });
        let response = app.clone().oneshot(request(b_cross_consent)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let cross_err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(cross_err["code"], "browser_endpoint_ref_mismatch");

        // Profile B attempts to observe provider on Profile A -> fails
        let b_cross_provider = json!({
            "operation": "provider.observe",
            "profile_seed": profile_b_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "adapter_protocol_version": 1,
            "observation_generation": 2,
            "capabilities": {"operations": ["identity.inspect"]},
            "observed_at": 1102
        });
        let response = app
            .clone()
            .oneshot(request(b_cross_provider))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let cross_err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(cross_err["code"], "browser_endpoint_ref_mismatch");

        // Profile B attempts to observe resource on Profile A -> fails
        let b_cross_resource = json!({
            "operation": "resource.observe",
            "profile_seed": profile_b_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "account",
            "native_identity": "attacker-account",
            "display_label": "Attacker",
            "observation_generation": 1,
            "observed_at": 1103
        });
        let response = app
            .clone()
            .oneshot(request(b_cross_resource))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let cross_err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(cross_err["code"], "browser_endpoint_ref_mismatch");

        // Verify Profile A endpoint remains completely intact
        let endpoint_a = store
            .lock()
            .unwrap()
            .browser_endpoint(&endpoint_ref)
            .unwrap()
            .unwrap();
        assert!(endpoint_a.webchat_control_allowed);
        assert_eq!(endpoint_a.consent_revision, 1);

        let _ = std::fs::remove_dir_all(root);
    }

    // #586 old-extension -> new-runtime compatibility: the extension payloads of
    // the previous release plane (`v1.1.0-rc.10`, extension `0.1.229`) must
    // still be accepted by this runtime. The fixtures below are the exact
    // rc.10 payload shapes (`endpoint.register`; `provider.observe` with the
    // rc.10 capabilities document; `source_turn.observe` with its four legacy
    // fields). A newer peer must also stay *forward* compatible here, which is
    // why a higher `adapter_protocol_version` is admitted rather than refused.
    #[tokio::test]
    async fn compat_rc10_extension_payloads_stay_accepted_by_the_current_runtime() {
        let root = test_root("compat-rc10-extension-payloads");
        let mut extension_state = test_state(&root);
        extension_state.trusted_extension_ipc = true;
        extension_state.local_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned());
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);
        let request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/registry")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let post = |payload: Value| {
            let app = app.clone();
            async move {
                let response = app.oneshot(request(payload)).await.unwrap();
                let status = response.status();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                (status, value)
            }
        };

        // rc.10 `endpoint.register` (its allow-list has no other keys).
        let (status, registered) = post(json!({
            "operation": "endpoint.register",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "browser_family": "chrome",
            "extension_version": "0.1.229",
            "observed_at": 1000
        }))
        .await;
        assert_eq!(status, StatusCode::OK, "{registered}");
        assert_eq!(registered["ok"], true);
        assert_eq!(registered["endpoint"]["extension_version"], "0.1.229");
        assert_eq!(
            registered["endpoint"]["device_id"],
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        let endpoint_ref = registered["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let consent = json!({
            "operation": "endpoint.consent",
            "profile_seed": "extension-profile-seed-0123456789abcdef",
            "endpoint_ref": endpoint_ref,
            "expected_consent_revision": 0,
            "webchat_control_allowed": true,
            "tool_bridge_allowed": true,
            "tool_bridge_mutation_allowed": false,
            "observed_at": 1001
        });
        let (status, _) = post(consent).await;
        assert_eq!(status, StatusCode::OK);

        // `browserProviderCapabilities("chatgpt")` as shipped in 0.1.229.
        let rc10_capabilities = json!({
            "schema_version": 1,
            "operations": [
                "composer.submit",
                "composer.select_tool",
                "generation.status",
                "generation.stop",
                "session.archive",
                "session.inspect",
                "session.open",
                "session.create",
                "session.title_projection"
            ],
            "input_modalities": ["text"],
            "output_modalities": ["text"],
            "limits": {
                "attachment_count": {
                    "status": "known",
                    "max": 0,
                    "authority": "browser_control_v1"
                },
                "provider_message_chars": {"status": "unknown", "authority": "provider"},
                "provider_response_timeout_ms": {"status": "unknown", "authority": "provider"},
                "provider_model_reasoning_combinations": {
                    "status": "unknown",
                    "authority": "provider"
                }
            }
        });
        let provider_observe = |protocol: i64, generation: i64| {
            json!({
                "operation": "provider.observe",
                "profile_seed": "extension-profile-seed-0123456789abcdef",
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "adapter_protocol_version": protocol,
                "observation_generation": generation,
                "capabilities": rc10_capabilities,
                "observed_at": 1002
            })
        };
        let (status, observed) = post(provider_observe(1, 1)).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["ok"], true);

        // Forward compatibility: a newer peer protocol is admitted, and its
        // capability snapshot replaces the older one instead of failing.
        let (status, observed) = post(provider_observe(2, 2)).await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["ok"], true);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .browser_provider_state(&endpoint_ref, "chatgpt")
                .unwrap()
                .unwrap()
                .adapter_protocol_version,
            2
        );

        // The rc.10 four-field source turn is still a *valid* payload, so the
        // rejection is the typed session lookup, never a field rejection.
        let (status, source_turn) = post(json!({
            "operation": "source_turn.observe",
            "canonical_url": "https://chatgpt.com/c/rc10-legacy-source-turn",
            "user_text": "legacy four-field payload",
            "observed_at": 1003
        }))
        .await;
        assert_eq!(source_turn["code"], "browser_source_session_not_found");
        assert_ne!(source_turn["code"], "browser_registry_params_invalid");
        assert_eq!(status, StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_dispatch_result_route_settles_exact_dispatch_and_replays() {
        use crate::state_store::{
            BrowserDeliveryState, BrowserDispatchReservation, BrowserDispatchReserveInput,
            BrowserDispatchUpdateInput, BrowserEndpointConsentInput,
            BrowserEndpointRegistrationInput, BrowserProviderObservationInput,
            BrowserResourceObservationInput, WorkMemoryBindingInput,
        };
        const WORK_CHAIN: &str = "wc_ffffffffffffffffffffffffffffffff";
        let root = test_root("browser-dispatch-result-route");
        let mut extension_state = test_state(&root);
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let (session_ref, dispatch_id) = {
            let mut guard = store.lock().unwrap();
            let endpoint = guard
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "dispatch-result-profile-seed",
                    browser_family: "chrome",
                    extension_version: "0.1.91",
                    observed_at: 10,
                })
                .unwrap();
            guard
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 7,
                    capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                    observed_at: 11,
                })
                .unwrap();
            let account = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "dispatch-result-account",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            let session = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "dispatch-result-session",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 13,
                })
                .unwrap();
            guard
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 0,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: false,
                    tool_bridge_mutation_allowed: false,
                    observed_at: 14,
                })
                .unwrap();
            guard
                .bind_work_memory(WorkMemoryBindingInput {
                    continuity_id: "wm:dispatch-result",
                    project_ref: "project:dispatch-result",
                    repo_id: "github.com/whshang/herdr-mcp",
                    work_chain_id: WORK_CHAIN,
                    provider: "chatgpt",
                    account_ref: None,
                    space_ref: None,
                    session_ref: &session.resource_ref,
                    bound_at: 15,
                })
                .unwrap();
            let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
            let required_apps: [&str; 0] = [];
            let BrowserDispatchReservation::Reserved(dispatch) = guard
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session.resource_ref,
                    request_digest: &digest("result-route-request"),
                    message_digest: &digest("result-route-message"),
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &digest("result-route-key"),
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: Some(WORK_CHAIN),
                    lane_id: Some("lane-result"),
                    created_at: 16,
                })
                .unwrap()
            else {
                panic!("expected a reserved dispatch");
            };
            guard
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 17,
                })
                .unwrap();
            guard
                .record_browser_dispatch_accepted_message(
                    &dispatch.dispatch_id,
                    7,
                    "provider-user-route",
                    18,
                )
                .unwrap();
            (session.resource_ref, dispatch.dispatch_id)
        };

        let pending = store
            .lock()
            .unwrap()
            .pending_browser_dispatch_for_session(&session_ref)
            .unwrap()
            .unwrap();
        assert_eq!(
            pending.accepted_user_message_ref.as_deref(),
            Some("provider-user-route")
        );
        assert_eq!(pending.expected_generation, 7);

        let app = candidate_router(extension_state);
        let request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/registry")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let payload = json!({
            "operation": "dispatch.result",
            "dispatch_id": dispatch_id,
            "provider": "chatgpt",
            "session_ref": session_ref,
            "expected_generation": 7,
            "accepted_user_message_ref": "provider-user-route",
            "assistant_message_ref": "provider-assistant-route",
            "assistant_text": "final worker answer text",
            "observed_at": 30
        });
        let response = app.clone().oneshot(request(payload.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            store
                .lock()
                .unwrap()
                .pending_browser_dispatch_for_session(&session_ref)
                .unwrap()
                .is_none()
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["result_settled"], true);
        assert_eq!(result["replayed"], false);
        assert!(
            result["result_evidence_id"]
                .as_str()
                .unwrap()
                .starts_with("ev_")
        );

        let response = app.clone().oneshot(request(payload.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let replay: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["result_evidence_id"], result["result_evidence_id"]);

        let unknown = json!({
            "operation": "dispatch.result",
            "dispatch_id": dispatch_id,
            "provider": "chatgpt",
            "session_ref": session_ref,
            "expected_generation": 7,
            "accepted_user_message_ref": "provider-user-unknown",
            "assistant_message_ref": "provider-assistant-unknown",
            "assistant_text": "unknown turn must not guess",
            "observed_at": 31
        });
        let response = app.oneshot(request(unknown)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let unknown_result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(unknown_result["code"], "browser_dispatch_result_unmatched");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_dispatch_result_route_blocks_wrong_account_and_settles_across_reload() {
        use crate::state_store::{
            BrowserDeliveryState, BrowserDispatchReservation, BrowserDispatchReserveInput,
            BrowserDispatchUpdateInput, BrowserEndpointConsentInput,
            BrowserEndpointRegistrationInput, BrowserProviderObservationInput,
            BrowserResourceObservationInput, WorkMemoryBindingInput,
        };
        const WORK_CHAIN: &str = "wc_efefefefefefefefefefefefefefefef";
        let root = test_root("browser-dispatch-result-acciso");
        let mut extension_state = test_state(&root);
        extension_state.trusted_extension_ipc = true;
        let store = extension_state.state_store.clone();
        let (
            endpoint_ref,
            account_a_ref,
            account_b_ref,
            space_a_ref,
            session_a_ref,
            session_b_ref,
            foreign_account_ref,
            dispatch_id,
        ) = {
            let mut guard = store.lock().unwrap();
            let endpoint = guard
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "dispatch-result-acciso-seed",
                    browser_family: "chrome",
                    extension_version: "0.1.262",
                    observed_at: 10,
                })
                .unwrap();
            guard
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 7,
                    capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                    observed_at: 11,
                })
                .unwrap();
            let account_a = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "acciso-account-a",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            let account_b = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "acciso-account-b",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            let space_a = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "space",
                    parent_ref: Some(&account_a.resource_ref),
                    native_identity: "acciso-space-a",
                    display_label: Some("Project A"),
                    observation_generation: 7,
                    observed_at: 13,
                })
                .unwrap();
            let session_a = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space_a.resource_ref),
                    native_identity: "acciso-session-a",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 14,
                })
                .unwrap();
            let session_b = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account_b.resource_ref),
                    native_identity: "acciso-session-b",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 14,
                })
                .unwrap();
            let foreign_endpoint = guard
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "dispatch-result-acciso-foreign-seed",
                    browser_family: "chrome",
                    extension_version: "0.1.262",
                    observed_at: 10,
                })
                .unwrap();
            guard
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &foreign_endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 7,
                    capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                    observed_at: 11,
                })
                .unwrap();
            let foreign_account = guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &foreign_endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "acciso-foreign-account",
                    display_label: None,
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            guard
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 0,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: false,
                    tool_bridge_mutation_allowed: false,
                    observed_at: 15,
                })
                .unwrap();
            guard
                .bind_work_memory(WorkMemoryBindingInput {
                    continuity_id: "wm:dispatch-result-acciso",
                    project_ref: "project:dispatch-result-acciso",
                    repo_id: "github.com/whshang/herdr-mcp",
                    work_chain_id: WORK_CHAIN,
                    provider: "chatgpt",
                    account_ref: Some(&account_a.resource_ref),
                    space_ref: Some(&space_a.resource_ref),
                    session_ref: &session_a.resource_ref,
                    bound_at: 16,
                })
                .unwrap();
            let digest = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
            let required_apps: [&str; 0] = [];
            let BrowserDispatchReservation::Reserved(dispatch) = guard
                .reserve_browser_dispatch(BrowserDispatchReserveInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    operation: "browser_dispatch.submit",
                    target_session_ref: &session_a.resource_ref,
                    request_digest: &digest("acciso-result-request"),
                    message_digest: &digest("acciso-result-message"),
                    message_canonical_digest: None,
                    reasoning_effort: None,
                    required_apps: &required_apps,
                    expected_generation: 7,
                    idempotency_key_digest: &digest("acciso-result-key"),
                    parent_dispatch_id: None,
                    authorization: None,
                    work_chain_id: Some(WORK_CHAIN),
                    lane_id: Some("lane-acciso"),
                    created_at: 17,
                })
                .unwrap()
            else {
                panic!("expected a reserved dispatch");
            };
            guard
                .update_browser_dispatch(BrowserDispatchUpdateInput {
                    dispatch_id: &dispatch.dispatch_id,
                    expected_generation: 7,
                    delivery_state: BrowserDeliveryState::Applied,
                    generation_owner: Some(7),
                    accepted_user_message_ref: None,
                    updated_at: 18,
                })
                .unwrap();
            guard
                .record_browser_dispatch_accepted_message(
                    &dispatch.dispatch_id,
                    7,
                    "provider-user-a",
                    19,
                )
                .unwrap();
            (
                endpoint.endpoint_ref,
                account_a.resource_ref,
                account_b.resource_ref,
                space_a.resource_ref,
                session_a.resource_ref,
                session_b.resource_ref,
                foreign_account.resource_ref,
                dispatch.dispatch_id,
            )
        };

        let db_path = root.join("state-test.db");
        let settlement_counts = || -> (i64, i64, Option<i64>) {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let turns = conn
                .query_row(
                    "SELECT COUNT(*) FROM continuity_turns WHERE continuity_id = 'wm:dispatch-result-acciso' AND role = 'assistant'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap();
            let evidence = conn
                .query_row(
                    "SELECT COUNT(*) FROM continuity_evidence WHERE continuity_id = 'wm:dispatch-result-acciso' AND kind = 'browser_result'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap();
            let settled_at = store
                .lock()
                .unwrap()
                .browser_dispatch(&dispatch_id)
                .unwrap()
                .unwrap()
                .result_settled_at;
            (turns, evidence, settled_at)
        };

        let app = candidate_router(extension_state);
        let request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/registry")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };

        // 1. Wrong account session must fail closed with zero state updates.
        let wrong_session = json!({
            "operation": "dispatch.result",
            "dispatch_id": dispatch_id,
            "provider": "chatgpt",
            "session_ref": session_b_ref,
            "expected_generation": 7,
            "accepted_user_message_ref": "provider-user-a",
            "assistant_message_ref": "provider-assistant-wrong-session",
            "assistant_text": "wrong account session answer",
            "observed_at": 20
        });
        let response = app.clone().oneshot(request(wrong_session)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err["code"], "browser_dispatch_result_unmatched");
        assert_eq!(settlement_counts(), (0, 0, None));

        // 2. Re-scoped / foreign account lineage must fail closed with zero state updates.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE browser_resources SET parent_ref = ?2 WHERE resource_ref = ?1",
                rusqlite::params![space_a_ref, foreign_account_ref],
            )
            .unwrap();
        }
        let valid_payload = json!({
            "operation": "dispatch.result",
            "dispatch_id": dispatch_id,
            "provider": "chatgpt",
            "session_ref": session_a_ref,
            "expected_generation": 7,
            "accepted_user_message_ref": "provider-user-a",
            "assistant_message_ref": "provider-assistant-a",
            "assistant_text": "account A worker answer",
            "observed_at": 21
        });
        let response = app
            .clone()
            .oneshot(request(valid_payload.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err["code"], "browser_dispatch_result_account_mismatch");
        assert_eq!(settlement_counts(), (0, 0, None));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE browser_resources SET parent_ref = ?2 WHERE resource_ref = ?1",
                rusqlite::params![space_a_ref, account_a_ref],
            )
            .unwrap();
        }

        // 3. Mismatched Work Memory binding account must fail closed with zero state updates.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE continuity_provider_bindings SET account_ref = ?1 WHERE continuity_id = 'wm:dispatch-result-acciso'",
                rusqlite::params![account_b_ref],
            )
            .unwrap();
        }
        let response = app
            .clone()
            .oneshot(request(valid_payload.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let err: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err["code"], "browser_dispatch_result_account_mismatch");
        assert_eq!(settlement_counts(), (0, 0, None));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE continuity_provider_bindings SET account_ref = ?1 WHERE continuity_id = 'wm:dispatch-result-acciso'",
                rusqlite::params![account_a_ref],
            )
            .unwrap();
        }

        // 4. Cross-reload original generation settlement (re-observed at generation 8, dispatch was 7).
        {
            let mut guard = store.lock().unwrap();
            guard
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 8,
                    capabilities_json: r#"{"operations":["composer.submit","generation.status"]}"#,
                    observed_at: 25,
                })
                .unwrap();
            guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "acciso-account-a",
                    display_label: None,
                    observation_generation: 8,
                    observed_at: 26,
                })
                .unwrap();
            guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "space",
                    parent_ref: Some(&account_a_ref),
                    native_identity: "acciso-space-a",
                    display_label: Some("Project A"),
                    observation_generation: 8,
                    observed_at: 27,
                })
                .unwrap();
            guard
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&space_a_ref),
                    native_identity: "acciso-session-a",
                    display_label: None,
                    observation_generation: 8,
                    observed_at: 28,
                })
                .unwrap();
        }
        let response = app
            .clone()
            .oneshot(request(valid_payload.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let settled: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(settled["ok"], true);
        assert_eq!(settled["result_settled"], true);
        assert_eq!(settled["replayed"], false);
        assert_eq!(settlement_counts(), (1, 1, Some(21)));

        // 5. Idempotent replay after reload succeeds without duplicating turns or evidence.
        let response = app.oneshot(request(valid_payload)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let replay: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(replay["ok"], true);
        assert_eq!(replay["result_settled"], true);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["result_evidence_id"], settled["result_evidence_id"]);
        assert_eq!(settlement_counts(), (1, 1, Some(21)));

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_actuation_result_is_trusted_ipc_only_and_correlated() {
        let root = test_root("browser-actuation-route");
        let request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/actuation")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let evidence = |actuation_id: &str| {
            json!({
                "actuation_id": actuation_id,
                "observed_generation": 7,
                "command_accepted": true,
                "browser_online": true,
                "resource_available": true,
                "rejected": false,
                "stable_resource_ref_observed": true,
                "lifecycle_observed": true,
                "canonical_url_observed": true,
                "accepted_message_observed": true,
                "message_baseline_advanced": false,
                "reasoning_effort_readback": null,
                "required_apps_readback": [],
                "generation_owner": 7,
                "generation_status_observed": true,
                "generation_stopped": false
            })
        };

        let tcp = candidate_router(test_state(&root.join("tcp")));
        let response = tcp
            .oneshot(request(evidence("ba_0000000000000001")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let broker = extension_state.browser_actuation.clone();
        assert!(broker.take_next_for_extension(None).is_none());
        let broker_for_task = broker.clone();
        let task = tokio::task::spawn_blocking(move || {
            broker_for_task.actuate(
                "herdr_mcp.browser_dispatch.submit",
                &json!({"session_ref":"br_test","message":"hello"}),
                7,
                None,
            )
        });
        let command = loop {
            if let Some(command) = broker.take_next_for_extension(None) {
                break command;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let actuation_id = command["actuation_id"].as_str().unwrap().to_owned();
        let app = candidate_router(extension_state);
        let response = app.oneshot(request(evidence(&actuation_id))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let observed = task.await.unwrap().unwrap();
        assert!(observed.command_accepted);
        assert!(observed.accepted_message_observed);
        assert_eq!(observed.generation_owner, Some(7));

        let _ = std::fs::remove_dir_all(root);
    }

    /// user bounds admission workers, recovers permits, and handles client cancellation |
    /// Given more requests than available admission workers | When the deadline expires,
    /// when held workers later release, and when queued or in-flight clients cancel |
    /// Then timeout returns `Overloaded`, no permits leak, and admission recovers.
    #[tokio::test]
    async fn user_http_admission_bounds_workers_even_after_timeout() {
        // Given more requests than available checks, with each worker held at a channel.
        static POOL: AdmissionPool = AdmissionPool::new(MAX_HTTP_CHECKS);
        let (started, mut workers) = tokio::sync::mpsc::unbounded_channel();
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let started = started.clone();
            calls.spawn(bounded_http_check(&POOL, move || {
                let (release, wait) = std::sync::mpsc::channel::<()>();
                started.send(release).unwrap();
                let _ = wait.recv();
                Ok(())
            }));
        }
        drop(started);
        let mut held = Vec::new();
        for _ in 0..MAX_HTTP_CHECKS {
            held.push(workers.recv().await.unwrap());
        }
        // When the common budget expires, queued requests must also fail closed as Overloaded.
        tokio::time::pause();
        tokio::time::advance(HTTP_CHECK_BUDGET).await;
        while let Some(result) = calls.join_next().await {
            assert_eq!(
                result.unwrap().unwrap_err(),
                HttpAdmissionError::Overloaded(HTTP_ADMISSION_TIMEOUT_MSG.to_owned())
            );
        }
        // Then at most four checks entered the pool and all still own their permits.
        assert_eq!(held.len() + workers.len(), MAX_HTTP_CHECKS);
        assert_eq!(POOL.permits.available_permits(), 0);

        // When held workers release, all permits return and admission recovers.
        tokio::time::resume();
        drop(held);
        let recovered = POOL
            .permits
            .acquire_many(MAX_HTTP_CHECKS as u32)
            .await
            .unwrap();
        drop(recovered);
        assert_eq!(POOL.permits.available_permits(), MAX_HTTP_CHECKS);
        assert_eq!(bounded_http_check(&POOL, || Ok(())).await, Ok(()));

        // Client cancellation: queued and in-flight cancellations must never leak permits.
        let (started, mut workers) = tokio::sync::mpsc::unbounded_channel();
        let mut in_flight = Vec::new();
        for _ in 0..MAX_HTTP_CHECKS {
            let started = started.clone();
            in_flight.push(tokio::spawn(bounded_http_check(&POOL, move || {
                let (release, wait) = std::sync::mpsc::channel::<()>();
                let _ = started.send(release);
                let _ = wait.recv();
                Ok(())
            })));
        }
        drop(started);
        let mut held = Vec::new();
        for _ in 0..MAX_HTTP_CHECKS {
            held.push(workers.recv().await.unwrap());
        }
        let queued = tokio::spawn(bounded_http_check(&POOL, || Ok(())));
        tokio::task::yield_now().await;
        queued.abort();
        assert!(queued.await.unwrap_err().is_cancelled());
        let aborted_in_flight = in_flight.remove(0);
        aborted_in_flight.abort();
        assert!(aborted_in_flight.await.unwrap_err().is_cancelled());
        assert_eq!(POOL.permits.available_permits(), 0);

        drop(held);
        for task in in_flight {
            assert_eq!(task.await.unwrap(), Ok(()));
        }
        let recovered = POOL
            .permits
            .acquire_many(MAX_HTTP_CHECKS as u32)
            .await
            .unwrap();
        drop(recovered);
        assert_eq!(POOL.permits.available_permits(), MAX_HTTP_CHECKS);
        assert_eq!(bounded_http_check(&POOL, || Ok(())).await, Ok(()));
    }

    /// user health and MCP admission survive a saturated Tokio blocking pool |
    /// Given a Tokio runtime with max_blocking_threads(16) and all 16 Tokio blocking
    /// threads parked on channels | When `GET /health` and `GET /mcp` admission run,
    /// and when `BusinessBlockingGate` receives more waiters than its bound |
    /// Then `/health` returns 200 OK via reserved admission workers and excess business
    /// blocking callers fail fast with 503 `server_overloaded` (`retryable=true`).
    #[test]
    fn user_health_and_mcp_admission_survive_saturated_tokio_blocking_pool() {
        let _guard = crate::test_env::lock();
        let root = test_root("saturated-blocking-pool");
        let mut state = test_state(&root);
        let config_file = root.join("config.json");
        std::fs::write(&config_file, r#"{"runtime":{"backend":"tui"}}"#).unwrap();
        state.admitted_config = crate::runtime_adapter::AdmittedBackendConfig::from_parts(
            config_file,
            crate::instance::InstanceId::default_instance(),
            crate::runtime_adapter::EnvOverrides::default(),
        );
        let app = candidate_router(state);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(16)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut blockers = Vec::with_capacity(16);
            for _ in 0..16 {
                let started_tx = started_tx.clone();
                blockers.push(tokio::task::spawn_blocking(move || {
                    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                    let _ = started_tx.send(release_tx);
                    let _ = release_rx.recv();
                }));
            }
            drop(started_tx);
            let mut releases = Vec::with_capacity(16);
            for _ in 0..16 {
                releases.push(started_rx.recv().await.unwrap());
            }

            // Even with all 16 Tokio blocking threads parked, reserved admission serves /health
            // and GET /mcp admission is not starved (returns 401/200/etc., not 503 overload).
            let health = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(health.status(), StatusCode::OK);
            let mcp_get = app
                .clone()
                .oneshot(rpc_request(Method::GET, "/mcp", None, &[]))
                .await
                .unwrap();
            assert_ne!(mcp_get.status(), StatusCode::SERVICE_UNAVAILABLE);

            drop(releases);
            for blocker in blockers {
                blocker.await.unwrap();
            }

            // Business blocking gate bounds active and queued waiters separately.
            static TEST_GATE: BusinessBlockingGate = BusinessBlockingGate::new(2, 2);
            let (gate_tx, mut gate_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut active = Vec::new();
            for _ in 0..2 {
                let gate_tx = gate_tx.clone();
                active.push(tokio::spawn(TEST_GATE.run_on(move || {
                    let (rel_tx, rel_rx) = std::sync::mpsc::channel::<()>();
                    let _ = gate_tx.send(rel_tx);
                    let _ = rel_rx.recv();
                    42_u8
                })));
            }
            drop(gate_tx);
            let mut gate_releases = Vec::new();
            for _ in 0..2 {
                gate_releases.push(gate_rx.recv().await.unwrap());
            }
            let mut waiters = Vec::new();
            for _ in 0..2 {
                waiters.push(tokio::spawn(TEST_GATE.run_on(|| 7_u8)));
            }
            while TEST_GATE.available_waiters() > 0 {
                tokio::task::yield_now().await;
            }
            assert!(
                TEST_GATE.run_on(|| 9_u8).await.is_err(),
                "excess waiter beyond bounded queue must be rejected immediately"
            );

            drop(gate_releases);
            for task in active {
                assert_eq!(task.await.unwrap().ok().unwrap().unwrap(), 42);
            }
            for task in waiters {
                assert_eq!(task.await.unwrap().ok().unwrap().unwrap(), 7);
            }
        });

        let overloaded_http = business_blocking_overloaded_response("/extension/fleet");
        assert_eq!(overloaded_http.status(), StatusCode::SERVICE_UNAVAILABLE);
        let overloaded_mcp = mcp_blocking_overloaded_response(json!(1));
        assert_eq!(overloaded_mcp.status(), StatusCode::SERVICE_UNAVAILABLE);

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn user_business_blocking_gate_propagates_test_env_lock_token_and_releases_on_panic() {
        static TEST_LOCK_GATE: BusinessBlockingGate = BusinessBlockingGate::new(2, 2);

        let _env_guard = crate::test_env::lock();
        let expected = crate::test_env::lock_token_if_owned();
        assert!(expected.is_some());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let observed = TEST_LOCK_GATE
                .run_on(crate::test_env::lock_token_if_owned)
                .await
                .ok()
                .unwrap()
                .unwrap();
            assert_eq!(observed, expected);

            let panicked = TEST_LOCK_GATE
                .run_on(move || {
                    assert_eq!(crate::test_env::lock_token_if_owned(), expected);
                    panic!("simulated business blocking panic");
                })
                .await
                .ok()
                .unwrap();
            assert!(panicked.is_err());
        });

        let stranger_observed = std::thread::spawn(|| {
            let stranger_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            stranger_rt.block_on(async {
                TEST_LOCK_GATE
                    .run_on(crate::test_env::lock_token_if_owned)
                    .await
                    .ok()
                    .unwrap()
                    .unwrap()
            })
        })
        .join()
        .unwrap();
        assert_eq!(stranger_observed, None);
    }

    /// user distinguishes transient overload from config drift | Given an admission
    /// refusal due to transient overload vs configuration drift | When formatting the
    /// HTTP refusal | Then overload returns 503 with `retryable=true` and
    /// `backend_admission_overloaded`, while drift returns `invalid_runtime_backend`
    /// with `retryable=false`.
    #[tokio::test]
    async fn user_http_admission_distinguishes_transient_overload_from_config_drift() {
        let root = test_root("admission-error-distinction");
        let state = test_state(&root);

        let overload_health =
            admitted_backend_overloaded_refusal("/health", &state, HTTP_ADMISSION_TIMEOUT_MSG);
        let overload_mcp =
            admitted_backend_overloaded_refusal("/mcp", &state, HTTP_ADMISSION_TIMEOUT_MSG);
        assert_eq!(overload_health.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(overload_mcp.status(), StatusCode::SERVICE_UNAVAILABLE);
        for resp in [overload_health, overload_mcp] {
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["code"], "backend_admission_overloaded", "{json}");
            assert_eq!(json["retryable"], true, "{json}");
            assert_eq!(json["delivery_state"], "not_delivered", "{json}");
        }

        let drift_health = admitted_backend_refusal("/health", &state, "drifted");
        let drift_mcp = admitted_backend_refusal("/mcp", &state, "drifted");
        assert_eq!(drift_health.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(drift_mcp.status(), StatusCode::CONFLICT);
        for resp in [drift_health, drift_mcp] {
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json["code"],
                crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
                "{json}"
            );
            assert_eq!(json["retryable"], false, "{json}");
        }

        std::fs::remove_dir_all(root).ok();
    }

    /// user keeps SSE stream alive across transient overload and fences on real drift |
    /// Given a live `/push/events` stream with an isolated admission pool | When a wake
    /// hits transient `Overloaded` | Then the stream stays alive without emitting `error`,
    /// delivers the pending actuation once overload clears, and only terminates with
    /// `invalid_runtime_backend` when config actually drifts.
    #[tokio::test]
    async fn user_sse_push_stream_survives_transient_admission_overload_and_fences_drift() {
        use futures_util::StreamExt as _;

        static SSE_POOL: AdmissionPool = AdmissionPool::new(1);
        let _guard = crate::test_env::lock();
        let root = test_root("sse-transient-overload");
        std::fs::create_dir_all(&root).unwrap();
        let config_file = root.join("config.json");
        std::fs::write(&config_file, r#"{"runtime":{"backend":"tui"}}"#).unwrap();
        let cache = Arc::new(EventCache::from_snapshot_for_test(json!({
            "workspaces": [],
            "panes": [],
            "agents": []
        })));
        let browser_actuation =
            BrowserActuationBroker::with_durations(Duration::from_secs(5), Duration::from_secs(5));
        browser_actuation.note_extension_poll(None);
        let admitted = crate::runtime_adapter::resolve_backend_selection_with_env(
            None,
            false,
            &crate::runtime_adapter::EnvOverrides::default(),
        )
        .unwrap();
        let admitted_config = crate::runtime_adapter::AdmittedBackendConfig::from_parts(
            config_file.clone(),
            crate::instance::InstanceId::default_instance(),
            crate::runtime_adapter::EnvOverrides::default(),
        );

        let response = push_events_response_with_pool(
            cache,
            PushFilters::default(),
            browser_actuation.clone(),
            true,
            None,
            false,
            (admitted, admitted_config),
            &SSE_POOL,
        );
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let hello = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&hello).contains("event: hello"));

        // Hold SSE_POOL's single permit so the next SSE wake check hits Overloaded.
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let blocker = tokio::spawn(bounded_http_check(&SSE_POOL, move || {
            let (rel_tx, rel_rx) = std::sync::mpsc::channel::<()>();
            let _ = started_tx.send(rel_tx);
            let _ = rel_rx.recv();
            Ok(())
        }));
        let release = started_rx.recv().await.unwrap();

        // Queue a real actuation wake while the admission pool is busy.
        let mut wake_rx = browser_actuation.subscribe_wake();
        let broker_for_actuate = browser_actuation.clone();
        let actuate_thread = std::thread::spawn(move || {
            broker_for_actuate.actuate("herdr_mcp.browser_dispatch", &json!({}), 1, None)
        });
        wake_rx.changed().await.unwrap();
        let next_task = tokio::spawn(async move {
            let item = body.next().await;
            (item, body)
        });
        // Let next_task wake on browser_actuation_rx and enqueue on SSE_POOL, then expire budget.
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(HTTP_CHECK_BUDGET + Duration::from_millis(1)).await;
        assert!(
            !next_task.is_finished(),
            "transient admission overload must not emit error or terminate the SSE stream"
        );

        // Release overload and wake stream to deliver the queued actuation.
        tokio::time::resume();
        drop(release);
        assert!(blocker.await.unwrap().is_err());
        let recovered = SSE_POOL.permits.acquire_many(1).await.unwrap();
        drop(recovered);
        browser_actuation.trigger_wake_for_test();

        let (frame, mut body) = next_task.await.unwrap();
        let frame_bytes = frame.unwrap().unwrap();
        let frame_text = String::from_utf8_lossy(&frame_bytes);
        assert!(
            frame_text.contains("event: browser_actuation"),
            "recovered stream must deliver queued actuation: {frame_text}"
        );
        assert!(!frame_text.contains("event: error"), "{frame_text}");
        let data_line = frame_text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("SSE data line");
        let cmd: Value = serde_json::from_str(data_line).unwrap();
        let actuation_id = cmd["actuation_id"].as_str().unwrap();
        browser_actuation
            .complete(
                actuation_id,
                BrowserPostconditionEvidence {
                    observed_generation: 1,
                    command_accepted: true,
                    browser_online: true,
                    resource_available: true,
                    rejected: false,
                    stable_resource_ref_observed: false,
                    lifecycle_observed: false,
                    canonical_url_observed: false,
                    accepted_message_observed: true,
                    message_baseline_advanced: false,
                    reasoning_effort_readback: None,
                    required_apps_readback: Vec::new(),
                    generation_owner: Some(1),
                    generation_status_observed: false,
                    generation_stopped: false,
                    endpoint_last_seen_age_ms: Some(0),
                    result: None,
                },
            )
            .unwrap();
        assert!(actuate_thread.join().unwrap().is_ok());

        // Real config drift must still fence and terminate the stream.
        std::fs::write(
            &config_file,
            r#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/tmp/herdr-sse-drift.sock"}}"#,
        )
        .unwrap();
        browser_actuation.trigger_wake_for_test();
        let drift_frame = body.next().await.unwrap().unwrap();
        let drift_text = String::from_utf8_lossy(&drift_frame);
        assert!(drift_text.contains("event: error"), "{drift_text}");
        assert!(
            drift_text.contains(crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE),
            "{drift_text}"
        );
        assert!(
            body.next().await.is_none(),
            "drifted SSE stream must terminate after error frame"
        );

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn bearer_check_is_exact() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        assert!(authorized(&headers, b"secret"));
        assert!(!authorized(&headers, b"other"));
        assert!(!authorized(&HeaderMap::new(), b"secret"));
    }

    #[tokio::test]
    async fn loopback_mcp_allows_unauthenticated_local_callers_and_rejects_non_loopback_host_or_origin()
     {
        let root = test_root("loopback-mcp-auth");
        let state = test_state(&root);
        let app = candidate_router(state);

        let tools_list = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        })
        .to_string();
        let loopback_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 54321);
        let ipv6_loopback_peer = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 54322);
        let lan_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 54323);

        let build_req = |peer: Option<SocketAddr>,
                         host: Option<&str>,
                         origin: Option<&str>,
                         auth: Option<&str>| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(CONTENT_TYPE, "application/json");
            if let Some(host) = host {
                builder = builder.header(HOST, host);
            }
            if let Some(origin) = origin {
                builder = builder.header(ORIGIN, origin);
            }
            if let Some(auth) = auth {
                builder = builder.header(AUTHORIZATION, auth);
            }
            let mut req = builder.body(Body::from(tools_list.clone())).unwrap();
            if let Some(peer) = peer {
                req.extensions_mut().insert(ConnectInfo(peer));
            }
            req
        };

        // 1. Loopback peer + loopback Host (127.0.0.1 / localhost / [::1]) + no Origin -> 200.
        for (peer, host) in [
            (loopback_peer, "127.0.0.1:8772"),
            (loopback_peer, "localhost:8772"),
            (ipv6_loopback_peer, "[::1]:8772"),
        ] {
            let resp = app
                .clone()
                .oneshot(build_req(Some(peer), Some(host), None, None))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "expected 200 for loopback {peer} with Host={host}"
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            assert!(parsed["result"]["tools"].is_array());
        }

        // 2. Loopback peer + loopback Host + loopback Origin -> 200.
        for origin in ["http://localhost:3000", "http://127.0.0.1:8772"] {
            let resp = app
                .clone()
                .oneshot(build_req(
                    Some(loopback_peer),
                    Some("127.0.0.1:8772"),
                    Some(origin),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "expected 200 for loopback Origin={origin}"
            );
        }

        // 3. Non-loopback Host or mismatched port or missing Host without token -> 401.
        for bad_host in [
            None,
            Some("evil.example:8772"),
            Some("192.168.1.10:8772"),
            Some("127.0.0.1.evil.example:8772"),
            Some("127.0.0.1:9999"),
            Some("localhost"),
        ] {
            let resp = app
                .clone()
                .oneshot(build_req(Some(loopback_peer), bad_host, None, None))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for bad Host={bad_host:?}"
            );
        }

        // 4. Cross-site or invalid Origin without token -> 401.
        for bad_origin in [
            "https://evil.example",
            "http://evil.localhost.example:3000",
            "null",
        ] {
            let resp = app
                .clone()
                .oneshot(build_req(
                    Some(loopback_peer),
                    Some("127.0.0.1:8772"),
                    Some(bad_origin),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for cross-site Origin={bad_origin}"
            );
        }

        // 5. Non-loopback peer without token -> 401 even with loopback Host.
        let resp = app
            .clone()
            .oneshot(build_req(
                Some(lan_peer),
                Some("127.0.0.1:8772"),
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 6. With token: valid bearer token -> 200, wrong bearer token -> 401 (unchanged).
        let resp = app
            .clone()
            .oneshot(build_req(
                Some(lan_peer),
                Some("evil.example:8772"),
                Some("https://evil.example"),
                Some("Bearer test-token"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(build_req(
                Some(loopback_peer),
                Some("127.0.0.1:8772"),
                None,
                Some("Bearer wrong-token"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 7. /health exposes mcp endpoint URL and local_auth=loopback_open.
        let health_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_body = axum::body::to_bytes(health_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let health_json: Value = serde_json::from_slice(&health_body).unwrap();
        assert_eq!(
            health_json["mcp"]["url"],
            json!("http://127.0.0.1:8772/mcp")
        );
        assert_eq!(health_json["mcp"]["local_auth"], json!("loopback_open"));

        let _ = std::fs::remove_dir_all(root);
    }

    fn pinned_identity_ping(pins: &[(&str, &str)]) -> Request<Body> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(CONTENT_TYPE, "application/json")
            .header(HOST, "127.0.0.1:8772");
        for (name, value) in pins {
            builder = builder.header(*name, *value);
        }
        let mut req = builder
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#,
            ))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            54321,
        )));
        req
    }

    /// Unpinned requests and a whitespace-padded matching generation pin are
    /// admitted; the pin is trimmed once at ingress.
    #[tokio::test]
    async fn expected_identity_fence_admits_unpinned_and_trimmed_match() {
        let root = test_root("expected-identity-fence-match");
        let app = candidate_router(test_state(&root));
        for pins in [
            &[][..],
            &[(
                EXPECTED_RUNTIME_GENERATION_HEADER,
                " rust-caller-grant-proof\t",
            )][..],
        ] {
            let resp = app
                .clone()
                .oneshot(pinned_identity_ping(pins))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{pins:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Repeated, blank, or mismatched pins fail closed before dispatch with
    /// `runtime_identity_mismatch` / `not_delivered`.
    #[tokio::test]
    async fn expected_identity_fence_rejects_repeated_blank_and_mismatched_pins() {
        let root = test_root("expected-identity-fence-reject");
        let app = candidate_router(test_state(&root));
        let generation = "rust-caller-grant-proof";
        for pins in [
            &[
                (EXPECTED_RUNTIME_GENERATION_HEADER, generation),
                (EXPECTED_RUNTIME_GENERATION_HEADER, generation),
            ][..],
            &[(EXPECTED_INSTANCE_HEADER, "   ")][..],
            &[(EXPECTED_RUNTIME_GENERATION_HEADER, "")][..],
            &[(EXPECTED_RUNTIME_GENERATION_HEADER, "rust-other")][..],
        ] {
            let resp = app
                .clone()
                .oneshot(pinned_identity_ping(pins))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{pins:?}");
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["error"]["data"]["code"], "runtime_identity_mismatch");
            assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn trusted_webchat_grant_generation_fence_is_predispatch_and_tcp_cannot_opt_in() {
        let root = test_root("browser-grant-generation-fence");
        let tcp_state = test_state(&root.join("tcp"));
        let mut headers = HeaderMap::new();
        headers.insert(
            EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
            HeaderValue::from_static(
                r#"[{"endpoint_ref":"be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","provider":"chatgpt","account_ref":"br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]"#,
            ),
        );
        headers.insert(
            EDGE_EXPECTED_RUNTIME_GENERATION_HEADER,
            HeaderValue::from_static("rust-old"),
        );
        headers.insert(
            EDGE_WEBCHAT_AUTHORIZATION_HEADER,
            HeaderValue::from_static(
                r#"{"principal_ref":"connector:conn_auditconnector123","connector_id":"conn_auditconnector123","grant_generation":7}"#,
            ),
        );
        headers.insert(
            EDGE_BROWSER_CALLER_SESSION_HEADER,
            HeaderValue::from_static(
                r#"{"provider":"chatgpt","opaque_session_id":"openai-session-anon-123"}"#,
            ),
        );
        assert_eq!(
            trusted_edge_runtime_generation_fence(&tcp_state, &headers),
            Ok(()),
            "ordinary TCP cannot activate the trusted generation-fence path"
        );
        assert_eq!(
            trusted_edge_webchat_authorization(&tcp_state, &headers),
            Ok(None),
            "ordinary TCP cannot inject Connector authorization provenance"
        );
        assert_eq!(
            trusted_edge_browser_caller_session(&tcp_state, &headers),
            Ok(None),
            "ordinary TCP cannot inject host conversation correlation"
        );

        let mut trusted_state = test_state(&root.join("trusted"));
        trusted_state.trusted_extension_ipc = true;
        trusted_state.runtime_generation = Some("rust-new".to_owned());
        assert_eq!(
            trusted_edge_runtime_generation_fence(&trusted_state, &headers),
            Err(())
        );
        trusted_state.runtime_generation = Some("rust-old".to_owned());
        assert_eq!(
            trusted_edge_runtime_generation_fence(&trusted_state, &headers),
            Ok(())
        );
        let authorization = trusted_edge_webchat_authorization(&trusted_state, &headers)
            .unwrap()
            .expect("trusted Unix IPC may carry verified Connector provenance");
        assert_eq!(
            authorization.principal_ref,
            "connector:conn_auditconnector123"
        );
        assert_eq!(authorization.connector_id, "conn_auditconnector123");
        assert_eq!(authorization.grant_generation, 7);
        headers.insert(
            EDGE_WEBCHAT_AUTHORIZATION_HEADER,
            HeaderValue::from_static(
                r#"{"principal_ref":"connector:conn_auditconnector123","connector_id":"conn_auditconnector123","grant_generation":7,"platform_account":"grokbot-owner@example.com"}"#,
            ),
        );
        assert_eq!(
            trusted_edge_webchat_authorization(&trusted_state, &headers),
            Err(()),
            "the authorization wire stays three-field: a fourth field is rejected"
        );
        headers.insert(
            EDGE_WEBCHAT_AUTHORIZATION_HEADER,
            HeaderValue::from_static(
                r#"{"principal_ref":"connector:conn_auditconnector123","connector_id":"conn_auditconnector123","grant_generation":7}"#,
            ),
        );
        assert_eq!(
            trusted_edge_browser_caller_session(&trusted_state, &headers),
            Ok(Some(BrowserCallerSessionIdentity {
                provider: "chatgpt".to_owned(),
                opaque_session_id: "openai-session-anon-123".to_owned(),
            }))
        );
        headers.insert(
            EDGE_BROWSER_CALLER_SESSION_HEADER,
            HeaderValue::from_static(
                r#"{"provider":"gemini","opaque_session_id":"openai-session-anon-123"}"#,
            ),
        );
        assert_eq!(
            trusted_edge_browser_caller_session(&trusted_state, &headers),
            Err(()),
            "the OpenAI caller-session channel is provider-scoped and fail-closed"
        );
        headers.insert(
            EDGE_BROWSER_CALLER_SESSION_HEADER,
            HeaderValue::from_static(
                r#"{"provider":"chatgpt","opaque_session_id":"openai-session-anon-123"}"#,
            ),
        );
        headers.remove(EDGE_EXPECTED_RUNTIME_GENERATION_HEADER);
        assert_eq!(
            trusted_edge_runtime_generation_fence(&trusted_state, &headers),
            Err(()),
            "grant-bearing trusted IPC without a reserved generation fails closed"
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn page_assist_grant_header_is_trusted_ipc_only_and_shape_validated() {
        let root = test_root("page-assist-caller-grant-boundary");
        let tcp_state = test_state(&root.join("tcp"));
        let mut headers = HeaderMap::new();
        headers.insert(
            EDGE_PAGE_ASSIST_GRANTS_HEADER,
            HeaderValue::from_static(
                r#"[{"endpoint_ref":"be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"#,
            ),
        );
        assert_eq!(
            trusted_edge_page_assist_grants(&tcp_state, &headers),
            Ok(Vec::new()),
            "ordinary bearer-authenticated TCP cannot opt into Page Assist caller authority"
        );

        let mut trusted_state = test_state(&root.join("trusted"));
        trusted_state.trusted_extension_ipc = true;
        assert_eq!(
            trusted_edge_page_assist_grants(&trusted_state, &headers),
            Ok(vec![PageAssistCallerGrant {
                endpoint_ref: "be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_owned(),
            }])
        );

        headers.insert(
            EDGE_PAGE_ASSIST_GRANTS_HEADER,
            HeaderValue::from_static(
                r#"[{"endpoint_ref":"be_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","origin":"https://example.com"}]"#,
            ),
        );
        assert_eq!(
            trusted_edge_page_assist_grants(&trusted_state, &headers),
            Err(()),
            "reserved caller authority accepts only the exact endpoint_ref tuple"
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn workstation_bearer_does_not_become_webchat_control_grant() {
        let root = test_root("browser-caller-grant-boundary");
        let state = test_state(&root);
        let (endpoint_ref, account_ref, session_ref) = {
            let mut store = state.state_store.lock().unwrap();
            let endpoint = store
                .register_browser_endpoint(BrowserEndpointRegistrationInput {
                    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    profile_seed: "caller-grant-boundary-profile",
                    browser_family: "chrome",
                    extension_version: "0.1.90",
                    observed_at: 10,
                })
                .unwrap();
            store
                .observe_browser_provider(BrowserProviderObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    adapter_protocol_version: 1,
                    observation_generation: 7,
                    capabilities_json: r#"{"operations":["identity.inspect","session.inspect"]}"#,
                    observed_at: 11,
                })
                .unwrap();
            let account = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "account",
                    parent_ref: None,
                    native_identity: "native-account-hidden",
                    display_label: Some("Work"),
                    observation_generation: 7,
                    observed_at: 12,
                })
                .unwrap();
            let session = store
                .observe_browser_resource(BrowserResourceObservationInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    provider: "chatgpt",
                    kind: "session",
                    parent_ref: Some(&account.resource_ref),
                    native_identity: "native-session-hidden",
                    display_label: Some("Conversation"),
                    observation_generation: 7,
                    observed_at: 13,
                })
                .unwrap();
            store
                .set_browser_endpoint_consent(BrowserEndpointConsentInput {
                    endpoint_ref: &endpoint.endpoint_ref,
                    expected_revision: 0,
                    webchat_control_allowed: true,
                    tool_bridge_allowed: false,
                    tool_bridge_mutation_allowed: false,
                    observed_at: 14,
                })
                .unwrap();
            (
                endpoint.endpoint_ref,
                account.resource_ref,
                session.resource_ref,
            )
        };

        let grant_header = serde_json::to_string(&json!([{
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "account_ref": account_ref,
        }]))
        .unwrap();
        let body = json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"tools/call",
            "params":{
                "name":"herdr_call",
                "arguments":{
                    "method":"herdr_mcp.browser_session.inspect",
                    "params": serde_json::to_string(&json!({"session_ref": session_ref})).unwrap()
                }
            }
        });

        let mut extension_state = state.clone();
        extension_state.trusted_extension_ipc = true;
        let tcp = candidate_router(state);
        let spoofed_tcp = rpc_request(
            Method::POST,
            "/mcp",
            Some(body.clone()),
            &[(EDGE_WEBCHAT_CONTROL_GRANTS_HEADER, grant_header.as_str())],
        );
        let response = tcp.oneshot(spoofed_tcp).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(local["actuation_available"], false);
        assert_eq!(local["actuation_reason"], "caller_grant_missing");
        assert!(!local.to_string().contains("native-session-hidden"));

        let trusted = candidate_router(extension_state.clone());
        let trusted_request = rpc_request(
            Method::POST,
            "/mcp",
            Some(body.clone()),
            &[
                (EDGE_WEBCHAT_CONTROL_GRANTS_HEADER, grant_header.as_str()),
                (
                    EDGE_EXPECTED_RUNTIME_GENERATION_HEADER,
                    "rust-caller-grant-proof",
                ),
            ],
        );
        let response = trusted.oneshot(trusted_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(local["actuation_available"], true);
        assert!(local["actuation_reason"].is_null());
        assert!(!local.to_string().contains("native-session-hidden"));

        // A Page Assist row with a wildcard endpoint still reaches this runtime
        // from a pre-#713 Edge as the `*/*/*` tuple, and its wildcard endpoint
        // must never be treated as device-wide authority. Only the exact
        // endpoint grant above authorizes the call; the derived tuple (and a
        // grant for another concrete endpoint) authorize nothing.
        let derived_header = serde_json::to_string(&json!([
            {"endpoint_ref": "*", "provider": "*", "account_ref": "*"},
            {
                "endpoint_ref": "be_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "provider": "*",
                "account_ref": "*",
            },
        ]))
        .unwrap();
        let derived = candidate_router(extension_state);
        let derived_request = rpc_request(
            Method::POST,
            "/mcp",
            Some(body),
            &[
                (EDGE_WEBCHAT_CONTROL_GRANTS_HEADER, derived_header.as_str()),
                (
                    EDGE_EXPECTED_RUNTIME_GENERATION_HEADER,
                    "rust-caller-grant-proof",
                ),
            ],
        );
        let response = derived.oneshot(derived_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(
            local["actuation_available"], false,
            "a wildcard endpoint grant must not authorize a concrete endpoint"
        );
        assert_eq!(local["actuation_reason"], "caller_grant_missing");
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn trusted_extension_ipc_bypasses_bearer_but_tcp_state_does_not() {
        let root = test_root("extension-ipc-auth");
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        let request = || {
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        let tcp = candidate_router(test_state(&root.join("tcp")));
        let tcp_response = tcp.oneshot(request()).await.unwrap();
        assert_eq!(tcp_response.status(), StatusCode::UNAUTHORIZED);

        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let extension = candidate_router(extension_state);
        let extension_response = extension.oneshot(request()).await.unwrap();
        assert_eq!(extension_response.status(), StatusCode::OK);
        let bytes = extension_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["result"]["tools"].as_array().unwrap().len(), 18);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn push_state_projects_cache_into_legacy_extension_shape() {
        let cache = EventCache::from_snapshot_for_test(json!({
            "workspaces": [{"workspace_id":"w1","label":"alpha","roots":["/tmp/alpha"]}],
            "panes": [{"pane_id":"w1:p1","workspace_id":"w1"}],
            "agents": [{
                "agent":"pi","pane_id":"w1:p1","agent_status":"working",
                "workspace_id":"w1","cwd":"/tmp/alpha","state_change_seq":7
            }]
        }));
        let payload = push_state_payload(&cache);
        assert_eq!(payload["agents"][0]["name"], "w1:p1");
        assert_eq!(payload["agents"][0]["pane"], "w1:p1");
        assert_eq!(payload["agents"][0]["status"], "working");
        assert_eq!(payload["agents"][0]["workspace"], "w1");
        assert_eq!(payload["agents"][0]["seq"], 7);
        assert_eq!(payload["workspaces"][0]["id"], "w1");
        assert_eq!(payload["workspaces"][0]["label"], "alpha");
        assert_eq!(payload["workspaces"][0]["roots"], json!(["/tmp/alpha"]));
        assert_eq!(
            payload["workspaces"][0]["local_project_key"],
            json!("dir:/tmp/alpha")
        );
        assert_eq!(payload["panes"][0]["pane_id"], "w1:p1");
    }

    #[test]
    fn push_state_uses_declared_worktree_identity_without_filesystem_discovery() {
        let checkout = "/Users/test/Documents/herdr-mcp-not-present";
        let repo_root = "/Users/test/Documents/herdr-mcp";
        let repo_key = "/Users/test/Documents/herdr-mcp/.git";
        let cache = EventCache::from_snapshot_for_test(json!({
            "workspaces": [{
                "workspace_id": "w1",
                "label": "alpha",
                "worktree": {
                    "checkout_path": checkout,
                    "is_linked_worktree": true,
                    "repo_key": repo_key,
                    "repo_root": repo_root
                }
            }],
            "panes": [],
            "agents": []
        }));
        let payload = push_state_payload(&cache);
        assert_eq!(payload["workspaces"][0]["roots"], json!([checkout]));
        assert_eq!(
            payload["workspaces"][0]["local_project_key"],
            json!(format!("git:{repo_key}"))
        );
    }

    #[test]
    fn push_local_project_key_never_rediscovers_git_from_disk() {
        let root = test_root("push-project-key-no-fs");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let root_text = root.to_string_lossy().into_owned();
        assert_eq!(
            push_local_project_key(std::slice::from_ref(&root_text), &HashMap::new()),
            Some(format!("dir:{root_text}"))
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn push_transition_emits_only_new_work_and_working_to_settled() {
        let cache = Arc::new(EventCache::from_snapshot_for_test(json!({})));
        let cursor_rx = cache.subscribe_cursor();
        let browser_actuation = BrowserActuationBroker::default();
        let browser_actuation_rx = browser_actuation.subscribe_wake();
        let mut state = PushStreamState {
            cache,
            cursor_rx,
            browser_actuation_rx,
            cursor: 0,
            filters: PushFilters::default(),
            statuses: HashMap::new(),
            first: false,
            fenced: false,
            overload_retry: false,
            admission_pool: &HTTP_ADMISSION_POOL,
            admitted: crate::test_env::tui_backend_selection(),
            admitted_config: crate::test_env::pinned_tui_admission(
                &std::env::temp_dir().join(format!("herdr-push-pin-{}", std::process::id())),
            ),
            last_heartbeat: Instant::now(),
            browser_actuation,
            trusted_extension_ipc: false,
            browser_endpoint_ref: None,
            endpoint_registered: false,
            stream_id: 0,
            opened_at: Instant::now(),
        };
        let working = json!({
            "agent":"pi","pane":"w1:p1","status":"working","workspace":"w1"
        });
        let settled = json!({
            "agent":"pi","pane":"w1:p1","status":"done","workspace":"w1"
        });
        let mut body = String::new();
        append_push_transition(&mut state, &working, &mut body);
        assert!(body.contains("event: agent_working"));
        body.clear();
        append_push_transition(&mut state, &working, &mut body);
        assert!(
            body.is_empty(),
            "duplicate working state must not wake again"
        );
        append_push_transition(&mut state, &settled, &mut body);
        assert!(body.contains("event: agent_settled"));
        body.clear();
        append_push_transition(&mut state, &settled, &mut body);
        assert!(
            body.is_empty(),
            "duplicate settled state must not wake again"
        );
    }

    #[test]
    fn push_event_uses_event_specific_status_before_current_final_state() {
        let current = vec![json!({
            "name":"pi","pane":"w1:p1","status":"done","workspace":"w1"
        })];
        let event = json!({
            "at":"2026-08-25T10:00:00Z",
            "workspace_id":"w1",
            "pane_id":"w1:p1",
            "pane":{
                "agent":"pi","pane_id":"w1:p1","agent_status":"working",
                "workspace_id":"w1","state_change_seq":10
            }
        });
        let projected = push_agent_from_event(&event, &current).unwrap();
        assert_eq!(projected["status"], "working");
        assert_eq!(projected["seq"], 10);
    }

    #[tokio::test]
    async fn trusted_extension_push_routes_are_tokenless_but_tcp_remains_protected() {
        let root = test_root("push-auth");
        let snapshot = json!({
            "workspaces": [{"workspace_id":"w1","label":"alpha"}],
            "panes": [],
            "agents": []
        });
        let tcp = candidate_router(test_state_with_snapshot(
            &root.join("tcp"),
            snapshot.clone(),
        ));
        let tcp_request = Request::builder()
            .method(Method::GET)
            .uri("/push/state")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            tcp.oneshot(tcp_request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut extension_state = test_state_with_snapshot(&root.join("extension"), snapshot);
        extension_state.trusted_extension_ipc = true;
        let browser_actuation = extension_state.browser_actuation.clone();
        let extension = candidate_router(extension_state);
        let state_request = Request::builder()
            .method(Method::GET)
            .uri("/push/state")
            .body(Body::empty())
            .unwrap();
        let response = extension.clone().oneshot(state_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let endpoint_ref = issue_632_register_endpoint(extension.clone(), None).await;
        let events_request = Request::builder()
            .method(Method::GET)
            .uri(format!("/push/events?browser_endpoint_ref={endpoint_ref}"))
            .body(Body::empty())
            .unwrap();
        let response = extension.oneshot(events_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        let mut body = response.into_body();
        let frame = body.frame().await.unwrap().unwrap();
        let bytes = frame.into_data().unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("retry: 2000"));
        assert!(text.contains("event: hello"));
        assert!(text.contains("herdr-mcp-push/v1"));
        assert!(text.contains("\"boot_id\":"));
        assert!(browser_actuation.extension_live_for_endpoint(&endpoint_ref));
        std::fs::remove_dir_all(root).ok();
    }

    /// #632: open `/push/events` on the trusted extension route and return the
    /// first SSE frame text (the hello frame).
    async fn issue_632_open_push_stream(router: Router, endpoint_ref: &str) -> String {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("/push/events?browser_endpoint_ref={endpoint_ref}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = body.frame().await.unwrap().unwrap();
        String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
    }

    /// #629: registering an endpoint and opening/closing its `/push/events`
    /// stream appear in the lifecycle log with ids and durations only. The
    /// register input carries a `profile_seed`; it must never be logged.
    #[tokio::test]
    async fn browser_endpoint_lifecycle_log_records_register_and_stream_events() {
        let root = test_root("endpoint-lifecycle-log");
        let mut extension_state =
            test_state_with_snapshot(&root, json!({"workspaces": [], "panes": [], "agents": []}));
        extension_state.trusted_extension_ipc = true;
        let extension = candidate_router(extension_state);

        let profile_seed = "issue-629-lifecycle-profile-seed";
        let register_request = Request::builder()
            .method(Method::POST)
            .uri("/extension/browser/registry")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "operation": "endpoint.register",
                    "profile_seed": profile_seed,
                    "browser_family": "chrome",
                    "extension_version": "0.1.229",
                })
                .to_string(),
            ))
            .unwrap();
        let register_response = extension.clone().oneshot(register_request).await.unwrap();
        assert_eq!(register_response.status(), StatusCode::OK);
        let bytes = register_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let registered: Value = serde_json::from_slice(&bytes).unwrap();
        let endpoint_ref = registered["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        // Open the trusted extension stream and let the response body drop at
        // the end of this scope, which is the stream-close point.
        {
            let _hello = issue_632_open_push_stream(extension, &endpoint_ref).await;
        }

        let lines = actuation::endpoint_log_capture::take_for_endpoint(&endpoint_ref);
        let joined = lines.join("\n");
        assert!(
            joined.contains("event=register") && joined.contains("extension_version=0.1.229"),
            "register must be logged with the extension version: {joined}"
        );
        assert!(
            joined.contains("event=stream_open") && joined.contains("event=stream_close"),
            "both sides of the SSE stream must be logged: {joined}"
        );
        assert!(
            joined.contains("duration_ms=") && joined.contains("stream_id="),
            "the stream close must carry its duration: {joined}"
        );
        assert!(
            !joined.contains(profile_seed),
            "a profile seed must never be logged: {joined}"
        );
        for line in &lines {
            assert!(
                line.starts_with("herdr-mcp: browser endpoint event="),
                "{line}"
            );
            for needle in ["http", "://", "?", "page_ref", "title"] {
                assert!(
                    !line.contains(needle),
                    "lifecycle log line must stay content-free ({needle}): {line}"
                );
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// #632: register a browser endpoint through the real registry route and
    /// return its endpoint_ref. `observed_at` None = server clock.
    async fn issue_632_register_endpoint(router: Router, observed_at: Option<i64>) -> String {
        let mut payload = json!({
            "operation": "endpoint.register",
            "profile_seed": "issue-632-profile-seed",
            "browser_family": "chrome",
            "extension_version": "0.1.202",
        });
        if let Some(observed_at) = observed_at {
            payload["observed_at"] = json!(observed_at);
        }
        let request = Request::builder()
            .method(Method::POST)
            .uri("/extension/browser/registry")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{value}");
        value["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn issue_632_extension_state(name: &str) -> (std::path::PathBuf, AppState) {
        let root = test_root(name);
        let snapshot = json!({"workspaces": [], "panes": [], "agents": []});
        let mut state = test_state_with_snapshot(&root, snapshot);
        state.trusted_extension_ipc = true;
        (root, state)
    }

    #[tokio::test]
    async fn unregistered_endpoint_poll_only_stream_is_not_live() {
        let (root, state) = issue_632_extension_state("issue-632-unregistered");
        let broker = state.browser_actuation.clone();
        let router = candidate_router(state);
        let endpoint_ref = format!("bep_{}", "b".repeat(64));
        let hello = issue_632_open_push_stream(router, &endpoint_ref).await;
        assert!(hello.contains("event: hello"));
        assert!(
            !broker.extension_live_for_endpoint(&endpoint_ref),
            "an endpoint that only polls /push/events but is not registered must not be live"
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn registered_endpoint_poll_stream_is_live() {
        let (root, state) = issue_632_extension_state("issue-632-registered");
        let broker = state.browser_actuation.clone();
        let router = candidate_router(state);
        let endpoint_ref = issue_632_register_endpoint(router.clone(), None).await;
        let hello = issue_632_open_push_stream(router, &endpoint_ref).await;
        assert!(hello.contains("\"endpoint_registered\":true"), "{hello}");
        assert!(broker.extension_live_for_endpoint(&endpoint_ref));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn stale_observation_endpoint_is_not_live() {
        let (root, state) = issue_632_extension_state("issue-632-stale");
        let broker = state.browser_actuation.clone();
        let router = candidate_router(state);
        // Registered long before this runtime generation started (epoch 0):
        // the row exists in the persistent registry but was never re-observed.
        let endpoint_ref = issue_632_register_endpoint(router.clone(), Some(0)).await;
        let hello = issue_632_open_push_stream(router, &endpoint_ref).await;
        assert!(hello.contains("\"endpoint_registered\":false"), "{hello}");
        assert!(!broker.extension_live_for_endpoint(&endpoint_ref));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn mcp_activity_registry_is_bounded_and_returns_last_50_matches() {
        let activity = McpActivityRegistry::default();
        for index in 0..(MAX_MCP_ACTIVITY_RECORDS + 100) {
            activity.record(McpActivityRecord {
                at_ms: index as u64,
                tool: format!("tool-{index}"),
                call: None,
                user_agent: "openai-mcp/1.0".to_owned(),
                status: 200,
                transport: crate::observability::TRANSPORT_LOCAL,
                timing_ms: crate::observability::timing_ms(0, 0, 0),
                request_id: None,
            });
        }
        assert_eq!(activity.len(), MAX_MCP_ACTIVITY_RECORDS);
        let (count, tools) = activity.query(0, u64::MAX, "openai-mcp");
        assert_eq!(count, MAX_MCP_ACTIVITY_RECORDS);
        assert_eq!(tools.len(), MAX_MCP_ACTIVITY_RESULTS);
        assert_eq!(tools.first().unwrap().tool, "tool-2050");
        assert_eq!(tools.last().unwrap().tool, "tool-2099");
        assert_eq!(activity.query(0, u64::MAX, "other-agent").0, 0);
    }

    #[tokio::test]
    async fn tools_call_records_mcp_activity_and_query_matches_node_contract() {
        let root = test_root("mcp-activity");
        let app = candidate_router(test_state(&root));
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{"name":"herdr_methods","arguments":{}}
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let query = Request::builder()
            .method(Method::GET)
            .uri("/push/mcp-activity?since=0&ua=openai-mcp")
            .header(AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(query).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["tools"][0]["tool"], "herdr_methods");
        assert_eq!(payload["tools"][0]["ua"], "openai-mcp/1.0");
        assert_eq!(payload["tools"][0]["status"], 200);
        assert!(payload["since_ms"].as_u64().unwrap() > 0);
        assert_eq!(payload["ua_includes"], "openai-mcp");
        std::fs::remove_dir_all(root).ok();
    }

    // #936: `tools/call` re-resolves backend admission from process-global
    // env/config, so this test holds the same crate-wide env guard the
    // config-mutating tests use instead of observing their mutation window
    // mid-dispatch. `#[test]` plus a current-thread runtime keeps the guard
    // out of an `async fn` without suppressing a lint.
    #[test]
    fn herdr_call_local_skill_load_round_trips_through_rust_http_without_socket() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(
            herdr_call_local_skill_load_round_trips_through_rust_http_without_socket_body(),
        );
    }

    async fn herdr_call_local_skill_load_round_trips_through_rust_http_without_socket_body() {
        let root = test_root("local-skill-load");
        let app = candidate_router(test_state(&root));
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{
                    "name":"herdr_call",
                    "arguments":{
                        "method":"herdr_mcp.skill.load",
                        "params":"{\"ids\":[\"files-search\"]}"
                    }
                }
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(local["count"], 1);
        assert_eq!(local["skills"][0]["id"], "files-search");
        assert_eq!(local["skills"][0]["cache_hit"], false);
        assert_eq!(local["authorization"], "none");
        std::fs::remove_dir_all(root).ok();
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn herdr_call_continuity_resume_round_trips_through_rust_http_without_socket() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(
            herdr_call_continuity_resume_round_trips_through_rust_http_without_socket_body(),
        );
    }

    async fn herdr_call_continuity_resume_round_trips_through_rust_http_without_socket_body() {
        let root = test_root("local-continuity-resume");
        let state = test_state(&root);
        {
            let mut store = state.state_store.lock().unwrap();
            store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id: "hc:http-test",
                    conversation_id: "conv-http-test",
                    workspace_id: Some("w19"),
                    project_id: Some("project-http-test"),
                    title: Some("HTTP continuity test"),
                    message_id: "msg-http-user",
                    role: "user",
                    text: "continue from the persisted journal",
                    fingerprint: Some("fp-http-user"),
                    observed_at: 1700000000000,
                })
                .unwrap();
        }
        let app = candidate_router(state);
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{
                    "name":"herdr_call",
                    "arguments":{
                        "method":"continuity.resume",
                        "params":"{\"continuity_id\":\"hc:http-test\"}"
                    }
                }
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(local["continuity_id"], "hc:http-test");
        assert_eq!(local["turns"][0]["role"], "user");
        assert_eq!(
            local["turns"][0]["text"],
            "continue from the persisted journal"
        );
        assert!(
            local["instruction"]
                .as_str()
                .unwrap()
                .contains("Re-check live")
        );
        std::fs::remove_dir_all(root).ok();
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn herdr_call_continuity_search_round_trips_through_rust_http_without_socket() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(
            herdr_call_continuity_search_round_trips_through_rust_http_without_socket_body(),
        );
    }

    async fn herdr_call_continuity_search_round_trips_through_rust_http_without_socket_body() {
        let root = test_root("local-continuity-search");
        let state = test_state(&root);
        {
            let mut store = state.state_store.lock().unwrap();
            store
                .append_continuity_turn(ContinuityTurnInput {
                    continuity_id: "hc:http-search",
                    conversation_id: "conv-http-search",
                    workspace_id: Some("w19"),
                    project_id: Some("project-http-search"),
                    title: Some("HTTP continuity search"),
                    message_id: "msg-http-search-user",
                    role: "user",
                    text: "continue the persisted search chain",
                    fingerprint: Some("fp-http-search-user"),
                    observed_at: 1700000001000,
                })
                .unwrap();
        }
        let app = candidate_router(state);
        let request = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc":"2.0",
                "id":1,
                "method":"tools/call",
                "params":{
                    "name":"herdr_call",
                    "arguments":{
                        "method":"continuity.search",
                        "params":"{\"workspace_id\":\"w19\"}"
                    }
                }
            })),
            &[("user-agent", "openai-mcp/1.0")],
        );
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let local: Value = serde_json::from_str(text).unwrap();
        assert_eq!(local["ok"], true);
        assert_eq!(local["resolution"], "unique_exact");
        assert_eq!(local["auto_resume_safe"], true);
        assert_eq!(local["confirmation_required"], false);
        assert_eq!(local["candidates"][0]["continuity_id"], "hc:http-search");
        assert_eq!(local["candidates"][0]["workspace_ids"][0], "w19");
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn mcp_activity_bad_window_and_trusted_ipc_auth_match_push_contract() {
        let root = test_root("mcp-activity-auth");
        let tcp = candidate_router(test_state(&root.join("tcp")));
        let no_auth = Request::builder()
            .method(Method::GET)
            .uri("/push/mcp-activity?since=0")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            tcp.oneshot(no_auth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let mut extension_state = test_state(&root.join("extension"));
        extension_state.trusted_extension_ipc = true;
        let extension = candidate_router(extension_state);
        let bad = Request::builder()
            .method(Method::GET)
            .uri("/push/mcp-activity?since=20&until=10")
            .body(Body::empty())
            .unwrap();
        let response = extension.clone().oneshot(bad).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let good = Request::builder()
            .method(Method::GET)
            .uri("/push/mcp-activity?since=0")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            extension.oneshot(good).await.unwrap().status(),
            StatusCode::OK
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn handshake_uses_sse_when_client_accepts_it() {
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        assert!(wants_sse(&headers, &json!({"method": "initialize"})));
        assert!(wants_sse(&headers, &json!({"method": "tools/list"})));
        assert!(!wants_sse(&headers, &json!({"method": "tools/call"})));
    }

    #[test]
    fn openai_or_chatgpt_clients_are_stateless() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_static("openai-mcp/1.0.0"));
        assert!(is_stateless_client(&headers, None));

        let request = json!({
            "method": "initialize",
            "params": {"clientInfo": {"name": "ChatGPT"}}
        });
        assert!(is_stateless_client(&HeaderMap::new(), Some(&request)));

        let normal = json!({
            "method": "initialize",
            "params": {"clientInfo": {"name": "claude-desktop"}}
        });
        assert!(!is_stateless_client(&HeaderMap::new(), Some(&normal)));
    }

    #[test]
    fn session_registry_is_bounded_and_removable() {
        let sessions = SessionRegistry::default();
        let first = sessions.issue("boot-test").unwrap();
        assert!(sessions.contains_touch(&first));
        assert!(sessions.remove(&first));
        assert!(!sessions.contains_touch(&first));

        for _ in 0..=MAX_SESSIONS {
            sessions.issue("boot-test").unwrap();
        }
        assert!(sessions.len() <= MAX_SESSIONS);
    }

    #[test]
    fn openai_discover_keeps_sdk_wire_first_and_adds_future_probe_version() {
        let mut response = json!({
            "result": {"supportedVersions": [mcp::SDK_WIRE_PROTOCOL, "2025-06-18"]}
        });
        augment_openai_discover(&mut response);
        assert_eq!(
            response["result"]["supportedVersions"][0],
            mcp::SDK_WIRE_PROTOCOL
        );
        assert!(
            response["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == mcp::OPENAI_PROBE_PROTOCOL)
        );
    }

    #[tokio::test]
    async fn openai_discover_accepts_future_protocol_version_header() {
        let root = test_root("openai-discover-header");
        let app = candidate_router(test_state(&root));
        let discover = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "server/discover",
            "params": {}
        });
        let response = app
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(discover),
                &[
                    ("user-agent", "openai-mcp/1.0.0"),
                    ("mcp-protocol-version", mcp::OPENAI_PROBE_PROTOCOL),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            payload["result"]["supportedVersions"][0],
            mcp::SDK_WIRE_PROTOCOL
        );
        assert!(
            payload["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == mcp::OPENAI_PROBE_PROTOCOL)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn openai_tools_call_accepts_future_protocol_version_header() {
        let root = test_root("openai-call-header");
        let app = candidate_router(test_state(&root));
        let call = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {"name": "herdr_methods", "arguments": {"query": "ping"}}
        });
        let response = app
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(call),
                &[
                    ("user-agent", "openai-mcp/1.0.0"),
                    ("mcp-protocol-version", mcp::OPENAI_PROBE_PROTOCOL),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert!(payload.get("result").is_some());
        assert!(payload.get("error").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn router_matches_stateful_and_openai_session_contract() {
        let root = test_root("sessions");
        let app = candidate_router(test_state(&root));

        let response = app
            .clone()
            .oneshot(rpc_request(Method::GET, "/mcp", None, &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "stateful-test", "version": "1"}
            }
        });
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(initialize.clone()),
                &[],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        assert!(!session.is_empty());

        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list.clone()),
                &[("mcp-session-id", session.as_str())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Repeating initialize on a live stateful transport session must not
        // allocate a replacement session or poison the existing one.
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(initialize.clone()),
                &[("mcp-session-id", session.as_str())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());

        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list.clone()),
                &[("mcp-session-id", session.as_str())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list.clone()),
                &[
                    ("mcp-session-id", "stale"),
                    ("user-agent", "claude-connector/1.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], -32001);

        // A stale/failed session can recover by starting a fresh initialize
        // lifecycle without restarting the healthy runtime.
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(initialize.clone()),
                &[],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let retry_session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        assert_ne!(retry_session, session);
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::DELETE,
                "/mcp",
                None,
                &[("mcp-session-id", retry_session.as_str())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::GET,
                "/mcp",
                None,
                &[
                    ("mcp-session-id", "poison"),
                    ("user-agent", "openai-mcp/1.0.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        assert!(response.headers().get("mcp-session-id").is_none());
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "no-cache, no-transform"
        );
        let mut body = response.into_body();
        let frame = tokio::time::timeout(Duration::from_millis(100), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            frame.into_data().unwrap(),
            Bytes::from_static(b": connected\n\n")
        );

        let openai_initialize = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "ChatGPT", "version": "1"}
            }
        });
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(openai_initialize.clone()),
                &[
                    ("mcp-session-id", "poison"),
                    ("user-agent", "openai-mcp/1.0.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());

        // ChatGPT/OpenAI is explicitly stateless across repeated initialize
        // events, even if the client sends a stale transport-session header.
        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(openai_initialize),
                &[
                    ("mcp-session-id", "poison"),
                    ("user-agent", "openai-mcp/1.0.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());

        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list),
                &[
                    ("mcp-session-id", "poison"),
                    ("user-agent", "openai-mcp/1.0.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());

        let response = app
            .clone()
            .oneshot(rpc_request(
                Method::DELETE,
                "/mcp",
                None,
                &[("mcp-session-id", session.as_str())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn router_restart_fences_stateful_sid_but_openai_stays_stateless() {
        let first_root = test_root("restart-first");
        let first = candidate_router(test_state(&first_root));
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "stateful-restart-test", "version": "1"}
            }
        });
        let response = first
            .clone()
            .oneshot(rpc_request(Method::POST, "/mcp", Some(initialize), &[]))
            .await
            .unwrap();
        let stale_session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        drop(first);
        let _ = std::fs::remove_dir_all(first_root);

        let second_root = test_root("restart-second");
        let second = candidate_router(test_state(&second_root));
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
        let response = second
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list.clone()),
                &[
                    ("mcp-session-id", stale_session.as_str()),
                    ("user-agent", "claude-connector/1.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = second
            .clone()
            .oneshot(rpc_request(
                Method::POST,
                "/mcp",
                Some(list),
                &[
                    ("mcp-session-id", stale_session.as_str()),
                    ("user-agent", "openai-mcp/1.0.0"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("mcp-session-id").is_none());

        drop(second);
        let _ = std::fs::remove_dir_all(second_root);
    }

    #[tokio::test]
    async fn openai_sessionless_stress_mixes_handshake_list_and_calls_without_sessions() {
        let root = test_root("openai-stress");
        let state = test_state(&root);
        let sessions = state.sessions.clone();
        let app = candidate_router(state);
        for id in 0..50 {
            let requests = [
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("init-{id}"),
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "ChatGPT", "version": "test"}
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("list-{id}"),
                    "method": "tools/list",
                    "params": {}
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("discover-{id}"),
                    "method": "server/discover",
                    "params": {}
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("call-{id}"),
                    "method": "tools/call",
                    "params": {"name": "herdr_methods", "arguments": {"query": "agent"}}
                }),
            ];
            for request in requests {
                let response = app
                    .clone()
                    .oneshot(rpc_request(
                        Method::POST,
                        "/mcp",
                        Some(request),
                        &[
                            ("mcp-session-id", "poison"),
                            ("user-agent", "openai-mcp/1.0.0"),
                        ],
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert!(response.headers().get("mcp-session-id").is_none());
            }
        }
        assert_eq!(sessions.len(), 0);

        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn constant_time_compare_requires_equal_content_and_length() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    /// Minimal scripted Herdr socket: one JSON-RPC request per connection,
    /// each answered with the next scripted response (id mirrored). Same wire
    /// contract as the prompt.rs dispatch tests. Every received request is
    /// recorded so tests can assert what actually reached the Herdr socket.
    fn spawn_scripted_herdr_socket(
        responses: Vec<Value>,
    ) -> (
        PathBuf,
        crate::test_env::TempUnixSocketGuard,
        Arc<Mutex<Vec<Value>>>,
    ) {
        use std::io::{BufRead, BufReader, Write};

        static SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);
        let unique = SOCKET_SEQ.fetch_add(1, Ordering::SeqCst);

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;

            // Keep the socket path short: unix domain socket paths are bounded by
            // SUN_LEN on some platforms.
            let socket = env::temp_dir().join(format!(
                "herdr-mcp-h2w-{}-{unique}.sock",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&socket);
            let guard = crate::test_env::TempUnixSocketGuard::file(&socket);
            let listener = UnixListener::bind(&socket).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = requests.clone();
            std::thread::spawn(move || {
                for response in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    recorded.lock().unwrap().push(request.clone());
                    writeln!(
                        stream,
                        "{}",
                        json!({"id": request["id"], "result": response})
                    )
                    .unwrap();
                }
            });
            (socket, guard, requests)
        }

        #[cfg(windows)]
        {
            use interprocess::local_socket::{GenericNamespaced, ListenerOptions, prelude::*};

            let pipe_name = format!("herdr-mcp-h2w-{}-{unique}", std::process::id());
            let socket = PathBuf::from(&pipe_name);
            let guard = crate::test_env::TempUnixSocketGuard::file(&socket);
            let listener = ListenerOptions::new()
                .name(pipe_name.to_ns_name::<GenericNamespaced>().unwrap())
                .create_sync()
                .unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = requests.clone();
            std::thread::spawn(move || {
                for response in responses {
                    let mut stream = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&mut stream).read_line(&mut line).unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    recorded.lock().unwrap().push(request.clone());
                    writeln!(
                        stream,
                        "{}",
                        json!({"id": request["id"], "result": response})
                    )
                    .unwrap();
                }
            });
            (socket, guard, requests)
        }
    }

    /// Production-shaped AppState for dispatch tests: the durable task
    /// ledger shares the browser registry's StateStore, exactly like the
    /// managed runtime wires `PromptRegistry::with_runtime`.
    fn dispatch_test_state(root: &std::path::Path, socket: &std::path::Path) -> AppState {
        dispatch_test_state_with_snapshot(
            root,
            socket,
            json!({
                "panes": [],
                "agents": [],
                "workspaces": []
            }),
        )
    }

    /// Same production-shaped state with a seeded live snapshot, so a dispatch
    /// test can prove managed-root and layout facts without a real workstation.
    fn dispatch_test_state_with_snapshot(
        root: &std::path::Path,
        socket: &std::path::Path,
        snapshot: Value,
    ) -> AppState {
        let mut state = test_state(root);
        state.client = HerdrClient::new(socket.to_owned());
        let cache = Arc::new(EventCache::from_snapshot_for_test(snapshot));
        state.cache = cache.clone();
        state.prompt =
            PromptRegistry::with_runtime(state.state_store.clone(), cache, state.client.clone());
        state
    }

    fn registry_request(payload: Value) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri("/extension/browser/registry")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    }

    /// Registers one ChatGPT endpoint (endpoint + provider + account) through
    /// the trusted extension registry route.
    async fn register_chatgpt_endpoint(
        app: axum::Router,
        label: &str,
        observed_at: i64,
    ) -> (axum::Router, String, String, String) {
        let profile_seed = format!("extension-profile-seed-{label}");
        let register = json!({
            "operation": "endpoint.register",
            "profile_seed": profile_seed,
            "browser_family": "chrome",
            "extension_version": "0.1.236",
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(register))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        let endpoint_ref = result["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let provider = json!({
            "operation": "provider.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "adapter_protocol_version": 1,
            "observation_generation": 1,
            "capabilities": {"operations": ["identity.inspect", "space.list"]},
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(provider))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let account = json!({
            "operation": "resource.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "account",
            "native_identity": format!("native-account-{label}"),
            "display_label": "Work",
            "observation_generation": 1,
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(account))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        let account_ref = result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        (app, profile_seed, endpoint_ref, account_ref)
    }

    /// Observes one ChatGPT session with its exact source turn on an already
    /// registered endpoint/account, so a webchat_control grant on that
    /// endpoint covers every session registered here.
    async fn observe_chatgpt_session_source_turn(
        app: axum::Router,
        profile_seed: &str,
        endpoint_ref: &str,
        account_ref: &str,
        label: &str,
        user_text: &str,
        observed_at: i64,
    ) -> (axum::Router, String) {
        let canonical_url = format!("https://chatgpt.com/c/dispatch-{label}");
        let session = json!({
            "operation": "resource.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "session",
            "parent_ref": account_ref,
            "native_identity": format!("dispatch-session-{label}"),
            "display_label": null,
            "canonical_url": canonical_url,
            "observation_generation": 1,
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(session))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        let session_ref = result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": canonical_url,
            "user_text": user_text,
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(source_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["session_ref"], session_ref);
        (app, session_ref)
    }

    /// Registers one ChatGPT account generation on an already registered
    /// endpoint, then observes one space and every `(native_identity,
    /// canonical_url)` session inside it. Repeating this for a second account
    /// on the same endpoint is exactly what an account identity switch does:
    /// the same Project conversations come back under a new account-scoped
    /// space at a new observation generation while the previous rows stay.
    async fn observe_chatgpt_account_generation(
        app: axum::Router,
        profile_seed: &str,
        endpoint_ref: &str,
        label: &str,
        generation: i64,
        sessions: &[(&str, &str)],
        observed_at: i64,
    ) -> (axum::Router, String, Vec<String>) {
        let account = json!({
            "operation": "resource.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "account",
            "native_identity": format!("native-account-{label}"),
            "display_label": "Work",
            "observation_generation": generation,
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(account))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        let account_ref = result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let space = json!({
            "operation": "resource.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "kind": "space",
            "parent_ref": account_ref,
            "native_identity": format!("native-space-{label}"),
            "display_label": "Project",
            "canonical_url": format!("https://chatgpt.com/g/g-p-{label}"),
            "observation_generation": generation,
            "observed_at": observed_at
        });
        let response = app.clone().oneshot(registry_request(space)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        let space_ref = result["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let app = app;
        let mut session_refs = Vec::new();
        for (native_identity, canonical_url) in sessions {
            let session = json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "session",
                "parent_ref": space_ref,
                "native_identity": native_identity,
                "display_label": null,
                "canonical_url": canonical_url,
                "observation_generation": generation,
                "observed_at": observed_at
            });
            let response = app
                .clone()
                .oneshot(registry_request(session))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let result: Value = serde_json::from_slice(&body).unwrap();
            session_refs.push(
                result["resource"]["resource_ref"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        (app, account_ref, session_refs)
    }

    async fn observe_chatgpt_provider_generation(
        app: axum::Router,
        profile_seed: &str,
        endpoint_ref: &str,
        generation: i64,
        observed_at: i64,
    ) -> axum::Router {
        let provider = json!({
            "operation": "provider.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "adapter_protocol_version": 1,
            "observation_generation": generation,
            "capabilities": {"operations": ["identity.inspect", "space.list"]},
            "observed_at": observed_at
        });
        let response = app
            .clone()
            .oneshot(registry_request(provider))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        app
    }

    #[tokio::test]
    async fn source_turn_observe_resolves_the_current_generation_session_after_an_account_switch() {
        // Regression: one canonical ChatGPT conversation URL legitimately holds
        // both the historical session and the session re-registered after an
        // account identity change on the same endpoint. A user turn captured on
        // the live page must still register against the current session instead
        // of being refused as browser_canonical_url_ambiguous.
        const SHARED_URL: &str =
            "https://chatgpt.com/g/g-p-source-turn/c/6adafccc-88a4-83e9-9917-968bae77e514";
        let root = test_root("source-turn-current-generation");
        let mut extension_state = test_state(&root);
        extension_state.trusted_extension_ipc = true;
        extension_state.local_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned());
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);

        let (app, profile_seed, endpoint_ref, _account_a_ref) =
            register_chatgpt_endpoint(app, "source-turn-generation", 2001).await;
        let (app, _account_ref, session_a_refs) = observe_chatgpt_account_generation(
            app,
            &profile_seed,
            &endpoint_ref,
            "source-turn-account-a",
            1,
            &[("source-turn-session-a", SHARED_URL)],
            2002,
        )
        .await;
        let session_a_ref = session_a_refs[0].clone();

        // The turn captured before the identity change belongs to the session
        // that was current at generation 1.
        let source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "归档当前对话",
            "observed_at": 2003
        });
        let response = app
            .clone()
            .oneshot(registry_request(source_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["session_ref"], session_a_ref);
        assert_eq!(result["expected_generation"], 1);

        // Account identity change: a new provider generation, then the same
        // Project/conversation re-registered under a new account-scoped space on
        // the same endpoint. The generation-1 resource row is left untouched; its
        // canonical URL locator is disposable and is retired once the current
        // generation is observed for that URL.
        let app =
            observe_chatgpt_provider_generation(app, &profile_seed, &endpoint_ref, 2, 2004).await;
        let (app, _account_b_ref, session_b_refs) = observe_chatgpt_account_generation(
            app,
            &profile_seed,
            &endpoint_ref,
            "source-turn-account-b",
            2,
            &[("source-turn-session-b", SHARED_URL)],
            2005,
        )
        .await;
        let session_b_ref = session_b_refs[0].clone();
        assert_ne!(session_a_ref, session_b_ref);
        {
            let guard = store.lock().unwrap();
            // A stale-generation registration can never be the page the user is
            // looking at, so its locator stops participating in canonical URL
            // resolution instead of making every lookup fail closed forever.
            assert!(
                guard
                    .browser_resource_locator(&session_a_ref)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                guard
                    .browser_resource(&session_a_ref)
                    .unwrap()
                    .unwrap()
                    .kind,
                "session",
                "only the disposable locator is retired, never the session row"
            );
            assert_eq!(
                guard
                    .browser_resource_locator(&session_b_ref)
                    .unwrap()
                    .unwrap()
                    .canonical_url,
                SHARED_URL
            );
            // The strict global lookup used by archive.claim resolves the URL the
            // user is actually on. Fail-closed ambiguity is still enforced when
            // two *current* sessions share a URL (see
            // source_turn_observe_stays_ambiguous_for_two_current_generation_sessions).
            assert_eq!(
                guard
                    .browser_session_ref_for_canonical_url(SHARED_URL)
                    .unwrap()
                    .as_deref(),
                Some(session_b_ref.as_str())
            );
        }

        let source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "总结今天的改动",
            "observed_at": 2006
        });
        let response = app
            .clone()
            .oneshot(registry_request(source_turn))
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "a page-captured turn must register on the current-generation session: {result}"
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["session_ref"], session_b_ref);
        assert_eq!(result["expected_generation"], 2);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&mcp::source_turn_sha256("总结今天的改动"), 2007)
                .unwrap(),
            (session_b_ref.clone(), 2)
        );
        assert!(
            !result.to_string().contains("总结今天的改动"),
            "the trusted IPC response must not echo user plaintext"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn source_turn_observe_stays_ambiguous_for_two_current_generation_sessions() {
        // Two sessions that are both current for the same canonical URL cannot be
        // told apart, so the scoped lookup must stay fail-closed instead of
        // picking either one by recency or generation size.
        const SHARED_URL: &str = "https://chatgpt.com/c/source-turn-two-current";
        let root = test_root("source-turn-two-current");
        let mut extension_state = test_state(&root);
        extension_state.trusted_extension_ipc = true;
        extension_state.local_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned());
        let store = extension_state.state_store.clone();
        let app = candidate_router(extension_state);

        let (app, profile_seed, endpoint_ref, _account_ref) =
            register_chatgpt_endpoint(app, "source-turn-two-current", 3001).await;
        let (app, _account_ref, session_refs) = observe_chatgpt_account_generation(
            app,
            &profile_seed,
            &endpoint_ref,
            "source-turn-two-current",
            1,
            &[
                ("source-turn-two-current-a", SHARED_URL),
                ("source-turn-two-current-b", SHARED_URL),
            ],
            3002,
        )
        .await;
        assert_eq!(session_refs.len(), 2);

        let source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "归档当前对话",
            "observed_at": 3003
        });
        let response = app
            .clone()
            .oneshot(registry_request(source_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_canonical_url_ambiguous");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&mcp::source_turn_sha256("归档当前对话"), 3004),
            Err("browser_current_turn_not_found".to_owned())
        );

        // #734: scoping the lookup to the observing endpoint cannot disambiguate
        // two sessions that are both current on that same endpoint either.
        let scoped_source_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "归档当前对话",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "observed_at": 3005
        });
        let response = app
            .clone()
            .oneshot(registry_request(scoped_source_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_canonical_url_ambiguous");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn source_turn_observe_resolves_within_the_observing_endpoint_after_device_reenrollment()
    {
        // #734: a device re-enrollment leaves the retired device_id's endpoint and
        // its session locator in place. Both endpoints then hold a *current*
        // locator for the same canonical URL, so the global lookup is ambiguous
        // forever and every source turn for that conversation is dropped. The
        // turn is reported by the live endpoint, so the lookup resolves inside
        // that endpoint instead of failing closed.
        const SHARED_URL: &str = "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978/c/6adafccc-88a4-83e9-9917-968bae77e514";
        const RETIRED_ONLY_URL: &str = "https://chatgpt.com/c/source-turn-retired-only";
        const RETIRED_DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const LIVE_DEVICE: &str = "dev_01M1BDHFQJ7Q2V6R7Z9T4Y5W3X";
        let root = test_root("source-turn-observing-endpoint");
        let mut retired_state = test_state(&root);
        retired_state.trusted_extension_ipc = true;
        retired_state.local_device_id = Some(RETIRED_DEVICE.to_owned());
        let store = retired_state.state_store.clone();
        let retired_router = candidate_router(retired_state.clone());
        let (retired_router, retired_seed, retired_endpoint_ref, _account) =
            register_chatgpt_endpoint(retired_router, "source-turn-retired-device", 4001).await;
        let (retired_router, _account_ref, retired_sessions) = observe_chatgpt_account_generation(
            retired_router,
            &retired_seed,
            &retired_endpoint_ref,
            "source-turn-retired-device",
            1,
            &[("source-turn-retired-session", SHARED_URL)],
            4002,
        )
        .await;
        let retired_session_ref = retired_sessions[0].clone();
        // A conversation only the retired endpoint ever observed: the live
        // endpoint has no in-scope session for it, which must keep resolving
        // through the unchanged global lookup.
        let (_retired_router, _account_ref, retired_only_sessions) =
            observe_chatgpt_account_generation(
                retired_router,
                &retired_seed,
                &retired_endpoint_ref,
                "source-turn-retired-only",
                1,
                &[("source-turn-retired-only-session", RETIRED_ONLY_URL)],
                4003,
            )
            .await;
        let retired_only_session_ref = retired_only_sessions[0].clone();

        // Re-enrollment: the same workstation now reports another device_id, so
        // the live extension registers an endpoint that leaves the retired
        // endpoint, its locators and its sessions untouched.
        let live_router = candidate_router(AppState {
            local_device_id: Some(LIVE_DEVICE.to_owned()),
            ..retired_state.clone()
        });
        let (live_router, live_seed, live_endpoint_ref, _account) =
            register_chatgpt_endpoint(live_router, "source-turn-live-device", 4004).await;
        assert_ne!(live_endpoint_ref, retired_endpoint_ref);
        let (live_router, _account_ref, live_sessions) = observe_chatgpt_account_generation(
            live_router,
            &live_seed,
            &live_endpoint_ref,
            "source-turn-live-device",
            1,
            &[("source-turn-live-session", SHARED_URL)],
            4005,
        )
        .await;
        let live_session_ref = live_sessions[0].clone();
        assert_ne!(live_session_ref, retired_session_ref);
        {
            let guard = store.lock().unwrap();
            // Both locators are current for their own endpoint: nothing expired
            // or retired them, which is exactly the #734 state.
            assert!(
                guard
                    .browser_resource_locator(&retired_session_ref)
                    .unwrap()
                    .is_some()
            );
            assert!(
                guard
                    .browser_resource_locator(&live_session_ref)
                    .unwrap()
                    .is_some()
            );
            // The global lookups keep their existing fail-closed contract, so
            // archive, dispatch and source-anchored create are untouched.
            assert_eq!(
                guard.browser_current_generation_source_session_ref(SHARED_URL),
                Err("browser_canonical_url_ambiguous".to_owned())
            );
            assert_eq!(
                guard.browser_session_ref_for_canonical_url(SHARED_URL),
                Err("browser_canonical_url_ambiguous".to_owned())
            );
        }

        // The live endpoint's own turn resolves inside the live endpoint.
        let live_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "归档重新注册后的对话",
            "profile_seed": live_seed,
            "endpoint_ref": live_endpoint_ref,
            "observed_at": 4006
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(live_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["session_ref"], live_session_ref);
        let live_turn_sha = mcp::source_turn_sha256("归档重新注册后的对话");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&live_turn_sha, 4007)
                .unwrap(),
            (live_session_ref.clone(), 1)
        );

        // The same payload without endpoint context keeps the previous global
        // contract, including the ambiguity the issue is about.
        let unprovenanced_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "没有端点上下文的回合",
            "observed_at": 4008
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(unprovenanced_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_canonical_url_ambiguous");
        assert_eq!(
            store.lock().unwrap().resolve_browser_source_turn(
                &mcp::source_turn_sha256("没有端点上下文的回合"),
                4009
            ),
            Err("browser_current_turn_not_found".to_owned())
        );

        // A ref that is not the endpoint of this device+profile is never used as
        // the scope: the turn cannot be retargeted to the retired endpoint.
        let foreign_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "伪造端点回合",
            "profile_seed": live_seed,
            "endpoint_ref": retired_endpoint_ref,
            "observed_at": 4010
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(foreign_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_endpoint_ref_mismatch");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&mcp::source_turn_sha256("伪造端点回合"), 4011),
            Err("browser_current_turn_not_found".to_owned())
        );

        // Without a profile seed a reported ref is only accepted when the
        // endpoint row is owned by this runtime's current device identity.
        let retired_only_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "退役设备端点回合",
            "endpoint_ref": retired_endpoint_ref,
            "observed_at": 4012
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(retired_only_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["code"], "browser_endpoint_ref_mismatch");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(&mcp::source_turn_sha256("退役设备端点回合"), 4013),
            Err("browser_current_turn_not_found".to_owned())
        );
        let own_ref_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": SHARED_URL,
            "user_text": "本设备端点回合",
            "endpoint_ref": live_endpoint_ref,
            "observed_at": 4014
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(own_ref_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["session_ref"], live_session_ref);

        // Zero in-scope sessions falls back to the unchanged global lookup.
        let fallback_turn = json!({
            "operation": "source_turn.observe",
            "canonical_url": RETIRED_ONLY_URL,
            "user_text": "只在退役端点观测过的对话",
            "profile_seed": live_seed,
            "endpoint_ref": live_endpoint_ref,
            "observed_at": 4015
        });
        let response = live_router
            .clone()
            .oneshot(registry_request(fallback_turn))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["session_ref"], retired_only_session_ref);

        let _ = std::fs::remove_dir_all(root);
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn reparented_conversation_in_one_generation_observes_and_binds() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(reparented_conversation_in_one_generation_observes_and_binds_body());
    }

    async fn reparented_conversation_in_one_generation_observes_and_binds_body() {
        // #740: the same conversation is first observed under a Project space
        // (inferred from a transient sidebar label) and then under the
        // account, both in generation 1. The newer parent must win so the
        // canonical URL resolves to exactly one session and dispatch binds.
        const URL: &str = "https://chatgpt.com/c/reparented-740";
        let root = test_root("reparented-740");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "reparent", now).await;
        let post = |app: axum::Router, payload: Value| async move {
            let response = app.oneshot(registry_request(payload)).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        };
        let (status, space) = post(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "space",
                "parent_ref": account_ref,
                "native_identity": "native-space-herdr-mcp",
                "display_label": "herdr-mcp",
                "canonical_url": "https://chatgpt.com/g/g-p-reparent",
                "observation_generation": 1,
                "observed_at": now
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let space_ref = space["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let observe_session = |parent: String, at: i64| {
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "session",
                "parent_ref": parent,
                "native_identity": "conversation-reparented-740",
                "display_label": null,
                "canonical_url": URL,
                "observation_generation": 1,
                "observed_at": at
            })
        };
        let (status, under_space) = post(app.clone(), observe_session(space_ref, now)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, under_account) =
            post(app.clone(), observe_session(account_ref.clone(), now + 1)).await;
        assert_eq!(status, StatusCode::OK);
        let space_session = under_space["resource"]["resource_ref"].as_str().unwrap();
        let account_session = under_account["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(
            space_session, account_session,
            "two parent-scoped rows exist"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .browser_current_generation_source_session_ref(URL)
                .unwrap(),
            Some(account_session.clone())
        );

        let (status, observed) = post(
            app.clone(),
            json!({
                "operation": "source_turn.observe",
                "canonical_url": URL,
                "user_text": "herdr-mcp 回复 OK",
                "observed_at": now + 2
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["session_ref"], account_session);

        let headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_Reparent740",
                    "connector_id": "conn_Reparent740",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-reparent-740"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let result = webchat_tool_call(
            app,
            &headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "reply OK",
                "idempotency_key": "dispatch-reparent-740",
                "current_user_message": "herdr-mcp 回复 OK",
            }),
        )
        .await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["parent_session"], json!({"bound": true}));
        assert_eq!(result["task"]["parent_session_ref"], account_session);
        let _ = std::fs::remove_dir_all(root);
    }

    /// user keeps 接力 for a dispatched conversation | Given a ChatGPT
    /// conversation bound to a live Herdr workspace only through
    /// `agent.task.dispatch` (no explicit HUD/panel bind) | When the same
    /// conversation is dispatched twice and a journal turn uses the canonical
    /// conversation URL | Then the Runtime owns exactly one durable continuity
    /// chain that `/extension/continuity/resolve` finds by provider conversation
    /// id, and every later turn canonicalizes onto it.
    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn dispatch_bind_attaches_one_durable_continuity_chain() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(dispatch_bind_attaches_one_durable_continuity_chain_body());
    }

    async fn dispatch_bind_attaches_one_durable_continuity_chain_body() {
        let root = test_root("dispatch-auto-continuity");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 6}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 7}}}),
        ]);
        let mut state = dispatch_test_state_with_snapshot(
            &root,
            &socket,
            json!({
                "workspaces": [{"workspace_id": "w1", "label": "auto-continuity"}],
                "panes": [{
                    "pane_id": "w1:p1",
                    "workspace_id": "w1",
                    "agent_status": "idle",
                }],
                "agents": [],
            }),
        );
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, seed, endpoint, account) =
            register_chatgpt_endpoint(app, "autocontinuity", now).await;
        let user_text = "把这条任务派给 MBP 上的 pi";
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "autocontinuity",
            user_text,
            now,
        )
        .await;
        let headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_AutoContinuity",
                    "connector_id": "conn_AutoContinuity",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-auto-continuity"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let dispatch = |app: axum::Router,
                        headers: Vec<(&'static str, String)>,
                        key: &'static str| async move {
            webchat_tool_call(
                app,
                &headers,
                "herdr_mcp.agent.task.dispatch",
                json!({
                    "target": "w1:p1",
                    "text": "do the work",
                    "idempotency_key": key,
                    "current_user_message": "把这条任务派给 MBP 上的 pi",
                }),
            )
            .await
        };
        let first = dispatch(app.clone(), headers.clone(), "dispatch-auto-continuity-1").await;
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["parent_session"], json!({"bound": true}), "{first}");
        assert_eq!(first["task"]["parent_session_ref"], session_ref.as_str());
        assert_eq!(first["task"]["workspace_id"], "w1");

        let conversation_url = "https://chatgpt.com/c/dispatch-autocontinuity";
        let conversation_id = "dispatch-autocontinuity";
        let continuity_id = store
            .lock()
            .unwrap()
            .continuity_for_conversation(conversation_id)
            .unwrap()
            .expect("a dispatch bind must own a durable continuity chain");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_for_conversation(conversation_url)
                .unwrap(),
            Some(continuity_id.clone()),
            "the canonical conversation URL reaches the same chain"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_for_provider_session("chatgpt", &session_ref)
                .unwrap(),
            Some(continuity_id.clone())
        );

        // The exact endpoint #812 gates 接力 on now answers for this
        // conversation, which used to be `continuity_not_found`.
        let resolve = |app: axum::Router| async move {
            let request = Request::builder()
                .method(Method::POST)
                .uri("/extension/continuity/resolve")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"conversation_id": "dispatch-autocontinuity"}).to_string(),
                ))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        };
        let (status, resolved) = resolve(app.clone()).await;
        assert_eq!(status, StatusCode::OK, "{resolved}");
        assert_eq!(resolved["continuity_id"], continuity_id.as_str());

        // A repeated dispatch of the same conversation must not fork the chain.
        let second = dispatch(app.clone(), headers, "dispatch-auto-continuity-2").await;
        assert_eq!(second["ok"], true, "{second}");
        assert_eq!(second["parent_session"], json!({"bound": true}), "{second}");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_candidates(20)
                .unwrap()
                .len(),
            1,
            "a repeat dispatch reuses the same chain"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_for_conversation(conversation_id)
                .unwrap(),
            Some(continuity_id.clone())
        );

        // The turns the extension journals after the bind land on that chain, so
        // a handoff has content. The canonical URL identity canonicalizes onto
        // the same chain instead of creating a second one.
        let turn_request = Request::builder()
            .method(Method::POST)
            .uri("/extension/continuity/turn")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "continuity_id": "hc:localjournal:",
                    "conversation_id": conversation_url,
                    "workspace_id": "w1",
                    "session_ref": session_ref,
                    "message_id": "journal-turn-1",
                    "role": "user",
                    "text": user_text,
                    "observed_at": now + 10
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(turn_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let journaled: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(journaled["continuity_id"], continuity_id.as_str());
        assert_eq!(journaled["canonicalized"], true);
        let resume = store
            .lock()
            .unwrap()
            .continuity_resume(&continuity_id, 8)
            .unwrap()
            .expect("chain stays durable");
        assert_eq!(resume.turns.len(), 1);
        assert_eq!(resume.turns[0].text, user_text);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_candidates(20)
                .unwrap()
                .len(),
            1,
            "journaling must not fork the chain"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn reparented_conversation_with_prior_source_turn_stays_unambiguous() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(reparented_conversation_with_prior_source_turn_stays_unambiguous_body());
    }

    async fn reparented_conversation_with_prior_source_turn_stays_unambiguous_body() {
        // #740 follow-up (Codex review): the conversation's turn is already
        // observed under the Project-space parent before it is re-observed
        // under the account. Retiring the old locator must also retire its
        // source-turn row, or the same digest stays on two sessions and
        // resolution reports ambiguity until the old row expires.
        const URL: &str = "https://chatgpt.com/c/reparented-prior-740";
        let root = test_root("reparented-prior-740");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "reparentprior", now).await;
        let post = |app: axum::Router, payload: Value| async move {
            let response = app.oneshot(registry_request(payload)).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        };
        let (status, space) = post(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "space",
                "parent_ref": account_ref,
                "native_identity": "native-space-herdr-mcp",
                "display_label": "herdr-mcp",
                "canonical_url": "https://chatgpt.com/g/g-p-reparentprior",
                "observation_generation": 1,
                "observed_at": now
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let space_ref = space["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let observe_session = |parent: String, at: i64| {
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "session",
                "parent_ref": parent,
                "native_identity": "conversation-reparented-prior-740",
                "display_label": null,
                "canonical_url": URL,
                "observation_generation": 1,
                "observed_at": at
            })
        };
        let (status, under_space) = post(app.clone(), observe_session(space_ref, now)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, observed_early) = post(
            app.clone(),
            json!({
                "operation": "source_turn.observe",
                "canonical_url": URL,
                "user_text": "herdr-mcp 回复 OK",
                "observed_at": now
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{observed_early}");
        assert_eq!(
            observed_early["session_ref"],
            under_space["resource"]["resource_ref"]
        );
        let (status, under_account) =
            post(app.clone(), observe_session(account_ref.clone(), now + 1)).await;
        assert_eq!(status, StatusCode::OK);
        let space_session = under_space["resource"]["resource_ref"].as_str().unwrap();
        let account_session = under_account["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(
            space_session, account_session,
            "two parent-scoped rows exist"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .browser_current_generation_source_session_ref(URL)
                .unwrap(),
            Some(account_session.clone())
        );

        let (status, observed) = post(
            app.clone(),
            json!({
                "operation": "source_turn.observe",
                "canonical_url": URL,
                "user_text": "herdr-mcp 回复 OK",
                "observed_at": now + 2
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{observed}");
        assert_eq!(observed["session_ref"], account_session);

        let headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_ReparentPrior740",
                    "connector_id": "conn_ReparentPrior740",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-reparent-740"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let result = webchat_tool_call(
            app,
            &headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "reply OK",
                "idempotency_key": "dispatch-reparent-prior-740",
                "current_user_message": "herdr-mcp 回复 OK",
            }),
        )
        .await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["parent_session"], json!({"bound": true}));
        assert_eq!(result["task"]["parent_session_ref"], account_session);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn webchat_tool_call(
        app: axum::Router,
        headers: &[(&str, String)],
        method: &str,
        params: Value,
    ) -> Value {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(AUTHORIZATION, "Bearer test-token")
            .header(CONTENT_TYPE, "application/json")
            .header("user-agent", "openai-mcp/1.0.0");
        for (name, value) in headers {
            builder = builder.header(*name, value.as_str());
        }
        let request = builder
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {"name": "herdr_call", "arguments": {
                        "method": method,
                        "params": params.to_string(),
                    }}
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let envelope: Value = serde_json::from_slice(&body).unwrap();
        let text = envelope["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    /// user worker | Given a running durable task | When WebChat or TCP
    /// callers report completion | Then access is refused without mutation;
    /// trusted local IPC can report it exactly once.
    #[tokio::test]
    async fn worker_report_rejects_webchat_and_tcp_before_mutation() {
        let root = test_root("worker-report-boundary");
        let (socket, _sock_guard, _) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 1}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "working", "state_change_seq": 2}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        let tcp = candidate_router(state.clone());
        state.trusted_extension_ipc = true;
        let app = candidate_router(state);
        let dispatch = webchat_tool_call(app.clone(), &[], "herdr_mcp.agent.task.dispatch", json!({"target": "w1:p1", "text": "worker report boundary", "idempotency_key": "report-boundary"})).await;
        assert_eq!(dispatch["ok"], true, "{dispatch}");
        let params = json!({"task_id": dispatch["task_id"], "dispatch_id": dispatch["dispatch_id"], "kind": "worker_done"});
        let status_params = json!({"task_id": dispatch["task_id"]});
        let before = webchat_tool_call(
            app.clone(),
            &[],
            "herdr_mcp.agent.task.status",
            status_params.clone(),
        )
        .await;
        assert_eq!(
            webchat_tool_call(tcp, &[], "herdr_mcp.agent.task.report", params.clone()).await["code"],
            "worker_report_requires_trusted_local"
        );
        for mut headers in [
            vec![("x-herdr-edge-browser-caller-session", json!({"provider": "chatgpt", "opaque_session_id": "report-caller"}).to_string())],
            vec![("x-herdr-edge-webchat-authorization", json!({"principal_ref": "connector:conn_WorkerReport123", "connector_id": "conn_WorkerReport123", "grant_generation": 1}).to_string())],
            vec![("x-herdr-edge-webchat-control-grants", json!([{"endpoint_ref": "bep_report", "provider": "chatgpt", "account_ref": "br_report"}]).to_string())],
            vec![("x-herdr-edge-page-assist-grants", json!([{"endpoint_ref": "bep_report"}]).to_string())],
        ] {
            headers.push(("x-herdr-edge-expected-runtime-generation", "rust-caller-grant-proof".to_owned()));
            let result = webchat_tool_call(app.clone(), &headers, "herdr_mcp.agent.task.report", params.clone()).await;
            assert_eq!(result["code"], "worker_report_requires_trusted_local", "{result}");
            assert_eq!(webchat_tool_call(app.clone(), &[], "herdr_mcp.agent.task.status", status_params.clone()).await, before);
        }
        let accepted = webchat_tool_call(
            app.clone(),
            &[],
            "herdr_mcp.agent.task.report",
            params.clone(),
        )
        .await;
        assert_eq!(accepted["ok"], true, "{accepted}");
        assert_eq!(accepted["task"]["terminal_status"], "worker_done");
        assert_eq!(
            webchat_tool_call(app, &[], "herdr_mcp.agent.task.report", params).await["code"],
            "worker_done_already_reported"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(socket);
    }

    /// user owner | Given an open decision gate | When any MCP caller class
    /// claims human approval | Then resolution is rejected with no mutation;
    /// unmapped WebChat callers also cannot create or cancel gates.
    #[tokio::test]
    async fn decision_gate_resolution_rejects_all_mcp_callers_without_mutation() {
        let root = test_root("gate-boundary");
        let (socket, _sock_guard, _) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 1}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "working", "state_change_seq": 2}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        let tcp = candidate_router(state.clone());
        state.trusted_extension_ipc = true;
        let app = candidate_router(state);
        let dispatch = webchat_tool_call(app.clone(), &[], "herdr_mcp.agent.task.dispatch", json!({"target": "w1:p1", "text": "decision gate boundary", "idempotency_key": "gate-boundary"})).await;
        assert_eq!(dispatch["ok"], true, "{dispatch}");
        let create = json!({"task_id": dispatch["task_id"], "question": "Continue?", "options": ["continue", "stop"]});
        let opened = webchat_tool_call(
            app.clone(),
            &[],
            crate::prompt::decision_gates::CREATE,
            create.clone(),
        )
        .await;
        assert_eq!(opened["ok"], true, "{opened}");
        let gate = json!({"gate_id": opened["gate"]["gate_id"]});
        let resolve = json!({"gate_id": opened["gate"]["gate_id"], "resolution": "continue", "human": true, "resolved_by": {"class": "local_cli_interactive"}});
        let before = webchat_tool_call(
            app.clone(),
            &[],
            crate::prompt::decision_gates::STATUS,
            gate.clone(),
        )
        .await;
        for router in [tcp, app.clone()] {
            assert_eq!(
                webchat_tool_call(
                    router,
                    &[],
                    crate::prompt::decision_gates::RESOLVE,
                    resolve.clone()
                )
                .await["code"],
                "gate_resolution_requires_human"
            );
        }
        for mut headers in [
            vec![("x-herdr-edge-browser-caller-session", json!({"provider": "chatgpt", "opaque_session_id": "gate-caller"}).to_string())],
            vec![("x-herdr-edge-webchat-authorization", json!({"principal_ref": "connector:conn_GateReport123", "connector_id": "conn_GateReport123", "grant_generation": 1}).to_string())],
            vec![("x-herdr-edge-webchat-control-grants", json!([{"endpoint_ref": "bep_gate", "provider": "chatgpt", "account_ref": "br_gate"}]).to_string())],
            vec![("x-herdr-edge-page-assist-grants", json!([{"endpoint_ref": "bep_gate"}]).to_string())],
        ] {
            headers.push(("x-herdr-edge-expected-runtime-generation", "rust-caller-grant-proof".to_owned()));
            let denied = webchat_tool_call(app.clone(), &headers, crate::prompt::decision_gates::RESOLVE, resolve.clone()).await;
            assert_eq!(denied["code"], "gate_resolution_requires_human", "{denied}");
            for (method, params) in [
                (crate::prompt::decision_gates::CREATE, create.clone()),
                (crate::prompt::decision_gates::STATUS, gate.clone()),
                (crate::prompt::decision_gates::CANCEL, gate.clone()),
            ] {
                let denied = webchat_tool_call(app.clone(), &headers, method, params).await;
                assert_eq!(denied["code"], "agent_task_parent_unbound", "{denied}");
            }
        }
        assert_eq!(
            webchat_tool_call(app, &[], crate::prompt::decision_gates::STATUS, gate).await,
            before
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(socket);
    }

    /// user cannot claim another conversation | Given an unmapped WebChat caller with a covering grant | When an explicit second-session ref accompanies its own source turn | Then dispatch stays unstamped and the mapping remains absent
    #[tokio::test]
    async fn webchat_dispatch_explicit_parent_cannot_claim_an_unmapped_session() {
        let root = test_root("dispatch-explicit-unmapped");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 1}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "working", "state_change_seq": 2}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, seed, endpoint, account) = register_chatgpt_endpoint(app, "unmapped", now).await;
        let user_text = "the caller's own observed source turn";
        let (app, own_session) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "unmapped-own",
            user_text,
            now,
        )
        .await;
        let (app, other_session) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "unmapped-other",
            "another conversation's turn",
            now,
        )
        .await;
        assert_ne!(own_session, other_session);
        let principal = "connector:conn_ExplicitUnmapped1";
        let opaque = "opaque-explicit-unmapped";
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(principal, "chatgpt", opaque,)
                .unwrap(),
            None
        );
        let headers = vec![
            ("x-herdr-edge-expected-runtime-generation", "rust-caller-grant-proof".to_owned()),
            ("x-herdr-edge-webchat-authorization", json!({
                "principal_ref": principal, "connector_id": "conn_ExplicitUnmapped1", "grant_generation": 1,
            }).to_string()),
            ("x-herdr-edge-browser-caller-session", json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string()),
            ("x-herdr-edge-webchat-control-grants", json!([{"endpoint_ref": endpoint, "provider": "chatgpt"}]).to_string()),
        ];
        let result = webchat_tool_call(
            app,
            &headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1", "text": "dispatch without claiming another conversation",
                "idempotency_key": "explicit-unmapped", "parent_session_ref": other_session,
                "current_user_message": user_text,
            }),
        )
        .await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["submitted"], true);
        assert_eq!(
            result["parent_session"],
            json!({
                "bound": false, "reason": "explicit_parent_session_caller_session_unmapped",
            })
        );
        assert!(result["task"]["parent_session_ref"].is_null());
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(principal, "chatgpt", opaque,)
                .unwrap(),
            None,
            "neither the explicit ref nor the valid source turn may create a mapping"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// user chooses an explicit parent | Given registered sessions and real durable mappings | When dispatch validates explicit evidence | Then only that evidence can stamp the task
    #[tokio::test]
    async fn webchat_dispatch_explicit_parent_is_authoritative_and_fail_closed() {
        let root = test_root("dispatch-explicit-parent");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let responses = (0..13).flat_map(|_| [
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 1}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "working", "state_change_seq": 2}}}),
        ]).collect();
        let (socket, _sock_guard, requests) = spawn_scripted_herdr_socket(responses);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let mut untrusted_state = state.clone();
        untrusted_state.trusted_extension_ipc = false;
        let untrusted_app = candidate_router(untrusted_state);
        let app = candidate_router(state);
        let (app, seed, endpoint, account) = register_chatgpt_endpoint(app, "explicit", now).await;
        let user_text = "observed fallback turn must never override explicit evidence";
        let (app, session) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "explicit-a",
            user_text,
            now,
        )
        .await;
        let (app, other) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "explicit-b",
            "other turn",
            now,
        )
        .await;
        let headers = |opaque: &str, granted: bool| {
            vec![
            ("x-herdr-edge-expected-runtime-generation", "rust-caller-grant-proof".to_owned()),
            ("x-herdr-edge-webchat-authorization", json!({
                "principal_ref": "connector:conn_ExplicitParent1", "connector_id": "conn_ExplicitParent1", "grant_generation": 1,
            }).to_string()),
            ("x-herdr-edge-browser-caller-session", json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string()),
            ("x-herdr-edge-webchat-control-grants", if granted {
                json!([{"endpoint_ref": endpoint, "provider": "chatgpt"}]).to_string()
            } else { "[]".to_owned() }),
        ]
        };
        // Explicit refs may only confirm an existing durable caller mapping.
        store
            .lock()
            .unwrap()
            .bind_browser_caller_session(
                "connector:conn_ExplicitParent1",
                "chatgpt",
                "opaque-explicit",
                &session,
                now,
            )
            .unwrap();
        let bound_headers = headers("opaque-explicit", true);
        let valid = webchat_tool_call(
            app.clone(),
            &bound_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1", "text": "explicit worker", "idempotency_key": "explicit-valid",
                "parent_session_ref": session,
                // Invalid turn evidence is ignored when an exact ref is supplied.
                "current_user_message": 42, "inject_task_identity": true,
            }),
        )
        .await;
        assert_eq!(valid["ok"], true, "{valid}");
        assert_eq!(valid["parent_session"], json!({"bound": true}));
        assert_eq!(valid["task"]["parent_session_ref"], session);
        let task_id = valid["task_id"].as_str().unwrap();
        let status = webchat_tool_call(
            app.clone(),
            &bound_headers,
            "herdr_mcp.agent.task.status",
            json!({"task_id": task_id}),
        )
        .await;
        assert_eq!(status["task"]["parent_session_ref"], session);
        assert_eq!(status["task"]["dispatch_id"], valid["dispatch_id"]);
        let inbox = webchat_tool_call(
            app.clone(),
            &bound_headers,
            "herdr_mcp.agent.task.inbox",
            json!({}),
        )
        .await;
        assert_eq!(inbox["summary"]["running"], 1, "{inbox}");

        for (scope, expected_count) in [(&session, 1), (&other, 0)] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/extension/agent/tasks?parent_session_ref={scope}&include_running=1"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let running: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(running["tasks"].as_array().unwrap().len(), expected_count);
            if expected_count == 1 {
                assert_eq!(running["tasks"][0]["task_id"], valid["task_id"]);
                assert_eq!(running["tasks"][0]["dispatch_id"], valid["dispatch_id"]);
            }
        }

        let before_replay = requests.lock().unwrap().len();
        let replay = webchat_tool_call(
            app.clone(),
            &headers("opaque-replay-unmapped", true),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1", "text": "explicit worker", "idempotency_key": "explicit-valid",
                "parent_session_ref": other, "current_user_message": user_text,
            }),
        )
        .await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["parent_session"], json!({"bound": true}));
        assert_eq!(replay["task"]["parent_session_ref"], session);
        assert_eq!(requests.lock().unwrap().len(), before_replay);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_ExplicitParent1",
                    "chatgpt",
                    "opaque-replay-unmapped",
                )
                .unwrap(),
            None
        );

        // All these callers already map to `session`, and carry its exact
        // source turn. Both old fallback paths would bind, so a null stamp
        // proves the explicit failure never falls through to either path.
        let unknown = format!("br_{}", "0".repeat(64));
        for (index, explicit, granted, reason) in [
            (0, json!(unknown), true, "unknown_ref"),
            (1, json!(account), true, "wrong_kind"),
            (2, json!(session), false, "grant_missing"),
            (3, json!(other), true, "caller_session_conflict"),
            (4, Value::Null, true, "invalid"),
        ] {
            let result = webchat_tool_call(app.clone(), &headers("opaque-explicit", granted), "herdr_mcp.agent.task.dispatch", json!({
                "target": "w1:p1", "text": format!("explicit miss {index}"), "idempotency_key": format!("explicit-miss-{index}"),
                "parent_session_ref": explicit, "current_user_message": user_text,
            })).await;
            assert_eq!(result["ok"], true, "{result}");
            assert!(result["task"]["parent_session_ref"].is_null());
            assert_eq!(
                result["parent_session"],
                json!({"bound": false, "reason": format!("explicit_parent_session_{reason}")})
            );
            let fact = result["parent_session"].to_string();
            assert!(!fact.contains("opaque-explicit"));
            assert!(!fact.contains(user_text));
            assert!(!fact.contains(&session));
        }
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_ExplicitParent1",
                    "chatgpt",
                    "opaque-explicit",
                )
                .unwrap(),
            Some(session.clone())
        );

        // Partial WebChat identity is never treated as a caller-less local
        // dispatch. A bearer-only TCP caller is not trusted local IPC either.
        for (index, router, partial_headers) in [
            (
                0,
                app.clone(),
                vec![bound_headers[0].clone(), bound_headers[2].clone()],
            ),
            (
                1,
                app.clone(),
                vec![bound_headers[0].clone(), bound_headers[1].clone()],
            ),
            (2, untrusted_app, vec![]),
        ] {
            let rejected = webchat_tool_call(router, &partial_headers, "herdr_mcp.agent.task.dispatch", json!({
                "target": "w1:p1", "text": format!("partial identity {index}"), "idempotency_key": format!("explicit-partial-{index}"),
                "parent_session_ref": session, "current_user_message": user_text,
            })).await;
            assert_eq!(rejected["ok"], true, "{rejected}");
            assert!(rejected["task"]["parent_session_ref"].is_null());
            assert_eq!(
                rejected["parent_session"],
                json!({
                    "bound": false, "reason": "explicit_parent_session_caller_session_absent",
                })
            );
        }

        // Advance only the provider generation; the session row stays stale.
        let response = app.clone().oneshot(registry_request(json!({
            "operation": "provider.observe", "profile_seed": seed, "endpoint_ref": endpoint,
            "provider": "chatgpt", "adapter_protocol_version": 1, "observation_generation": 2,
            "capabilities": {"operations": ["identity.inspect", "space.list"]}, "observed_at": now + 1,
        }))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stale = webchat_tool_call(
            app.clone(),
            &bound_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1", "text": "stale explicit", "idempotency_key": "explicit-stale",
                "parent_session_ref": session, "current_user_message": user_text,
            }),
        )
        .await;
        assert_eq!(stale["ok"], true);
        assert!(stale["task"]["parent_session_ref"].is_null());
        assert_eq!(
            stale["parent_session"],
            json!({"bound": false, "reason": "explicit_parent_session_stale_generation"})
        );

        // Local IPC needs a registered session only; no WebChat grant/mapping.
        for (index, explicit, reason) in [
            (0, session.clone(), None),
            (1, unknown, Some("explicit_parent_session_unknown_ref")),
            (2, account, Some("explicit_parent_session_wrong_kind")),
        ] {
            let local = webchat_tool_call(app.clone(), &[], "herdr_mcp.agent.task.dispatch", json!({
                "target": "w1:p1", "text": format!("local explicit {index}"), "idempotency_key": format!("local-explicit-{index}"),
                "parent_session_ref": explicit,
            })).await;
            assert_eq!(local["ok"], true, "{local}");
            match reason {
                None => {
                    assert_eq!(local["parent_session"], json!({"bound": true}));
                    assert_eq!(local["task"]["parent_session_ref"], session);
                }
                Some(reason) => {
                    assert_eq!(
                        local["parent_session"],
                        json!({"bound": false, "reason": reason})
                    );
                    assert!(local["task"]["parent_session_ref"].is_null());
                }
            }
        }
        for request in requests.lock().unwrap().iter() {
            let encoded = request.to_string();
            assert!(!encoded.contains("parent_session_ref"));
            assert!(!encoded.contains("current_user_message"));
            assert!(!encoded.contains(&session));
            assert!(!encoded.contains("connector:conn_ExplicitParent1"));
            assert!(!encoded.contains("opaque-explicit"));
            assert!(!encoded.contains(user_text));
        }
        let prompt = requests
            .lock()
            .unwrap()
            .iter()
            .find(|request| request["method"] == "agent.prompt")
            .unwrap()["params"]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(prompt.matches("[herdr-task ").count(), 1);
        assert!(prompt.contains(task_id));
        assert!(prompt.contains(valid["dispatch_id"].as_str().unwrap()));
        let _ = std::fs::remove_dir_all(root);
    }

    /// user WebChat planner | Given one spawn dispatch carrying the verbatim
    /// current turn | When the runtime creates the pane, starts the agent and
    /// prompts it | Then the task still binds that conversation and the turn
    /// text never reaches the prompt path.
    #[tokio::test]
    async fn webchat_spawn_dispatch_binds_parent_session_from_current_user_message() {
        let root = test_root("webchat-spawn-bind");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"type": "tab_created", "tab": {"tab_id": "w1:t2", "workspace_id": "w1"},
                "root_pane": {"pane_id": "w1:p9", "tab_id": "w1:t2", "workspace_id": "w1"}}),
            json!({"type": "agent_started", "argv": [], "agent": {
                "pane_id": "w1:p9", "tab_id": "w1:t2", "workspace_id": "w1",
                "agent_status": "idle", "interactive_ready": true, "state_change_seq": 1,
            }}),
            json!({"prompt": {"status": "submitted", "agent": {
                "pane_id": "w1:p9", "agent_status": "generating", "state_change_seq": 2,
            }}}),
        ]);
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut state = dispatch_test_state_with_snapshot(
            &root,
            &socket,
            json!({
                "workspaces": [{
                    "workspace_id": "w1",
                    "label": "spawn-bind",
                    "worktree": {"checkout_path": project.to_string_lossy()},
                }],
                "panes": [{
                    "pane_id": "w1:p1",
                    "workspace_id": "w1",
                    "cwd": project.to_string_lossy(),
                    "agent_status": "idle",
                }],
                "agents": [{
                    "pane_id": "w1:p1",
                    "workspace_id": "w1",
                    "kind": "codex",
                    "agent_status": "idle",
                }],
            }),
        );
        state.trusted_extension_ipc = true;
        // The scripted herdr fake answers one fixed sequence regardless of
        // method; without this the S5 early-exit probe would eat the scripted
        // agent.prompt reply.
        state.prompt.disable_spawn_early_exit_watch();
        let app = candidate_router(state);
        let (app, seed, endpoint, account) = register_chatgpt_endpoint(app, "spawnbind", now).await;
        let user_text = "把这条任务派给一个新的 pi";
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &seed,
            &endpoint,
            &account,
            "spawnbind",
            user_text,
            now,
        )
        .await;
        let headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_SpawnBind1",
                    "connector_id": "conn_SpawnBind1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-spawn-bind-1"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        // The scripted herdr fake answers exactly tab.create/agent.start/
        // agent.prompt; the S5 post-readiness early-exit watch was disabled on
        // this registry above, so it adds no unscripted agent.get probe that
        // would consume the scripted prompt reply.
        let result = webchat_tool_call(
            app,
            &headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "spawn": {"kind": "pi", "workspace_id": "w1"},
                "text": "do the work",
                "idempotency_key": "dispatch-spawn-bind",
                "current_user_message": format!("  {user_text}  "),
            }),
        )
        .await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["submitted"], true);
        assert_eq!(result["parent_session"], json!({"bound": true}));
        assert_eq!(result["task"]["parent_session_ref"], session_ref);
        assert_eq!(result["spawn"]["pane_id"], "w1:p9");
        assert_eq!(result["task"]["target"], "w1:p9");
        let recorded = herdr_requests.lock().unwrap().clone();
        let methods = recorded
            .iter()
            .filter_map(|call| call["method"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(methods, vec!["tab.create", "agent.start", "agent.prompt"]);
        assert_eq!(recorded[2]["params"]["text"], "do the work");
        // The turn text is binding evidence only.
        assert!(!result.to_string().contains(user_text.trim()));
        assert!(
            recorded
                .iter()
                .all(|call| !call.to_string().contains("current_user_message")),
            "prompt params must not carry current_user_message: {recorded:?}"
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(socket);
    }

    #[tokio::test]
    async fn webchat_dispatch_binds_parent_session_from_current_user_message() {
        let root = test_root("webchat-dispatch-bind");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {
                "status": "submitted",
                "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5},
            }}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}),
            json!({"prompt": {
                "status": "submitted",
                "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 6},
            }}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 6}}),
            json!({"prompt": {
                "status": "submitted",
                "agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 7},
            }}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let local_state = {
            let mut local_state = state.clone();
            local_state.trusted_extension_ipc = false;
            local_state
        };
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "bind", now).await;
        let user_text = "把 L14 任务派给 pi";
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "bind",
            user_text,
            now,
        )
        .await;
        let local_app = candidate_router(local_state);

        let edge_headers = |opaque_session_id: &str| {
            vec![
                (
                    "x-herdr-edge-expected-runtime-generation",
                    "rust-caller-grant-proof".to_owned(),
                ),
                (
                    "x-herdr-edge-webchat-authorization",
                    json!({
                        "principal_ref": "connector:conn_DispatchBind1",
                        "connector_id": "conn_DispatchBind1",
                        "grant_generation": 1
                    })
                    .to_string(),
                ),
                (
                    "x-herdr-edge-browser-caller-session",
                    json!({"provider": "chatgpt", "opaque_session_id": opaque_session_id})
                        .to_string(),
                ),
                (
                    "x-herdr-edge-webchat-control-grants",
                    json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
                ),
            ]
        };
        let opaque = "opaque-dispatch-bind-1";

        // Main acceptance: the exact current user message binds the task to
        // the session whose source turn observed it.
        let result = webchat_tool_call(
            app.clone(),
            &edge_headers(opaque),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run the L14 lane",
                "idempotency_key": "dispatch-bind-1",
                "current_user_message": format!("  {user_text}  "),
            }),
        )
        .await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["submitted"], true);
        assert_eq!(result["task"]["parent_session_ref"], session_ref);
        assert_eq!(result["parent_session"], json!({"bound": true}));
        // The turn text is binding evidence only: neither the prompt path nor
        // the Herdr socket ever receives the key or the text.
        assert!(!result.to_string().contains(user_text.trim()));
        let recorded = herdr_requests.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .all(|call| !call.to_string().contains("current_user_message")),
            "prompt params must not carry current_user_message: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|call| !call.to_string().contains(user_text.trim())),
            "the user turn text must never reach the Herdr socket: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|call| call["method"] == "agent.prompt"
                && call["params"]["text"] == "run the L14 lane"),
            "the dispatch text itself still reaches agent.prompt"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session("connector:conn_DispatchBind1", "chatgpt", opaque)
                .unwrap(),
            Some(session_ref.clone())
        );
        let task_id = result["task"]["task_id"].as_str().unwrap().to_owned();

        // A local/trusted IPC caller without WebChat identity keeps today's
        // behavior: the parameter is inert and no binding fact is reported.
        let local = webchat_tool_call(
            local_app,
            &[],
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "local dispatch keeps working",
                "idempotency_key": "dispatch-bind-local",
                "current_user_message": user_text,
            }),
        )
        .await;
        assert_eq!(local["ok"], true);
        assert!(local.get("parent_session").is_none());
        assert!(local["task"]["parent_session_ref"].is_null());

        // The session-scoped inbox sees the running bound task and excludes
        // the local caller's unstamped task, which proves the scoping is the
        // session mapping itself (an unmapped caller would fall back to the
        // unscoped inbox by existing design).
        let inbox = webchat_tool_call(
            app.clone(),
            &edge_headers(opaque),
            "herdr_mcp.agent.task.inbox",
            json!({}),
        )
        .await;
        assert_eq!(inbox["ok"], true);
        assert_eq!(inbox["summary"]["running"], 1);
        let status = webchat_tool_call(
            app.clone(),
            &edge_headers(opaque),
            "herdr_mcp.agent.task.status",
            json!({"task_id": task_id}),
        )
        .await;
        assert_eq!(status["ok"], true);
        assert_eq!(status["task"]["parent_session_ref"], session_ref);

        // An already-bound caller session keeps stamping without the message,
        // and the result stays identical to the pre-binding surface.
        let second = webchat_tool_call(
            app.clone(),
            &edge_headers(opaque),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run the L14 follow-up",
                "idempotency_key": "dispatch-bind-2",
            }),
        )
        .await;
        assert_eq!(second["ok"], true);
        assert_eq!(second["task"]["parent_session_ref"], session_ref);
        assert!(second.get("parent_session").is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn webchat_dispatch_current_user_message_evidence_misses_stay_unstamped() {
        let root = test_root("webchat-dispatch-bind-miss");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 6}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 7}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 8}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 9}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 10}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 11}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 12}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 13}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 14}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 15}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 16}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 17}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "conflict", now).await;
        let (app, first_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "conflict-a",
            "第一条消息",
            now,
        )
        .await;
        let (app, second_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "conflict-b",
            "第二条消息",
            now,
        )
        .await;
        // Two distinct sessions observing the same user text make that digest
        // ambiguous for every later dispatch.
        let (app, duplicate_a) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "conflict-dup-a",
            "重复消息",
            now,
        )
        .await;
        let (app, duplicate_b) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "conflict-dup-b",
            "重复消息",
            now,
        )
        .await;
        assert_ne!(duplicate_a, duplicate_b);

        let opaque = "opaque-dispatch-conflict-1";
        store
            .lock()
            .unwrap()
            .bind_browser_caller_session(
                "connector:conn_DispatchConflict1",
                "chatgpt",
                opaque,
                &second_session,
                now,
            )
            .unwrap();
        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_DispatchConflict1",
                    "connector_id": "conn_DispatchConflict1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];

        // A message hash matching no observed source turn dispatches fine but
        // stays unstamped and writes no mapping.
        let miss = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "unobserved turn still dispatches",
                "idempotency_key": "dispatch-miss-1",
                "current_user_message": "不存在的消息",
            }),
        )
        .await;
        assert_eq!(miss["ok"], true);
        assert!(miss["task"]["parent_session_ref"].is_null());
        assert_eq!(miss["parent_session"]["bound"], false);
        assert_eq!(miss["parent_session"]["reason"], "source_turn_not_found");
        assert_dispatch_diagnostic(
            &miss["parent_session"]["diagnostic"],
            "不存在的消息",
            Some("第二条消息"),
        );

        // A conflicting durable mapping wins: dispatch stays unstamped and the
        // mapping is never retargeted silently.
        let conflict = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "conflicting evidence stays unstamped",
                "idempotency_key": "dispatch-miss-2",
                "current_user_message": "第一条消息",
            }),
        )
        .await;
        assert_eq!(conflict["ok"], true);
        assert!(conflict["task"]["parent_session_ref"].is_null());
        assert_eq!(conflict["parent_session"]["bound"], false);
        assert_eq!(
            conflict["parent_session"]["reason"],
            "caller_session_conflict"
        );
        assert_dispatch_diagnostic(
            &conflict["parent_session"]["diagnostic"],
            "第一条消息",
            Some("第二条消息"),
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_DispatchConflict1",
                    "chatgpt",
                    opaque
                )
                .unwrap(),
            Some(second_session.clone())
        );
        assert_ne!(first_session, second_session);

        // An invalid message reports a compact reason and never fails the
        // dispatch.
        let invalid = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "invalid evidence still dispatches",
                "idempotency_key": "dispatch-miss-3",
                "current_user_message": "   ",
            }),
        )
        .await;
        assert_eq!(invalid["ok"], true);
        assert!(invalid["task"]["parent_session_ref"].is_null());
        assert_eq!(
            invalid["parent_session"],
            json!({"bound": false, "reason": "current_user_message_invalid"})
        );

        // A valid message for a turn that is not observed yet leaves the task
        // unstamped and writes no mapping; once the turn is observed, a replay
        // of the same idempotency key must stay a pure replay: no evidence is
        // resolved, no mapping is written, and the fact follows the stored
        // task.
        let fresh_opaque = "opaque-dispatch-never-bound";
        let fresh_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_DispatchConflict1",
                    "connector_id": "conn_DispatchConflict1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": fresh_opaque}).to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let unbound_miss = webchat_tool_call(
            app.clone(),
            &fresh_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "unbound caller miss",
                "idempotency_key": "dispatch-replay-1",
                "current_user_message": "稍后观察的消息",
            }),
        )
        .await;
        assert_eq!(unbound_miss["ok"], true);
        assert_eq!(unbound_miss["parent_session"]["bound"], false);
        assert_eq!(
            unbound_miss["parent_session"]["reason"],
            "source_turn_not_found"
        );
        assert_dispatch_diagnostic(
            &unbound_miss["parent_session"]["diagnostic"],
            "稍后观察的消息",
            None,
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_DispatchConflict1",
                    "chatgpt",
                    fresh_opaque
                )
                .unwrap(),
            None
        );

        // The late session registers the turn after the task was created.
        let (app, _late_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "conflict-late",
            "稍后观察的消息",
            now,
        )
        .await;
        let prompts_before_replay = herdr_requests.lock().unwrap().len();
        let replay = webchat_tool_call(
            app.clone(),
            &fresh_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "unbound caller miss",
                "idempotency_key": "dispatch-replay-1",
                "current_user_message": "稍后观察的消息",
            }),
        )
        .await;
        assert_eq!(replay["idempotent_replay"], true);
        assert!(replay["task"]["parent_session_ref"].is_null());
        assert_eq!(
            replay["parent_session"],
            json!({"bound": false, "reason": "idempotent_replay"})
        );
        assert_eq!(
            herdr_requests.lock().unwrap().len(),
            prompts_before_replay,
            "a replayed dispatch must not submit anything"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_DispatchConflict1",
                    "chatgpt",
                    fresh_opaque
                )
                .unwrap(),
            None,
            "a replayed dispatch must not write the caller-session mapping"
        );

        // A WebChat caller without a covering webchat_control grant cannot
        // bind even with exact evidence.
        let ungranted_headers = vec![
            edge_headers[0].clone(),
            edge_headers[1].clone(),
            edge_headers[2].clone(),
            ("x-herdr-edge-webchat-control-grants", "[]".to_owned()),
        ];
        let ungranted = webchat_tool_call(
            app.clone(),
            &ungranted_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "ungranted dispatch",
                "idempotency_key": "dispatch-miss-5",
                "current_user_message": "第二条消息",
            }),
        )
        .await;
        assert_eq!(ungranted["ok"], true);
        assert!(ungranted["task"]["parent_session_ref"].is_null());
        assert_eq!(ungranted["parent_session"]["bound"], false);
        assert_eq!(ungranted["parent_session"]["reason"], "grant_missing");
        assert_dispatch_diagnostic(
            &ungranted["parent_session"]["diagnostic"],
            "第二条消息",
            Some("第二条消息"),
        );

        // WebChat authorization without the ChatGPT caller session cannot
        // resolve any caller identity.
        let no_session_headers = vec![edge_headers[0].clone(), edge_headers[1].clone()];
        let no_session = webchat_tool_call(
            app.clone(),
            &no_session_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "caller session absent",
                "idempotency_key": "dispatch-miss-6",
                "current_user_message": "第二条消息",
            }),
        )
        .await;
        assert_eq!(no_session["ok"], true);
        assert!(no_session["task"]["parent_session_ref"].is_null());
        assert_eq!(
            no_session["parent_session"],
            json!({"bound": false, "reason": "caller_session_absent"})
        );

        // Two sessions observing the same user text stay ambiguous.
        let ambiguous = webchat_tool_call(
            app,
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "ambiguous evidence",
                "idempotency_key": "dispatch-miss-7",
                "current_user_message": "重复消息",
            }),
        )
        .await;
        assert_eq!(ambiguous["ok"], true);
        assert!(ambiguous["task"]["parent_session_ref"].is_null());
        assert_eq!(ambiguous["parent_session"]["bound"], false);
        assert_eq!(
            ambiguous["parent_session"]["reason"],
            "source_turn_ambiguous"
        );
        assert_dispatch_diagnostic(
            &ambiguous["parent_session"]["diagnostic"],
            "重复消息",
            Some("第二条消息"),
        );
        let _ = std::fs::remove_dir_all(root);
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn webchat_dispatch_binds_across_app_mention_rendering() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(webchat_dispatch_binds_across_app_mention_rendering_body());
    }

    async fn webchat_dispatch_binds_across_app_mention_rendering_body() {
        // #741: ChatGPT renders an `@herdr-mcp` App mention chip differently in
        // the DOM bubble (observed by the extension) and in the model-visible
        // `current_user_message`. Both sides must reduce to one canonical text.
        let root = test_root("webchat-dispatch-mention");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut script = Vec::new();
        for index in 0..24 {
            let seq = 4 + index * 2;
            script.push(json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": seq}}));
            script.push(json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": seq + 1}}}));
        }
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(script);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "mention", now).await;
        // The extension samples the chip as `@name`, with doubled whitespace.
        let (app, mention_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention",
            "@herdr-mcp  用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
            now,
        )
        .await;
        // NFC: the bubble carries a decomposed accent, the model a composed one.
        let (app, nfc_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention-nfc",
            "@herdr 派给 cafe\u{301} 队列",
            now,
        )
        .await;
        // The same canonical text in two sessions stays ambiguous.
        let (app, dup_a) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention-dup-a",
            "@Herdr 重复的派发消息",
            now,
        )
        .await;
        let (app, dup_b) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention-dup-b",
            "重复的派发消息",
            now,
        )
        .await;
        assert_ne!(dup_a, dup_b);
        // A bare `herdr` word is user text: these two turns stay distinct.
        let (app, bare_word_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention-bare-word",
            "archive conversation now",
            now,
        )
        .await;
        // A pre-#741 row stores the raw trimmed-text digest. Upgrading must
        // not let a new canonical digest match it: `archive this` here must
        // never be found for a current `@herdr archive this` turn.
        let (app, legacy_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "mention-legacy",
            "placeholder legacy turn",
            now,
        )
        .await;
        store
            .lock()
            .unwrap()
            .observe_browser_source_turn(
                &legacy_session,
                1,
                &mcp::browser_sha256("archive this"),
                now + 1,
            )
            .unwrap();
        let _ = &bare_word_session;

        let headers = |opaque: &str| {
            vec![
                (
                    "x-herdr-edge-expected-runtime-generation",
                    "rust-caller-grant-proof".to_owned(),
                ),
                (
                    "x-herdr-edge-webchat-authorization",
                    json!({
                        "principal_ref": "connector:conn_DispatchMention1",
                        "connector_id": "conn_DispatchMention1",
                        "grant_generation": 1
                    })
                    .to_string(),
                ),
                (
                    "x-herdr-edge-browser-caller-session",
                    json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string(),
                ),
                (
                    "x-herdr-edge-webchat-control-grants",
                    json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
                ),
            ]
        };
        let cases: &[(&str, &str, Value)] = &[
            // The model echoes the typed mention with `@`.
            (
                "opaque-mention-a",
                "@herdr-mcp 用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            // The model drops the mention entirely.
            (
                "opaque-mention-a",
                "用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            // Extra whitespace, newlines, and a different mention spelling.
            (
                "opaque-mention-a",
                "\n@HERDR_MCP\n用   agent.task.dispatch\t派发一个任务给 report-review：回复 OK  ",
                json!({"bound": true}),
            ),
            // Leading punctuation separators are presentation noise.
            (
                "opaque-mention-a",
                "@herdr-mcp:用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            // Bare, dollar-prefixed, case-insensitive, and full-width forms
            // are all leading mention renderings.
            (
                "opaque-mention-a",
                "herdr-mcp 用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-a",
                "$HERDR_MCP：用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-a",
                "herdr-mcp\n用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-a",
                " herdr-mcp `用 agent.task.dispatch 派发一个任务给 report-review：回复 OK` ",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-a",
                "```用 agent.task.dispatch 派发一个任务给 report-review：回复 OK```",
                json!({"bound": true}),
            ),
            // The bubble renders the chip as a markdown/prompt link: the
            // observed plain-text turn still binds (#777).
            (
                "opaque-mention-a",
                "[$herdr-mcp](app://asdk_app_6acf8e6a3620819185cc77a5bc35faed) 用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-bare",
                "archive herdr conversation now",
                json!({"bound": false, "reason": "source_turn_not_found"}),
            ),
            // Legacy raw digests never match a canonical digest.
            (
                "opaque-mention-legacy",
                "@herdr archive this",
                json!({"bound": false, "reason": "source_turn_not_found"}),
            ),
            (
                "opaque-mention-legacy",
                "archive this",
                json!({"bound": false, "reason": "source_turn_not_found"}),
            ),
            // A near-match is never treated as a mention.
            (
                "opaque-mention-a",
                "herdr-mcpx 用 agent.task.dispatch 派发一个任务给 report-review：回复 OK",
                json!({"bound": false, "reason": "source_turn_not_found"}),
            ),
            // Different user text never binds.
            (
                "opaque-mention-a",
                "@herdr-mcp 用 agent.task.dispatch 派发另一个任务",
                json!({"bound": false, "reason": "source_turn_not_found"}),
            ),
            (
                "opaque-mention-nfc",
                "派给 caf\u{e9} 队列",
                json!({"bound": true}),
            ),
            (
                "opaque-mention-dup",
                "@herdr-mcp 重复的派发消息",
                json!({"bound": false, "reason": "source_turn_ambiguous"}),
            ),
            // Mention-only text canonicalizes to "" and is never evidence.
            (
                "opaque-mention-a",
                "@herdr-mcp",
                json!({"bound": false, "reason": "current_user_message_invalid"}),
            ),
        ];
        // The extension cannot record a mention-only turn either.
        let response = app
            .clone()
            .oneshot(registry_request(json!({
                "operation": "source_turn.observe",
                "canonical_url": "https://chatgpt.com/c/dispatch-mention",
                "user_text": "@herdr @herdr-mcp",
                "observed_at": now + 1
            })))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8_lossy(&body).contains("browser_user_text_invalid"),
            "{}",
            String::from_utf8_lossy(&body)
        );
        for (index, (opaque, message, expected)) in cases.iter().enumerate() {
            let result = webchat_tool_call(
                app.clone(),
                &headers(opaque),
                "herdr_mcp.agent.task.dispatch",
                json!({
                    "target": "w1:p1",
                    "text": format!("mention case {index}"),
                    "idempotency_key": format!("dispatch-mention-{index}"),
                    "current_user_message": message,
                }),
            )
            .await;
            assert_eq!(result["ok"], true, "case {index}: {result}");
            assert_eq!(
                result["parent_session"]["bound"], expected["bound"],
                "case {index}: {message:?}"
            );
            if expected["bound"] == false {
                assert_eq!(
                    result["parent_session"]["reason"], expected["reason"],
                    "case {index}: {message:?}"
                );
                if expected["reason"] != "current_user_message_invalid" {
                    let diagnostic = &result["parent_session"]["diagnostic"];
                    let object = diagnostic.as_object().expect("diagnostic object");
                    assert_eq!(object.len(), 3);
                    let canonical = mcp::canonical_source_turn_text(message);
                    assert!(
                        object["canonical_prefix"]
                            .as_str()
                            .is_some_and(|value| value.chars().count() <= 24)
                    );
                    if canonical.chars().count() > 24 {
                        assert!(!diagnostic.to_string().contains(&canonical));
                    }
                    for forbidden in ["session_ref", "opaque_session_id", "token", "locator"] {
                        assert!(!diagnostic.to_string().contains(forbidden));
                    }
                }
            }
            let expected_ref = match (expected["bound"].as_bool(), *opaque) {
                (Some(true), "opaque-mention-nfc") => Value::String(nfc_session.clone()),
                (Some(true), _) => Value::String(mention_session.clone()),
                _ => Value::Null,
            };
            assert_eq!(
                result["task"]["parent_session_ref"], expected_ref,
                "case {index}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn webchat_dispatch_stale_provider_generation_stays_unstamped() {
        let root = test_root("webchat-dispatch-bind-stale");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "stale", now).await;
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "stale-a",
            "过期前观察的消息",
            now,
        )
        .await;

        // The provider moves to a newer generation while the session row and
        // its source turn keep the old one (extension reload).
        let registry_request = |payload: Value| {
            Request::builder()
                .method(Method::POST)
                .uri("/extension/browser/registry")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };
        let newer_provider = json!({
            "operation": "provider.observe",
            "profile_seed": profile_seed,
            "endpoint_ref": endpoint_ref,
            "provider": "chatgpt",
            "adapter_protocol_version": 1,
            "observation_generation": 2,
            "capabilities": {"operations": ["identity.inspect", "space.list"]},
            "observed_at": now + 1
        });
        let response = app
            .clone()
            .oneshot(registry_request(newer_provider))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_DispatchStale1",
                    "connector_id": "conn_DispatchStale1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-dispatch-stale-1"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let stale = webchat_tool_call(
            app,
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "stale provider generation",
                "idempotency_key": "dispatch-stale-1",
                "current_user_message": "过期前观察的消息",
            }),
        )
        .await;
        assert_eq!(stale["ok"], true);
        assert!(stale["task"]["parent_session_ref"].is_null());
        assert_eq!(stale["parent_session"]["bound"], false);
        assert_eq!(stale["parent_session"]["reason"], "source_turn_stale");
        assert_dispatch_diagnostic(
            &stale["parent_session"]["diagnostic"],
            "过期前观察的消息",
            None,
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_DispatchStale1",
                    "chatgpt",
                    "opaque-dispatch-stale-1"
                )
                .unwrap(),
            None
        );
        let _ = session_ref;
        let _ = std::fs::remove_dir_all(root);
    }

    /// user binds from runtime proof | Given a submit the runtime itself settled applied | When WebChat dispatches a task carrying that turn | Then the task is stamped to the delivered session
    #[tokio::test]
    async fn webchat_dispatch_binds_from_runtime_applied_submit_source_turn() {
        async fn post_registry(app: axum::Router, payload: Value) -> Value {
            let response = app.oneshot(registry_request(payload)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice(&body).unwrap()
        }

        let root = test_root("webchat-dispatch-runtime-source-turn");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {
                "status": "submitted",
                "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5},
            }}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 6}}),
            json!({"prompt": {
                "status": "submitted",
                "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 7},
            }}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 7}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let broker = state.browser_actuation.clone();
        let store = state.state_store.clone();
        let app = candidate_router(state);

        let profile_seed = "extension-profile-seed-runtime-source-turn";
        let endpoint = post_registry(
            app.clone(),
            json!({
                "operation": "endpoint.register",
                "profile_seed": profile_seed,
                "browser_family": "chrome",
                "extension_version": "0.1.236",
                "observed_at": now,
            }),
        )
        .await;
        let endpoint_ref = endpoint["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        post_registry(
            app.clone(),
            json!({
                "operation": "provider.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "adapter_protocol_version": 1,
                "observation_generation": 1,
                "capabilities": {"operations": ["composer.submit", "generation.status"]},
                "observed_at": now,
            }),
        )
        .await;
        let account = post_registry(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "account",
                "native_identity": "runtime-source-turn-account",
                "display_label": "Work",
                "observation_generation": 1,
                "observed_at": now,
            }),
        )
        .await;
        let account_ref = account["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let session = post_registry(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "session",
                "parent_ref": account_ref,
                "native_identity": "runtime-source-turn-session",
                "display_label": null,
                "canonical_url": "https://chatgpt.com/c/runtime-source-turn",
                "observation_generation": 1,
                "observed_at": now,
            }),
        )
        .await;
        let session_ref = session["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let edge_headers = |opaque: &str| {
            vec![
                (
                    "x-herdr-edge-expected-runtime-generation",
                    "rust-caller-grant-proof".to_owned(),
                ),
                (
                    "x-herdr-edge-webchat-authorization",
                    json!({
                        "principal_ref": "connector:conn_RuntimeSource1",
                        "connector_id": "conn_RuntimeSource1",
                        "grant_generation": 1
                    })
                    .to_string(),
                ),
                (
                    "x-herdr-edge-browser-caller-session",
                    json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string(),
                ),
                (
                    "x-herdr-edge-webchat-control-grants",
                    json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
                ),
            ]
        };

        // The runtime delivers the turn itself: the hidden/auto-submit path that
        // produces no DOM source_turn.observe.
        let user_text = "把 t259 的源证据修复派给 pi";
        broker.note_extension_poll(Some(&endpoint_ref));
        let submit_headers = {
            let grants = json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string();
            vec![
                (
                    "x-herdr-edge-expected-runtime-generation",
                    "rust-caller-grant-proof".to_owned(),
                ),
                ("x-herdr-edge-webchat-control-grants", grants),
            ]
        };
        let submit_app = app.clone();
        let submit_session_ref = session_ref.clone();
        let submit_text = user_text.to_owned();
        let pending_submit = tokio::spawn(async move {
            webchat_tool_call(
                submit_app,
                &submit_headers,
                "herdr_mcp.browser_dispatch.submit",
                json!({
                    "session_ref": submit_session_ref,
                    "message": submit_text,
                    "expected_generation": 1,
                    "idempotency_key": "runtime-source-turn-submit-1",
                }),
            )
            .await
        });
        let command = loop {
            if let Some(command) = broker.take_next_for_extension(Some(&endpoint_ref)) {
                break command;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        assert_eq!(command["operation"], "herdr_mcp.browser_dispatch.submit");
        let evidence = json!({
            "actuation_id": command["actuation_id"],
            "observed_generation": 1,
            "command_accepted": true,
            "browser_online": true,
            "resource_available": true,
            "rejected": false,
            "stable_resource_ref_observed": true,
            "lifecycle_observed": true,
            "canonical_url_observed": true,
            "accepted_message_observed": true,
            "message_baseline_advanced": false,
            "reasoning_effort_readback": null,
            "required_apps_readback": [],
            "generation_owner": 1,
            "generation_status_observed": true,
            "generation_stopped": false,
            "result": {
                "accepted_user_message_ref": "provider-user-runtime-turn",
                "accepted_user_text_sha256": crate::mcp::browser_sha256(user_text.trim()),
                "accepted_user_body_sha256": crate::mcp::browser_sha256(user_text.trim()),
                "accepted_user_text_canonical_sha256": crate::mcp::browser_sha256(user_text.trim()),
                "accepted_user_body_canonical_sha256": crate::mcp::browser_sha256(user_text.trim()),
            }
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/extension/browser/actuation")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(evidence.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let submitted = pending_submit.await.unwrap();
        assert_eq!(submitted["ok"], true, "{submitted}");
        assert_eq!(submitted["dispatch"]["delivery_state"], "applied");
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(
                    &mcp::source_turn_sha256(user_text.trim()),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64
                )
                .unwrap(),
            (session_ref.clone(), 1)
        );

        // The exact delivered turn now binds the caller's task to that session.
        let bound = webchat_tool_call(
            app.clone(),
            &edge_headers("opaque-runtime-turn-1"),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run the t259 lane",
                "idempotency_key": "runtime-source-turn-dispatch-1",
                "current_user_message": format!("  {user_text}  "),
            }),
        )
        .await;
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(bound["task"]["parent_session_ref"], session_ref);
        assert_eq!(bound["parent_session"], json!({"bound": true}));

        // A turn the runtime never delivered stays unbound: the record is proof
        // of exact delivery, not a licence to bind arbitrary caller text.
        let unbound = webchat_tool_call(
            app.clone(),
            &edge_headers("opaque-runtime-turn-2"),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run an unrelated lane",
                "idempotency_key": "runtime-source-turn-dispatch-2",
                "current_user_message": "从未提交过的消息",
            }),
        )
        .await;
        assert_eq!(unbound["ok"], true);
        assert!(unbound["task"]["parent_session_ref"].is_null());
        assert_eq!(unbound["parent_session"]["bound"], false);
        assert_eq!(unbound["parent_session"]["reason"], "source_turn_not_found");
        assert_dispatch_diagnostic(
            &unbound["parent_session"]["diagnostic"],
            "从未提交过的消息",
            None,
        );

        let recorded = herdr_requests.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .all(|call| !call.to_string().contains(user_text.trim())),
            "the delivered turn text must never reach the Herdr socket: {recorded:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// user keeps 接力 for a herdr-created conversation | Given a ChatGPT
    /// conversation the runtime created and submitted to itself in a
    /// background/owned tab, so no DOM `source_turn.observe` ever happens |
    /// When ChatGPT dispatches a task carrying that first message | Then the
    /// dispatch binds the created session and owns an `hc:auto:*` continuity
    /// chain, and a turn the runtime never delivered stays unbound.
    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    // Without the guard the create below is refused under another test's
    // config window, so the unbounded broker wait never receives a command.
    #[test]
    fn webchat_dispatch_binds_from_an_applied_background_create() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(webchat_dispatch_binds_from_an_applied_background_create_body());
    }

    async fn webchat_dispatch_binds_from_an_applied_background_create_body() {
        async fn post_registry(app: axum::Router, payload: Value) -> Value {
            let response = app.oneshot(registry_request(payload)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice(&body).unwrap()
        }

        let root = test_root("webchat-dispatch-create-source-turn");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 6}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 7}}}),
        ]);
        let mut state = dispatch_test_state_with_snapshot(
            &root,
            &socket,
            json!({
                "workspaces": [{"workspace_id": "w1", "label": "create-source-turn"}],
                "panes": [{
                    "pane_id": "w1:p1",
                    "workspace_id": "w1",
                    "agent_status": "idle",
                }],
                "agents": [],
            }),
        );
        state.trusted_extension_ipc = true;
        let broker = state.browser_actuation.clone();
        let store = state.state_store.clone();
        let app = candidate_router(state);

        let profile_seed = "extension-profile-seed-create-source-turn";
        let endpoint = post_registry(
            app.clone(),
            json!({
                "operation": "endpoint.register",
                "profile_seed": profile_seed,
                "browser_family": "chrome",
                "extension_version": "0.1.240",
                "observed_at": now,
            }),
        )
        .await;
        let endpoint_ref = endpoint["endpoint"]["endpoint_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        post_registry(
            app.clone(),
            json!({
                "operation": "provider.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "adapter_protocol_version": 1,
                "observation_generation": 1,
                "capabilities": {"operations": [
                    "composer.submit",
                    "composer.select_tool",
                    "generation.status",
                    "generation.stop",
                    "session.create",
                    "session.inspect",
                    "session.open",
                    "session.archive",
                    "session.title_projection"
                ]},
                "observed_at": now,
            }),
        )
        .await;
        let account = post_registry(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "account",
                "native_identity": "runtime-create-account",
                "display_label": "Work",
                "canonical_url": "https://chatgpt.com/",
                "observation_generation": 1,
                "observed_at": now,
            }),
        )
        .await;
        let account_ref = account["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        // The runtime creates the conversation and submits the first message
        // itself, exactly like `webchat create` on a background/owned tab.
        let first_message = "把 t259 的源证据修复派给 pi";
        let create_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        broker.note_extension_poll(Some(&endpoint_ref));
        let pending_create = {
            let create_app = app.clone();
            let create_headers = create_headers.clone();
            let endpoint_ref = endpoint_ref.clone();
            let account_ref = account_ref.clone();
            let message = first_message.to_owned();
            tokio::spawn(async move {
                webchat_tool_call(
                    create_app,
                    &create_headers,
                    "herdr_mcp.browser_session.create",
                    json!({
                        "endpoint_ref": endpoint_ref,
                        "provider": "chatgpt",
                        "account_ref": account_ref,
                        "display_label": "herdr UAT create bind",
                        "message": message,
                        "expected_generation": 1,
                        "idempotency_key": "runtime-create-source-turn-1",
                    }),
                )
                .await
            })
        };
        let command = loop {
            if let Some(command) = broker.take_next_for_extension(Some(&endpoint_ref)) {
                break command;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        assert_eq!(command["operation"], "herdr_mcp.browser_session.create");
        let reservation_ref = command["params"]["reservation_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        // The new conversation registers itself against the create reservation;
        // the tab stays hidden for the whole turn, so the DOM turn watcher never
        // reports `source_turn.observe` for it (#846).
        let created = post_registry(
            app.clone(),
            json!({
                "operation": "resource.observe",
                "profile_seed": profile_seed,
                "endpoint_ref": endpoint_ref,
                "provider": "chatgpt",
                "kind": "session",
                "parent_ref": account_ref,
                "native_identity": "runtime-create-session",
                "display_label": null,
                "canonical_url": "https://chatgpt.com/c/runtime-create-846",
                "reservation_ref": reservation_ref,
                "observation_generation": 1,
                "observed_at": now + 1,
            }),
        )
        .await;
        let session_ref = created["resource"]["resource_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(created["reservation"]["state"], "materialized");

        let evidence = json!({
            "actuation_id": command["actuation_id"],
            "observed_generation": 1,
            "command_accepted": true,
            "browser_online": true,
            "resource_available": true,
            "rejected": false,
            "stable_resource_ref_observed": true,
            "lifecycle_observed": true,
            "canonical_url_observed": true,
            "accepted_message_observed": true,
            "message_baseline_advanced": true,
            "reasoning_effort_readback": null,
            "required_apps_readback": [],
            "generation_owner": 1,
            "generation_status_observed": true,
            "generation_stopped": false,
            "result": {
                "accepted_user_message_ref": "provider-user-runtime-create",
                "accepted_user_text_sha256": crate::mcp::browser_sha256(first_message.trim()),
                "accepted_user_body_sha256": crate::mcp::browser_sha256(first_message.trim()),
                "accepted_user_text_canonical_sha256": crate::mcp::browser_sha256(first_message.trim()),
                "accepted_user_body_canonical_sha256": crate::mcp::browser_sha256(first_message.trim()),
            }
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/extension/browser/actuation")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(evidence.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let created_result = pending_create.await.unwrap();
        assert_eq!(created_result["ok"], true, "{created_result}");
        assert_eq!(created_result["delivery_state"], "applied");
        assert_eq!(created_result["session_ref"], session_ref.as_str());

        // The create's own settlement is now the session's source-turn evidence,
        // even though the tab never ran the visible-turn watcher.
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_source_turn(
                    &mcp::source_turn_sha256(first_message),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64
                )
                .unwrap(),
            (session_ref.clone(), 1)
        );

        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_RuntimeCreate1",
                    "connector_id": "conn_RuntimeCreate1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-runtime-create-1"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];

        // ChatGPT dispatches its own tool call from that conversation: the exact
        // created turn binds the caller to the created session.
        let bound = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run the t259 lane",
                "idempotency_key": "runtime-create-dispatch-1",
                "current_user_message": format!("  {first_message}  "),
            }),
        )
        .await;
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(bound["parent_session"], json!({"bound": true}), "{bound}");
        assert_eq!(bound["task"]["parent_session_ref"], session_ref.as_str());
        assert_eq!(bound["task"]["workspace_id"], "w1");

        // #837's automatic chain now exists for the created conversation, which
        // is what 接力 resolves against.
        let continuity_id = store
            .lock()
            .unwrap()
            .continuity_for_conversation("runtime-create-846")
            .unwrap()
            .expect("a bound dispatch must own a durable continuity chain");
        assert!(
            continuity_id.starts_with("hc:auto:"),
            "unexpected continuity id {continuity_id}"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_for_conversation("https://chatgpt.com/c/runtime-create-846")
                .unwrap(),
            Some(continuity_id.clone())
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .continuity_for_provider_session("chatgpt", &session_ref)
                .unwrap(),
            Some(continuity_id)
        );

        // A turn the runtime never delivered to this session stays unbound: the
        // recorded create turn is evidence of exact delivery, not a licence to
        // bind arbitrary caller text.
        let unbound = webchat_tool_call(
            app,
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run an unrelated lane",
                "idempotency_key": "runtime-create-dispatch-2",
                "current_user_message": "从未提交过的消息",
            }),
        )
        .await;
        assert_eq!(unbound["ok"], true, "{unbound}");
        assert!(unbound["task"]["parent_session_ref"].is_null());
        assert_eq!(unbound["parent_session"]["bound"], false);
        assert_eq!(unbound["parent_session"]["reason"], "source_turn_not_found");
        assert_dispatch_diagnostic(
            &unbound["parent_session"]["diagnostic"],
            "从未提交过的消息",
            Some(first_message),
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `tools/call` with an explicit tool name. `webchat_tool_call` always
    /// posts `herdr_call`, which never enters the public `herdr_prompt` arm.
    async fn webchat_named_tool_call(
        app: axum::Router,
        headers: &[(&str, String)],
        name: &str,
        arguments: Value,
    ) -> Value {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(AUTHORIZATION, "Bearer test-token")
            .header(CONTENT_TYPE, "application/json")
            .header("user-agent", "openai-mcp/1.0.0");
        for (header, value) in headers {
            builder = builder.header(*header, value.as_str());
        }
        let request = builder
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let envelope: Value = serde_json::from_slice(&body).unwrap();
        let text = envelope["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[tokio::test]
    async fn webchat_herdr_prompt_reports_the_binding_it_did_not_perform() {
        // #770: `herdr_prompt` never binds a parent session. A WebChat caller
        // must still receive the fact, otherwise the model believes the
        // dispatch is bound and never switches to the evidence-based
        // `agent.task.dispatch` path.
        let root = test_root("herdr-prompt-parent-session-fact");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut script = Vec::new();
        for index in 0..4 {
            let seq = 4 + index * 2;
            script.push(json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": seq}}));
            script.push(json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": seq + 1}}}));
        }
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(script);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "promptfact", now).await;
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "promptfact",
            "派发一个任务给 pi",
            now,
        )
        .await;
        let principal = "connector:conn_PromptFact1";
        let opaque = "opaque-prompt-fact-1";
        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": principal,
                    "connector_id": "conn_PromptFact1",
                    "grant_generation": 1
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];

        // Unmapped WebChat caller: the prompt still dispatches, and the fact
        // names the tool that cannot bind plus the call that can.
        let unbound = webchat_named_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_prompt",
            json!({
                "target": "w1:p1",
                "text": "run the unbound prompt lane",
                "idempotency_key": "prompt-fact-unbound",
            }),
        )
        .await;
        assert_eq!(unbound["ok"], true, "{unbound}");
        assert!(unbound["task"]["parent_session_ref"].is_null());
        assert_eq!(unbound["parent_session"]["bound"], false);
        assert_eq!(unbound["parent_session"]["reason"], "tool_does_not_bind");
        let message = unbound["parent_session"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            message.contains("herdr_mcp.agent.task.dispatch")
                && message.contains("current_user_message"),
            "the fact must name the binding call: {message}"
        );

        // The same caller after a durable mapping exists: the reused mapping is
        // reported, still without echoing the session ref into the fact.
        store
            .lock()
            .unwrap()
            .bind_browser_caller_session(principal, "chatgpt", opaque, &session_ref, now)
            .unwrap();
        let bound = webchat_named_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_prompt",
            json!({
                "target": "w1:p1",
                "text": "run the bound prompt lane",
                "idempotency_key": "prompt-fact-bound",
            }),
        )
        .await;
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(bound["parent_session"], json!({"bound": true}));
        assert_eq!(bound["task"]["parent_session_ref"], session_ref);

        // A local caller has no WebChat conversation: unchanged result shape.
        let local = webchat_named_tool_call(
            app.clone(),
            &[],
            "herdr_prompt",
            json!({
                "target": "w1:p1",
                "text": "run the local prompt lane",
                "idempotency_key": "prompt-fact-local",
            }),
        )
        .await;
        assert_eq!(local["ok"], true, "{local}");
        assert!(local.get("parent_session").is_none());
        assert!(local["task"]["parent_session_ref"].is_null());

        // A replay reports the task that was actually stored: the first prompt
        // ran before the mapping existed, so its replayed result must not claim
        // the mapping this call would have reused.
        let replay = webchat_named_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_prompt",
            json!({
                "target": "w1:p1",
                "text": "run the unbound prompt lane",
                "idempotency_key": "prompt-fact-unbound",
            }),
        )
        .await;
        assert_eq!(replay["ok"], true, "{replay}");
        assert!(replay["task"]["parent_session_ref"].is_null());
        assert_eq!(replay["parent_session"]["bound"], false);
        assert_eq!(replay["parent_session"]["reason"], "tool_does_not_bind");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn webchat_dispatch_keeps_the_typed_rejection_for_historical_duplicate_sessions() {
        // #734/#740: one canonical URL can keep two historical session rows after
        // re-parenting or a device re-registration while none of them is current.
        // The #771 classification must not turn that observe rejection into
        // `browser_canonical_url_ambiguous` (409): the extension retries only on
        // `browser_source_session_not_found`, so the typed 404 rejection and the
        // generic unbound reason must both survive.
        const SHARED_URL: &str = "https://chatgpt.com/c/historical-duplicate-771";
        let root = test_root("webchat-dispatch-historical-duplicate");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(vec![
            json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
            json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
        ]);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "historical-dup", now).await;
        let (app, session_a) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "historical-dup-a",
            "第一条历史消息",
            now,
        )
        .await;
        let (app, session_b) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "historical-dup-b",
            "第二条历史消息",
            now,
        )
        .await;
        // Both disposable locators are repointed at the one conversation URL,
        // then a newer provider generation makes both session rows historical.
        {
            let mut guard = store.lock().unwrap();
            guard
                .upsert_browser_resource_locator(&session_a, SHARED_URL, 1, now)
                .unwrap();
            guard
                .upsert_browser_resource_locator(&session_b, SHARED_URL, 1, now)
                .unwrap();
            assert!(
                guard
                    .browser_session_ref_for_canonical_url(SHARED_URL)
                    .is_err(),
                "two sessions for one URL are strictly ambiguous"
            );
        }
        let app =
            observe_chatgpt_provider_generation(app, &profile_seed, &endpoint_ref, 2, now).await;

        let text = "历史重复会话里的消息";
        let response = app
            .clone()
            .oneshot(registry_request(json!({
                "operation": "source_turn.observe",
                "canonical_url": SHARED_URL,
                "user_text": text,
                "observed_at": now,
            })))
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let rejected: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the extension retry path requires the typed registration rejection: {rejected}"
        );
        assert_eq!(rejected["code"], "browser_source_session_not_found");
        assert!(
            !store.lock().unwrap().browser_source_turn_unregistered(
                "chatgpt",
                &mcp::source_turn_sha256(text),
                now
            ),
            "a URL whose session rows exist but are not current is never recorded as unregistered"
        );

        // The dispatch of that text stays on the generic reason.
        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_HistoricalDup1",
                    "connector_id": "conn_HistoricalDup1",
                    "grant_generation": 1,
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-historical-dup-1"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let miss = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch from a historical duplicate",
                "idempotency_key": "historical-dup-dispatch-1",
                "current_user_message": text,
            }),
        )
        .await;
        assert_eq!(miss["ok"], true, "{miss}");
        assert!(miss["task"]["parent_session_ref"].is_null());
        assert_eq!(miss["parent_session"]["bound"], false);
        assert_eq!(miss["parent_session"]["reason"], "source_turn_not_found");
        assert!(miss["parent_session"].get("message").is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    /// user WebChat caller | Given the Edge marker says the caller browser is on another device | When agent.task.dispatch carries current_user_message | Then the dispatch still succeeds but reports caller_browser_on_other_device without a source-turn lookup
    #[tokio::test]
    async fn webchat_dispatch_reports_a_caller_browser_on_another_device() {
        // #774: the source turn exists only in the runtime of the device whose
        // browser hosts the chat. When the Edge says the routed device is not
        // that device, the lookup can never succeed here, so the fact names the
        // device flag instead of the misleading `source_turn_not_found`.
        fn edge_headers(
            marker: Option<&str>,
            opaque: &str,
            endpoint_ref: &str,
        ) -> Vec<(&'static str, String)> {
            let mut headers = vec![
                (
                    "x-herdr-edge-expected-runtime-generation",
                    "rust-caller-grant-proof".to_owned(),
                ),
                (
                    "x-herdr-edge-webchat-authorization",
                    json!({
                        "principal_ref": "connector:conn_CallerBrowser1",
                        "connector_id": "conn_CallerBrowser1",
                        "grant_generation": 1,
                    })
                    .to_string(),
                ),
                (
                    "x-herdr-edge-browser-caller-session",
                    json!({"provider": "chatgpt", "opaque_session_id": opaque}).to_string(),
                ),
                (
                    "x-herdr-edge-webchat-control-grants",
                    json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
                ),
            ];
            if let Some(value) = marker {
                headers.push((
                    "x-herdr-edge-caller-browser-on-other-device",
                    value.to_owned(),
                ));
            }
            headers
        }

        let root = test_root("webchat-dispatch-caller-browser-other-device");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut script = Vec::new();
        for index in 0..4 {
            let seq = 8 + index * 2;
            script.push(json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": seq}}));
            script.push(json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": seq + 1}}}));
        }
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(script);
        let mut state = dispatch_test_state(&root, &socket);
        // The same state over the bearer TCP listener: the reserved handoff
        // headers are admitted only from the 0600 Unix IPC listener. Built
        // before the trusted-IPC bit is set, so this router is the TCP surface.
        let tcp = candidate_router(state.clone());
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "caller-browser", now).await;
        let turn = "这条消息来自另一个设备上的浏览器";
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "caller-browser",
            turn,
            now,
        )
        .await;

        // The exact turn is observed in this runtime, so the only reason not to
        // bind is the Edge marker. The dispatch itself must still succeed and
        // the fact must name the remedy, not a digest miss.
        let elsewhere = webchat_tool_call(
            app.clone(),
            &edge_headers(Some("true"), "opaque-caller-browser-other", &endpoint_ref),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch to the wrong device",
                "idempotency_key": "caller-browser-other-device-1",
                "current_user_message": turn,
            }),
        )
        .await;
        assert_eq!(elsewhere["ok"], true, "{elsewhere}");
        assert!(
            elsewhere["task_id"].is_string(),
            "the dispatch is never failed"
        );
        assert!(elsewhere["task"]["parent_session_ref"].is_null());
        assert_eq!(elsewhere["parent_session"]["bound"], false, "{elsewhere}");
        assert_eq!(
            elsewhere["parent_session"]["reason"],
            "caller_browser_on_other_device"
        );
        let message = elsewhere["parent_session"]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(message.contains("hosts_caller_browser"), "{elsewhere}");
        assert!(message.contains("herdr_devices"), "{elsewhere}");
        assert!(
            elsewhere["parent_session"].get("diagnostic").is_none(),
            "no source-turn lookup means no digest diagnostic: {elsewhere}"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_CallerBrowser1",
                    "chatgpt",
                    "opaque-caller-browser-other"
                )
                .unwrap(),
            None,
            "the other-device path must not write or retarget a caller mapping"
        );

        // Absent marker keeps today's behavior: the same turn binds normally.
        let here = webchat_tool_call(
            app.clone(),
            &edge_headers(None, "opaque-caller-browser-here", &endpoint_ref),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch to the hosting device",
                "idempotency_key": "caller-browser-same-device-2",
                "current_user_message": turn,
            }),
        )
        .await;
        assert_eq!(here["ok"], true, "{here}");
        assert_eq!(here["parent_session"], json!({"bound": true}));
        assert_eq!(here["task"]["parent_session_ref"], session_ref);

        // The marker only means something for turn evidence: without
        // current_user_message the dispatch keeps its previous fact shape.
        let no_turn = webchat_tool_call(
            app.clone(),
            &edge_headers(Some("true"), "opaque-caller-browser-no-turn", &endpoint_ref),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch without turn evidence",
                "idempotency_key": "caller-browser-no-turn-3",
            }),
        )
        .await;
        assert_eq!(no_turn["ok"], true, "{no_turn}");
        assert!(no_turn.get("parent_session").is_none(), "{no_turn}");

        // The marker is a boolean, never an identifier: anything else is a
        // malformed trusted caller context and is refused before dispatch.
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(AUTHORIZATION, "Bearer test-token")
            .header(CONTENT_TYPE, "application/json")
            .header("user-agent", "openai-mcp/1.0.0");
        for (name, value) in edge_headers(
            Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            "opaque-caller-browser-invalid",
            &endpoint_ref,
        ) {
            builder = builder.header(name, value);
        }
        // A bearer TCP caller cannot elevate the reserved handoff headers, so the
        // marker is ignored there and the dispatch keeps its previous fact shape.
        let over_tcp = webchat_tool_call(
            tcp,
            &edge_headers(Some("true"), "opaque-caller-browser-tcp", &endpoint_ref),
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch over bearer TCP",
                "idempotency_key": "caller-browser-tcp-marker-5",
                "current_user_message": turn,
            }),
        )
        .await;
        assert_eq!(over_tcp["ok"], true, "{over_tcp}");
        assert!(
            over_tcp.get("parent_session").is_none(),
            "TCP ignores the reserved caller headers, so the marker must not produce a binding fact: {over_tcp}"
        );

        let rejected = app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 9,
                            "method": "tools/call",
                            "params": {"name": "herdr_call", "arguments": {
                                "method": "herdr_mcp.agent.task.dispatch",
                                "params": json!({
                                    "target": "w1:p1",
                                    "text": "dispatch with a device id marker",
                                    "idempotency_key": "caller-browser-invalid-marker-4",
                                    "current_user_message": turn,
                                }).to_string(),
                            }}
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(socket);
    }

    #[tokio::test]
    async fn webchat_dispatch_reports_an_unregistered_source_session() {
        // #771: the first message of a brand-new chat is delivered while the
        // conversation's `/c/<id>` session has no row yet, so the extension's
        // `source_turn.observe` is rejected. The dispatch of that exact turn is
        // unbound either way, but the reason must say the session is not
        // registered yet instead of implying the text did not match.
        let root = test_root("webchat-dispatch-source-session-unregistered");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut script = Vec::new();
        for index in 0..4 {
            let seq = 4 + index * 2;
            script.push(json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": seq}}));
            script.push(json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": seq + 1}}}));
        }
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(script);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store = state.state_store.clone();
        let app = candidate_router(state);
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "unregistered", now).await;
        let edge_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_Unregistered1",
                    "connector_id": "conn_Unregistered1",
                    "grant_generation": 1,
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-unregistered-1"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{"endpoint_ref": endpoint_ref, "provider": "chatgpt"}]).to_string(),
            ),
        ];
        let first_turn = "新对话的第一条消息";
        let unregistered_url = "https://chatgpt.com/c/brand-new-771";

        // The extension delivers the first turn before the conversation has a
        // session row; the registry rejects the observation.
        let response = app
            .clone()
            .oneshot(registry_request(json!({
                "operation": "source_turn.observe",
                "canonical_url": unregistered_url,
                "user_text": first_turn,
                "observed_at": now,
            })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let rejected: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(rejected["code"], "browser_source_session_not_found");

        // That exact turn still dispatches, unbound but with the actionable
        // reason and hint.
        let miss = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch from the first turn",
                "idempotency_key": "unregistered-dispatch-1",
                "current_user_message": first_turn,
            }),
        )
        .await;
        assert_eq!(miss["ok"], true, "{miss}");
        assert!(miss["task"]["parent_session_ref"].is_null());
        assert_eq!(miss["parent_session"]["bound"], false);
        assert_eq!(
            miss["parent_session"]["reason"],
            "source_session_not_registered"
        );
        assert!(
            miss["parent_session"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("not registered")),
            "the fact must say the session is not registered yet: {miss}"
        );
        assert_dispatch_diagnostic(&miss["parent_session"]["diagnostic"], first_turn, None);

        // A turn the extension never delivered keeps the generic reason: the
        // record is proof about one exact turn, not about the caller.
        let other = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch of a different turn",
                "idempotency_key": "unregistered-dispatch-2",
                "current_user_message": "另一条从未观察的消息",
            }),
        )
        .await;
        assert_eq!(other["ok"], true, "{other}");
        assert!(other["task"]["parent_session_ref"].is_null());
        assert_eq!(
            other["parent_session"],
            json!({
                "bound": false,
                "reason": "source_turn_not_found",
                "diagnostic": {
                    "canonical_prefix": "另一条从未观察的消息",
                    "canonical_sha256_prefix": &mcp::source_turn_sha256("另一条从未观察的消息")[..12],
                    "latest_source_turn_sha256_prefix": null,
                }
            })
        );

        // The record is keyed by provider plus canonical turn digest, so it
        // aliases: a caller that is mapped to a *different* conversation (whose
        // stored turn differs) also reports `source_session_not_registered` for
        // this text inside the TTL. The alias only changes the reason — the
        // dispatch stays unbound and nothing is stamped.
        let (app, alias_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "unregistered-alias",
            "另一个会话的消息",
            now,
        )
        .await;
        store
            .lock()
            .unwrap()
            .bind_browser_caller_session(
                "connector:conn_Unregistered1",
                "chatgpt",
                "opaque-unregistered-alias",
                &alias_session,
                now,
            )
            .unwrap();
        let alias_headers = vec![
            edge_headers[0].clone(),
            edge_headers[1].clone(),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-unregistered-alias"})
                    .to_string(),
            ),
            edge_headers[3].clone(),
        ];
        let aliased = webchat_tool_call(
            app.clone(),
            &alias_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch of the aliased turn",
                "idempotency_key": "unregistered-dispatch-4",
                "current_user_message": first_turn,
            }),
        )
        .await;
        assert_eq!(aliased["ok"], true, "{aliased}");
        assert!(aliased["task"]["parent_session_ref"].is_null());
        assert_eq!(aliased["parent_session"]["bound"], false);
        assert_eq!(
            aliased["parent_session"]["reason"],
            "source_session_not_registered"
        );
        assert_eq!(
            store
                .lock()
                .unwrap()
                .resolve_browser_caller_session(
                    "connector:conn_Unregistered1",
                    "chatgpt",
                    "opaque-unregistered-alias"
                )
                .unwrap(),
            Some(alias_session),
            "the alias reason must never retarget or drop a caller mapping"
        );

        // Once the conversation registers its session and the turn, the same
        // caller binds normally: the diagnostic record never blocks binding.
        let (app, session_ref) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "unregistered",
            first_turn,
            now,
        )
        .await;
        let bound = webchat_tool_call(
            app.clone(),
            &edge_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "dispatch after registration",
                "idempotency_key": "unregistered-dispatch-3",
                "current_user_message": first_turn,
            }),
        )
        .await;
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(bound["parent_session"], json!({"bound": true}));
        assert_eq!(bound["task"]["parent_session_ref"], session_ref);

        let _ = std::fs::remove_dir_all(root);
    }

    // #936: same process-global env guard as
    // `herdr_call_local_skill_load_round_trips_through_rust_http_without_socket`.
    #[test]
    fn webchat_cross_device_relayed_source_turn_binds_and_preserves_n_minus_1_fallback() {
        let _guard = crate::test_env::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(
            webchat_cross_device_relayed_source_turn_binds_and_preserves_n_minus_1_fallback_body(),
        );
    }

    async fn webchat_cross_device_relayed_source_turn_binds_and_preserves_n_minus_1_fallback_body()
    {
        let root = test_root("webchat-cross-device-relayed-source-turn");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut script = Vec::new();
        for index in 0..8 {
            let seq = 4 + index * 2;
            script.push(json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": seq}}));
            script.push(json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": seq + 1}}}));
        }
        let (socket, _sock_guard, _herdr_requests) = spawn_scripted_herdr_socket(script);
        let mut state = dispatch_test_state(&root, &socket);
        state.trusted_extension_ipc = true;
        let store_for_assertions = state.state_store.clone();
        let tcp_state = {
            let mut s = state.clone();
            s.trusted_extension_ipc = false;
            s
        };
        let app = candidate_router(state);
        let tcp_app = candidate_router(tcp_state.clone());

        // 1. Verify source_turn.observe returns relayed_source_turn_candidate summary
        let (app, profile_seed, endpoint_ref, account_ref) =
            register_chatgpt_endpoint(app, "cross-dev-source", now).await;
        let (app, local_observed_session) = observe_chatgpt_session_source_turn(
            app,
            &profile_seed,
            &endpoint_ref,
            &account_ref,
            "local-source-conv",
            "本地观察的源回合",
            now,
        )
        .await;
        let observe_resp = app
            .clone()
            .oneshot(registry_request(json!({
                "operation": "source_turn.observe",
                "endpoint_ref": endpoint_ref,
                "profile_seed": profile_seed,
                "canonical_url": "https://chatgpt.com/c/dispatch-local-source-conv",
                "user_text": "本地观察的源回合",
                "observed_at": now,
            })))
            .await
            .unwrap();
        assert_eq!(observe_resp.status(), StatusCode::OK);
        let observe_body = observe_resp.into_body().collect().await.unwrap().to_bytes();
        let observe_json: Value = serde_json::from_slice(&observe_body).unwrap();
        assert_eq!(observe_json["ok"], true);
        let candidate = &observe_json["relayed_source_turn_candidate"];
        assert_eq!(
            candidate["owning_device_id"],
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(candidate["session_ref"], local_observed_session);
        assert_eq!(
            candidate["user_text_sha256"],
            mcp::source_turn_sha256("本地观察的源回合")
        );
        assert_eq!(candidate["provider"], "chatgpt");
        assert_eq!(candidate["ttl_ms"], mcp::RELAYED_SOURCE_TURN_DEFAULT_TTL_MS);

        // 2. Cross-device dispatch with valid relayed_source_turn binds remote session_ref & owning_device_id
        let remote_session_ref = "br_remote_device_a_session_921";
        let owning_device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let turn_text = "从 Air 浏览器派发到 MBP 的跨设备任务";
        let turn_digest = mcp::source_turn_sha256(turn_text);
        let base_headers = vec![
            (
                "x-herdr-edge-expected-runtime-generation",
                "rust-caller-grant-proof".to_owned(),
            ),
            (
                "x-herdr-edge-webchat-authorization",
                json!({
                    "principal_ref": "connector:conn_CrossDevice921",
                    "connector_id": "conn_CrossDevice921",
                    "grant_generation": 1,
                })
                .to_string(),
            ),
            (
                "x-herdr-edge-browser-caller-session",
                json!({"provider": "chatgpt", "opaque_session_id": "opaque-cross-device-921"})
                    .to_string(),
            ),
            (
                "x-herdr-edge-webchat-control-grants",
                json!([{
                    "endpoint_ref": "bep_remote_air",
                    "provider": "chatgpt",
                    "device_id": owning_device_id,
                }])
                .to_string(),
            ),
            (
                "x-herdr-edge-caller-browser-on-other-device",
                "true".to_owned(),
            ),
        ];
        let mut cross_headers = base_headers.clone();
        cross_headers.push((
            "x-herdr-edge-relayed-source-turn",
            json!({
                "owning_device_id": owning_device_id,
                "session_ref": remote_session_ref,
                "user_text_sha256": turn_digest,
                "expected_generation": 3,
                "observed_at": now - 1_000,
                "expires_at": now + 60_000,
                "provider": "chatgpt",
                "endpoint_ref": "bep_remote_air",
            })
            .to_string(),
        ));

        let bound = webchat_tool_call(
            app.clone(),
            &cross_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run cross-device task",
                "idempotency_key": "cross-dev-dispatch-1",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(
            bound["parent_session"],
            json!({
                "bound": true,
                "session_ref": remote_session_ref,
                "owning_device_id": owning_device_id,
                "cross_device": true,
            })
        );
        assert_eq!(bound["task"]["parent_session_ref"], remote_session_ref);
        assert_eq!(bound["task"]["parent_session_device_id"], owning_device_id);
        let task_id = bound["task"]["task_id"].as_str().unwrap().to_owned();

        // 3. Idempotent replay preserves cross-device parent_session and parent_session_device_id
        let replay = webchat_tool_call(
            app.clone(),
            &cross_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "run cross-device task",
                "idempotency_key": "cross-dev-dispatch-1",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(
            replay["parent_session"],
            json!({
                "bound": true,
                "session_ref": remote_session_ref,
                "owning_device_id": owning_device_id,
                "cross_device": true,
            })
        );
        assert_eq!(replay["task"]["parent_session_device_id"], owning_device_id);

        // 3b. A public TCP herdr_prompt replay carries no browser context; it must
        // read/enrich the stored parent session instead of overwriting it with NULL.
        let prompt_replay = rpc_request(
            Method::POST,
            "/mcp",
            Some(json!({
                "jsonrpc": "2.0",
                "id": 927,
                "method": "tools/call",
                "params": {
                    "name": "herdr_prompt",
                    "arguments": {
                        "target": "w1:p1",
                        "text": "run cross-device task",
                        "idempotency_key": "cross-dev-dispatch-1"
                    }
                }
            })),
            &[("user-agent", "openai-mcp/1.0.0")],
        );
        let response = candidate_router(tcp_state.clone())
            .oneshot(prompt_replay)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let text = payload["result"]["content"][0]["text"].as_str().unwrap();
        let prompt_replay: Value = serde_json::from_str(text).unwrap();
        assert_eq!(prompt_replay["idempotent_replay"], true, "{prompt_replay}");
        assert_eq!(prompt_replay["task"]["task_id"], task_id);
        assert_eq!(
            prompt_replay["task"]["parent_session_device_id"], owning_device_id,
            "replay must keep the durable device id"
        );
        assert_eq!(
            store_for_assertions
                .lock()
                .unwrap()
                .agent_task_parent_session(&task_id)
                .unwrap(),
            Some((
                Some(remote_session_ref.to_owned()),
                Some(owning_device_id.to_owned())
            )),
            "a replay without browser context must never erase the stored parent session"
        );

        // 4. agent.task.status exposes parent_session_device_id for the cross-device bound caller
        let status = webchat_tool_call(
            app.clone(),
            &cross_headers,
            "herdr_mcp.agent.task.status",
            json!({"task_id": task_id}),
        )
        .await;
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["task"]["parent_session_ref"], remote_session_ref);
        assert_eq!(status["task"]["parent_session_device_id"], owning_device_id);

        // 5. Digest mismatch, expired TTL, and missing grant fail closed
        let digest_miss = webchat_tool_call(
            app.clone(),
            &cross_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "wrong turn text",
                "idempotency_key": "cross-dev-dispatch-miss",
                "current_user_message": "不匹配的文本",
            }),
        )
        .await;
        assert_eq!(digest_miss["parent_session"]["bound"], false);
        assert_eq!(
            digest_miss["parent_session"]["reason"],
            "source_turn_not_found"
        );

        let mut expired_headers = base_headers.clone();
        expired_headers.push((
            "x-herdr-edge-relayed-source-turn",
            json!({
                "owning_device_id": owning_device_id,
                "session_ref": remote_session_ref,
                "user_text_sha256": turn_digest,
                "expected_generation": 3,
                "observed_at": now - 120_000,
                "expires_at": now - 1_000,
                "provider": "chatgpt",
            })
            .to_string(),
        ));
        let expired = webchat_tool_call(
            app.clone(),
            &expired_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "expired relayed turn",
                "idempotency_key": "cross-dev-dispatch-expired",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(expired["parent_session"]["bound"], false);
        assert_eq!(expired["parent_session"]["reason"], "source_turn_stale");

        let mut no_grant_headers = cross_headers.clone();
        no_grant_headers.retain(|(k, _)| *k != "x-herdr-edge-webchat-control-grants");
        let missing_grant = webchat_tool_call(
            app.clone(),
            &no_grant_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "no grant",
                "idempotency_key": "cross-dev-dispatch-nogrant",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(missing_grant["parent_session"]["bound"], false);
        assert_eq!(missing_grant["parent_session"]["reason"], "grant_missing");

        // Grant without device_id or with a mismatched device_id must also fail closed as grant_missing
        let mut wrong_device_grant_headers = cross_headers.clone();
        wrong_device_grant_headers.retain(|(k, _)| *k != "x-herdr-edge-webchat-control-grants");
        wrong_device_grant_headers.push((
            "x-herdr-edge-webchat-control-grants",
            json!([
                {"endpoint_ref": "bep_remote_air", "provider": "chatgpt"},
                {"endpoint_ref": "bep_remote_air", "provider": "chatgpt", "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FB0"}
            ])
            .to_string(),
        ));
        let wrong_device_grant = webchat_tool_call(
            app.clone(),
            &wrong_device_grant_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "wrong device grant",
                "idempotency_key": "cross-dev-dispatch-wrong-dev-grant",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(wrong_device_grant["parent_session"]["bound"], false);
        assert_eq!(
            wrong_device_grant["parent_session"]["reason"],
            "grant_missing"
        );

        // 6. N-1 fallback: caller_browser_on_other_device == true with NO relayed_source_turn
        let n_minus_1 = webchat_tool_call(
            app.clone(),
            &base_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "n-1 edge without relayed_source_turn",
                "idempotency_key": "cross-dev-dispatch-n-minus-1",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(n_minus_1["ok"], true);
        assert_eq!(n_minus_1["parent_session"]["bound"], false);
        assert_eq!(
            n_minus_1["parent_session"]["reason"],
            "caller_browser_on_other_device"
        );

        // 7. Untrusted TCP bearer listener ignores spoofed x-herdr-edge-relayed-source-turn
        let tcp_spoof = webchat_tool_call(
            tcp_app,
            &cross_headers,
            "herdr_mcp.agent.task.dispatch",
            json!({
                "target": "w1:p1",
                "text": "tcp spoof attempt",
                "idempotency_key": "cross-dev-dispatch-tcp-spoof",
                "current_user_message": turn_text,
            }),
        )
        .await;
        assert_eq!(tcp_spoof["ok"], true);
        assert!(tcp_spoof["task"]["parent_session_ref"].is_null());
        assert!(tcp_spoof.get("parent_session").is_none());

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(socket);
    }

    /// #768: after startup, one in-process config change must stop every
    /// candidate entrypoint before its handler runs, on both transports.
    ///
    /// Each probe sends a body its handler would reject with 400, so a 409 is
    /// proof that the shared router gate refused the request first. The
    /// admitted selection is `tui`; the drift selects `herdr-core`. The drift is
    /// written to the config file each router pinned at construction, so the
    /// test needs no process-global environment mutation.
    #[cfg(unix)]
    #[test]
    fn candidate_transports_fail_closed_after_startup_backend_drift() {
        let root = test_root("candidate-backend-drift");
        let tcp_root = root.join("tcp");
        let ipc_root = root.join("ipc");
        let snapshot = json!({"workspaces": [], "panes": [], "agents": [], "tabs": []});
        let tcp = candidate_router(test_state_with_snapshot(&tcp_root, snapshot.clone()));
        let mut extension_state = test_state_with_snapshot(&ipc_root, snapshot);
        extension_state.trusted_extension_ipc = true;
        let ipc = candidate_router(extension_state);
        let tcp_config = tcp_root.join("config.json");
        let ipc_config = ipc_root.join("config.json");
        let core_config =
            br#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/tmp/herdr-core-drift-probe.sock"}}"#;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let malformed = |path: &str, bearer: bool| {
                let mut builder = Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json");
                if bearer {
                    builder = builder.header(AUTHORIZATION, "Bearer test-token");
                }
                builder.body(Body::from("{not-json")).unwrap()
            };

            // Baseline: every route reaches its handler while the pinned config
            // still matches the admitted selection.
            let health = tcp
                .clone()
                .oneshot(rpc_request(Method::GET, "/health", None, &[]))
                .await
                .unwrap();
            assert_eq!(health.status(), StatusCode::OK);
            let events = tcp
                .clone()
                .oneshot(rpc_request(Method::GET, "/push/events", None, &[]))
                .await
                .unwrap();
            assert_eq!(events.status(), StatusCode::OK);
            assert_eq!(
                tcp.clone()
                    .oneshot(malformed("/mcp", true))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                ipc.clone()
                    .oneshot(malformed("/extension/control/action", false))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                ipc.clone()
                    .oneshot(malformed("/extension/browser/actuation", false))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        });

        // The operator edits the runtime backend while the process keeps running.
        std::fs::write(&tcp_config, core_config).unwrap();
        std::fs::write(&ipc_config, core_config).unwrap();

        runtime.block_on(async {
            let malformed = |path: &str, bearer: bool| {
                let mut builder = Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json");
                if bearer {
                    builder = builder.header(AUTHORIZATION, "Bearer test-token");
                }
                builder.body(Body::from("{not-json")).unwrap()
            };

            // `/health` is the readiness probe: not ready, never `ok: true`.
            let health = tcp
                .clone()
                .oneshot(rpc_request(Method::GET, "/health", None, &[]))
                .await
                .unwrap();
            assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = health.into_body().collect().await.unwrap().to_bytes();
            let health: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(health["ok"], false, "{health}");
            assert_eq!(
                health["code"],
                crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
                "{health}"
            );
            assert!(
                health["message"]
                    .as_str()
                    .unwrap()
                    .contains("restart the runtime"),
                "{health}"
            );

            // Direct HTTP MCP, SSE, trusted-IPC browser control and actuation
            // are all refused at the entrypoint on the same drift.
            for (label, response) in [
                (
                    "mcp",
                    tcp.clone().oneshot(malformed("/mcp", true)).await.unwrap(),
                ),
                (
                    "sse",
                    tcp.clone()
                        .oneshot(rpc_request(Method::GET, "/push/events", None, &[]))
                        .await
                        .unwrap(),
                ),
                (
                    "control",
                    ipc.clone()
                        .oneshot(malformed("/extension/control/action", false))
                        .await
                        .unwrap(),
                ),
                (
                    "actuation",
                    ipc.clone()
                        .oneshot(malformed("/extension/browser/actuation", false))
                        .await
                        .unwrap(),
                ),
            ] {
                assert_eq!(response.status(), StatusCode::CONFLICT, "{label}");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let payload: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(payload["ok"], false, "{label}: {payload}");
                assert_eq!(payload["retryable"], false, "{label}: {payload}");
                assert_eq!(
                    payload["delivery_state"], "not_delivered",
                    "{label}: {payload}"
                );
                assert_eq!(
                    payload["code"],
                    crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
                    "{label}: {payload}"
                );
                assert!(
                    payload["message"]
                        .as_str()
                        .unwrap()
                        .contains("restart the runtime"),
                    "{label}: {payload}"
                );
            }
        });

        std::fs::remove_dir_all(root).ok();
    }

    /// user unpinned tools/call admission | Given a `test_state`-pinned TUI
    /// router | When a parallel-style test switches
    /// `HERDR_MCP_RUNTIME_BACKEND` to `herdr-core` mid-window | Then tool
    /// admission keeps the pinned startup inputs and the call reaches its own
    /// result instead of failing with `invalid_runtime_backend` (#991).
    ///
    /// Before the fix, `public_tool_route` re-read the live process
    /// environment on every request, so this env window would have drifted the
    /// `tools/call` admission even though the transport gate was already
    /// pinned. `decision_gates::RESOLVE` is the probe: deterministic, requires
    /// no live Herdr socket, and its refusal is distinguishable from the
    /// admission envelope. Both the plain `test_state` router and the
    /// production-shaped `dispatch_test_state` router are covered.
    #[test]
    fn tools_call_admission_reads_pinned_config_not_process_env() {
        let _guard = crate::test_env::lock();
        let root = test_root("tools-call-pinned-admission");
        let app = candidate_router(test_state(&root.join("tcp")));
        let dispatch_app = candidate_router(dispatch_test_state(
            &root.join("dispatch"),
            &root.join("missing-herdr.sock"),
        ));
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_RUNTIME_BACKEND", "herdr-core");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let resolve = |gate_id: &str| {
                json!({"gate_id": gate_id, "resolution": "continue", "human": true})
            };
            let plain = call_public_tool(
                &app,
                "herdr_call",
                json!({"method": crate::prompt::decision_gates::RESOLVE, "params": resolve("g1")}),
            )
            .await;
            assert_eq!(plain["code"], "gate_resolution_requires_human", "{plain}");
            assert_ne!(plain["code"], "invalid_runtime_backend", "{plain}");
            let dispatch = call_public_tool(
                &dispatch_app,
                "herdr_call",
                json!({"method": crate::prompt::decision_gates::RESOLVE, "params": resolve("g2")}),
            )
            .await;
            assert_eq!(
                dispatch["code"], "gate_resolution_requires_human",
                "{dispatch}"
            );
        });
        unsafe {
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// user pinned tools/call admission | Given a router that adopted the
    /// ambient `tui` admission | When its pinned config is edited to
    /// `herdr-core` mid-flight | Then `tools/call` still fails closed with
    /// `invalid_runtime_backend` — pinning never weakens the drift fence
    /// (#991).
    #[test]
    fn tools_call_admission_still_fences_pinned_config_drift() {
        let _guard = crate::test_env::lock();
        let root = test_root("tools-call-config-drift");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.json"),
            br#"{"runtime":{"backend":"tui"}}"#,
        )
        .unwrap();
        let previous_config_dir = env::var_os("HERDR_MCP_CONFIG_DIR");
        let previous_backend = env::var_os("HERDR_MCP_RUNTIME_BACKEND");
        unsafe {
            env::set_var("HERDR_MCP_CONFIG_DIR", &config_dir);
            env::remove_var("HERDR_MCP_RUNTIME_BACKEND");
        }
        let mut state = test_state(&root.join("state"));
        // Adopt the ambient (tui) admission: `admitted_config` now pins the
        // config file just written, so the later edit below is what every
        // request-time check must observe.
        adopt_env_admitted_backend(&mut state);
        let app = candidate_router(state);
        std::fs::write(
            config_dir.join("config.json"),
            br#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/tmp/herdr-991-drift.sock"}}"#,
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let request = rpc_request(
                Method::POST,
                "/mcp",
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": 991,
                    "method": "tools/call",
                    "params": {"name": "herdr_methods", "arguments": {}}
                })),
                &[("user-agent", "openai-mcp/1.0")],
            );
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                payload["code"],
                crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
                "{payload}"
            );
            assert_eq!(payload["delivery_state"], "not_delivered", "{payload}");
            assert_eq!(payload["fallback_allowed"], false, "{payload}");
        });
        unsafe {
            match previous_config_dir {
                Some(value) => env::set_var("HERDR_MCP_CONFIG_DIR", value),
                None => env::remove_var("HERDR_MCP_CONFIG_DIR"),
            }
            match previous_backend {
                Some(value) => env::set_var("HERDR_MCP_RUNTIME_BACKEND", value),
                None => env::remove_var("HERDR_MCP_RUNTIME_BACKEND"),
            }
        }
        std::fs::remove_dir_all(root).ok();
    }

    /// #768 Phase 2 slice 2a: the TUI snapshot JSON route and the TUI pane
    /// control route are refused under `herdr-core` (both the loopback HTTP
    /// router and the trusted-IPC clone), and `/health` reports an explicit
    /// Core projection instead of TUI cache diagnostics. TUI behaviour is
    /// unchanged.
    #[cfg(unix)]
    #[test]
    fn core_backend_refuses_tui_snapshot_json_and_pane_control_routes() {
        use crate::runtime_adapter::{
            AdmittedBackendConfig, EnvOverrides, RuntimeBackend, RuntimeBackendSelection,
        };

        let root = test_root("core-s2a-routes");
        std::fs::create_dir_all(&root).unwrap();
        // `SUN_LEN` budget: keep the socket path out of the deep test root.
        let core_socket = PathBuf::from(format!(
            "/tmp/hc-s2a-core-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let core_config_file = root.join("config.json");
        std::fs::write(
            &core_config_file,
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let mut core_state = test_state_with_snapshot(
            &root,
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        core_state.runtime_backend = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "test",
            herdr_core_socket: Some(core_socket.clone()),
        };
        core_state.admitted_config = AdmittedBackendConfig::from_parts(
            core_config_file,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides {
                runtime_backend: Some("herdr-core".to_owned()),
                hc_socket: Some(core_socket.clone()),
                ..EnvOverrides::default()
            },
        );
        core_state.trusted_extension_ipc = true;
        let core_app = candidate_router(core_state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // GET /push/state (pure TUI snapshot JSON).
            let response = core_app
                .clone()
                .oneshot(rpc_request(Method::GET, "/push/state", None, &[]))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT, "/push/state");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                payload["code"], "runtime_capability_unsupported",
                "{payload}"
            );
            assert_eq!(
                payload["required_capability"], "tui_snapshot_stream",
                "{payload}"
            );
            assert_eq!(payload["delivery_state"], "not_delivered", "{payload}");
            assert_eq!(payload["fallback_allowed"], false, "{payload}");
            assert_eq!(payload["retryable"], false, "{payload}");

            // POST /extension/control/action on the trusted-IPC clone.
            let response = core_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/extension/control/action")
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from("{\"action\":\"unknown\"}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::CONFLICT,
                "/extension/control/action"
            );
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                payload["code"], "runtime_capability_unsupported",
                "{payload}"
            );
            assert_eq!(
                payload["required_capability"], "tui_pane_control",
                "{payload}"
            );
            assert_eq!(payload["delivery_state"], "not_delivered", "{payload}");
            assert_eq!(payload["fallback_allowed"], false, "{payload}");

            // /health keeps its 200 envelope but never reports TUI cache state
            // for a Core-admitted runtime.
            let response = core_app
                .clone()
                .oneshot(rpc_request(Method::GET, "/health", None, &[]))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "/health");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(payload["ok"], true, "{payload}");
            assert_eq!(payload["event_cache"], Value::Null, "{payload}");
            assert!(
                payload["event_cache_scope"]
                    .as_str()
                    .is_some_and(|scope| scope.contains("not_applicable")),
                "{payload}"
            );
        });

        // TUI keeps the snapshot JSON, reaches the pane-control handler, and
        // reports the normal event-cache diagnostics.
        let tui_root = test_root("core-s2a-routes-tui");
        std::fs::create_dir_all(&tui_root).unwrap();
        let mut tui_state = test_state_with_snapshot(
            &tui_root,
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        tui_state.trusted_extension_ipc = true;
        let tui_app = candidate_router(tui_state);
        runtime.block_on(async {
            let response = tui_app
                .clone()
                .oneshot(rpc_request(Method::GET, "/push/state", None, &[]))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "/push/state tui");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(payload["boot_id"].is_string(), "{payload}");

            let response = tui_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/extension/control/action")
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from("{\"action\":\"unknown\"}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_ne!(
                response.status(),
                StatusCode::CONFLICT,
                "TUI must reach the pane-control handler, not the Core refusal"
            );
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_ne!(
                payload["code"], "runtime_capability_unsupported",
                "{payload}"
            );

            let response = tui_app
                .oneshot(rpc_request(Method::GET, "/health", None, &[]))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(payload["event_cache"].is_object(), "{payload}");
            assert!(payload.get("event_cache_scope").is_none(), "{payload}");
        });
        std::fs::remove_dir_all(root).ok();
        std::fs::remove_dir_all(tui_root).ok();
    }

    /// #768 Phase 2 slice 2 (narrow): the TUI snapshot/push streams are refused
    /// under `herdr-core` before any frame (never an unverified "connected"
    /// stream, never a TUI fallback), and the same routes still fail closed on
    /// backend drift at connection time. Both admissions are pinned explicitly,
    /// so this test never mutates process-global env.
    #[cfg(unix)]
    #[test]
    fn core_backend_refuses_tui_snapshot_streams_and_drift_fences_get_mcp() {
        use crate::runtime_adapter::{
            AdmittedBackendConfig, EnvOverrides, RuntimeBackend, RuntimeBackendSelection,
        };

        let root = test_root("core-stream-admission");
        std::fs::create_dir_all(&root).unwrap();
        // `SUN_LEN` budget: keep the socket path out of the deep test root.
        let core_socket = PathBuf::from(format!(
            "/tmp/hc-stream-core-{}-{}.sock",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _sock_guard_core_socket = crate::test_env::TempUnixSocketGuard::file(&core_socket);
        let core_config_file = root.join("config.json");
        std::fs::write(
            &core_config_file,
            json!({
                "runtime": {"backend": "herdr-core", "herdr_core_socket": core_socket.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();
        let mut core_state = test_state_with_snapshot(
            &root,
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        core_state.runtime_backend = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "test",
            herdr_core_socket: Some(core_socket.clone()),
        };
        core_state.admitted_config = AdmittedBackendConfig::from_parts(
            core_config_file,
            crate::instance::InstanceId::default_instance(),
            // Pin the resolved selection explicitly: this test must not depend
            // on (or mutate) the process environment.
            EnvOverrides {
                runtime_backend: Some("herdr-core".to_owned()),
                hc_socket: Some(core_socket.clone()),
                ..EnvOverrides::default()
            },
        );
        let core_app = candidate_router(core_state);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for path in ["/mcp", "/push/events"] {
                let response = core_app
                    .clone()
                    .oneshot(rpc_request(
                        Method::GET,
                        path,
                        None,
                        &[("user-agent", "openai-mcp/1.0")],
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
                assert_ne!(
                    response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok()),
                    Some("text/event-stream"),
                    "{path} must not open an event stream under herdr-core"
                );
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let payload: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(payload["ok"], false, "{path}: {payload}");
                assert_eq!(
                    payload["code"], "runtime_capability_unsupported",
                    "{path}: {payload}"
                );
                assert_eq!(
                    payload["required_capability"], "tui_snapshot_stream",
                    "{path}: {payload}"
                );
                assert_eq!(payload["fallback_allowed"], false, "{path}: {payload}");
                assert_eq!(
                    payload["delivery_state"], "not_delivered",
                    "{path}: {payload}"
                );
                assert_eq!(payload["retryable"], false, "{path}: {payload}");
            }
        });

        // TUI keeps both streams, and an admitted-TUI router fences `GET /mcp`
        // once its pinned config drifts.
        let tui_root = test_root("core-stream-admission-tui");
        std::fs::create_dir_all(&tui_root).unwrap();
        let tui_state = test_state_with_snapshot(
            &tui_root,
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        let tui_app = candidate_router(tui_state);
        runtime.block_on(async {
            for path in ["/mcp", "/push/events"] {
                let response = tui_app
                    .clone()
                    .oneshot(rpc_request(
                        Method::GET,
                        path,
                        None,
                        &[("user-agent", "openai-mcp/1.0")],
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{path}");
                assert_eq!(
                    response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok()),
                    Some("text/event-stream"),
                    "{path}"
                );
            }
            // Drift the pinned TUI config after admission; the GET stream fences.
            std::fs::write(
                tui_root.join("config.json"),
                br#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/tmp/herdr-core-stream-refusal.sock"}}"#,
            )
            .unwrap();
            let drifted = tui_app
                .oneshot(rpc_request(
                    Method::GET,
                    "/mcp",
                    None,
                    &[("user-agent", "openai-mcp/1.0")],
                ))
                .await
                .unwrap();
            assert_eq!(drifted.status(), StatusCode::CONFLICT);
            let bytes = drifted.into_body().collect().await.unwrap().to_bytes();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                payload["code"],
                crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE,
                "{payload}"
            );
            assert_eq!(payload["delivery_state"], "not_delivered", "{payload}");
            assert_eq!(payload["fallback_allowed"], false, "{payload}");
        });
        std::fs::remove_dir_all(root).ok();
        std::fs::remove_dir_all(tui_root).ok();
    }

    /// #768: a browser command queued while an SSE stream is already open must
    /// not escape after the runtime's pinned config switches backends.
    ///
    /// The stream is opened before the drift, so only the post-wake check can
    /// fence it. A real broker command wakes the stream from its `select!`; a
    /// regression that publishes on wake delivers `browser_actuation` instead of
    /// the `invalid_runtime_backend` fence.
    #[cfg(unix)]
    #[test]
    fn open_push_stream_never_delivers_a_queued_browser_command_after_drift() {
        use futures_util::StreamExt;

        let root = test_root("push-stream-backend-drift");
        let config_file = root.join("config.json");
        let mut state = test_state_with_snapshot(
            &root,
            json!({"workspaces": [], "panes": [], "agents": [], "tabs": []}),
        );
        // A real cache keeps its cursor watch sender alive, so the stream stays
        // open after the `hello` frame instead of ending on a dropped sender.
        state.cache = Arc::new(EventCache::start(HerdrClient::new(
            root.join("missing-herdr.sock"),
        )));
        state.client = HerdrClient::new(root.join("missing-herdr.sock"));
        state.trusted_extension_ipc = true;
        let broker = BrowserActuationBroker::with_durations(
            Duration::from_millis(500),
            Duration::from_millis(500),
        );
        broker.note_extension_poll(None);
        state.browser_actuation = broker.clone();
        let app = candidate_router(state);
        let core_config =
            br#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/tmp/herdr-core-stream-drift.sock"}}"#;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let response = app
                .oneshot(rpc_request(Method::GET, "/push/events", None, &[]))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body().into_data_stream();
            let hello = tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .expect("hello frame arrived")
                .expect("stream is live")
                .expect("hello frame bytes");
            assert!(
                String::from_utf8_lossy(&hello).contains("event: hello"),
                "stream must open healthy"
            );

            // The operator edits the backend while this stream stays open, then a
            // real browser command wakes the stream from its `select!`.
            std::fs::write(&config_file, core_config).unwrap();
            let dispatch = {
                let broker = broker.clone();
                std::thread::spawn(move || {
                    broker.actuate("herdr_mcp.browser_dispatch", &json!({}), 1, None)
                })
            };

            let next = tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .expect("fenced frame arrived")
                .expect("stream is still live")
                .expect("fenced frame bytes");
            let next = String::from_utf8_lossy(&next).into_owned();
            assert!(next.contains("event: error"), "{next}");
            assert!(
                next.contains(crate::runtime_adapter::INVALID_RUNTIME_BACKEND_CODE),
                "{next}"
            );
            assert!(!next.contains("browser_actuation"), "{next}");
            assert!(!next.contains("pane_upsert"), "{next}");

            // The fence is terminal: the extension must reconnect, and that
            // reconnect is refused by the entrypoint gate.
            assert!(
                tokio::time::timeout(Duration::from_secs(2), body.next())
                    .await
                    .expect("stream end observed")
                    .is_none(),
                "a drifted stream must end instead of continuing"
            );
            dispatch.join().unwrap().unwrap();
        });
        std::fs::remove_dir_all(root).ok();
    }

    /// user keeps every trusted Edge header's acceptance identical after the
    /// parser unification | Given the six `trusted_edge_*` parsers now share two
    /// helpers | When each header is presented absent, on an untrusted listener,
    /// as non-UTF-8, oversized, at the exact byte boundary, malformed, of the
    /// wrong shape, with an extra key, and valid | Then every outcome matches the
    /// pre-refactor implementation exactly
    #[test]
    fn trusted_edge_header_parsers_keep_the_pre_refactor_acceptance_matrix() {
        fn header(name: &'static str, value: &[u8]) -> HeaderMap {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_bytes(value).unwrap());
            headers
        }
        let root = test_root("trusted-edge-parity");
        let tcp = test_state(&root.join("tcp"));
        let mut trusted = test_state(&root.join("trusted"));
        trusted.trusted_extension_ipc = true;

        // Untrusted TCP must never elevate any of the six, even with a valid value.
        for (name, value) in [
            (
                EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
                br#"[{"endpoint_ref":"be_a","provider":"chatgpt","account_ref":"br_b"}]"#
                    .as_slice(),
            ),
            (
                EDGE_PAGE_ASSIST_GRANTS_HEADER,
                br#"[{"endpoint_ref":"be_a"}]"#.as_slice(),
            ),
            (
                EDGE_WEBCHAT_AUTHORIZATION_HEADER,
                br#"{"principal_ref":"connector:c","connector_id":"c","grant_generation":1}"#
                    .as_slice(),
            ),
            (
                EDGE_BROWSER_CALLER_SESSION_HEADER,
                br#"{"provider":"chatgpt","opaque_session_id":"s"}"#.as_slice(),
            ),
            (
                EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER,
                b"true".as_slice(),
            ),
            (EDGE_RELAYED_SOURCE_TURN_HEADER, br#"{}"#.as_slice()),
        ] {
            let headers = header(name, value);
            assert!(
                trusted_edge_webchat_control_grants(&tcp, &headers)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                trusted_edge_page_assist_grants(&tcp, &headers)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(trusted_edge_webchat_authorization(&tcp, &headers), Ok(None));
            assert_eq!(
                trusted_edge_browser_caller_session(&tcp, &headers),
                Ok(None)
            );
            assert_eq!(
                trusted_edge_caller_browser_on_other_device(&tcp, &headers),
                Ok(false)
            );
            assert_eq!(trusted_edge_relayed_source_turn(&tcp, &headers), Ok(None));
        }

        // Absent headers stay the documented default on a trusted listener.
        let empty = HeaderMap::new();
        assert!(
            trusted_edge_webchat_control_grants(&trusted, &empty)
                .unwrap()
                .is_empty()
        );
        assert!(
            trusted_edge_page_assist_grants(&trusted, &empty)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            trusted_edge_webchat_authorization(&trusted, &empty),
            Ok(None)
        );
        assert_eq!(
            trusted_edge_browser_caller_session(&trusted, &empty),
            Ok(None)
        );
        assert_eq!(
            trusted_edge_caller_browser_on_other_device(&trusted, &empty),
            Ok(false)
        );
        assert_eq!(trusted_edge_relayed_source_turn(&trusted, &empty), Ok(None));

        // Non-UTF-8 fails closed for every header, JSON or not. Each parser only
        // reads its own header, so the owning parser is asserted per header.
        for name in TRUSTED_EDGE_CONTEXT_HEADERS {
            let headers = header(name, &[0xff, 0xfe]);
            let failed_closed = match *name {
                EDGE_WEBCHAT_CONTROL_GRANTS_HEADER => {
                    trusted_edge_webchat_control_grants(&trusted, &headers).is_err()
                }
                EDGE_PAGE_ASSIST_GRANTS_HEADER => {
                    trusted_edge_page_assist_grants(&trusted, &headers).is_err()
                }
                EDGE_WEBCHAT_AUTHORIZATION_HEADER => {
                    trusted_edge_webchat_authorization(&trusted, &headers).is_err()
                }
                EDGE_BROWSER_CALLER_SESSION_HEADER => {
                    trusted_edge_browser_caller_session(&trusted, &headers).is_err()
                }
                EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER => {
                    trusted_edge_caller_browser_on_other_device(&trusted, &headers).is_err()
                }
                EDGE_RELAYED_SOURCE_TURN_HEADER => {
                    trusted_edge_relayed_source_turn(&trusted, &headers).is_err()
                }
                other => panic!("unexpected trusted Edge context header {other}"),
            };
            assert!(
                failed_closed,
                "{name} with non-UTF-8 bytes must fail closed"
            );
        }

        // Byte-budget parity: `len == max` was accepted and `len == max + 1`
        // rejected before the refactor, and the shared helper keeps that.
        for (name, max) in [
            (
                EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
                MAX_EDGE_WEBCHAT_CONTROL_GRANTS_HEADER_BYTES,
            ),
            (
                EDGE_WEBCHAT_AUTHORIZATION_HEADER,
                MAX_EDGE_WEBCHAT_AUTHORIZATION_HEADER_BYTES,
            ),
            (
                EDGE_BROWSER_CALLER_SESSION_HEADER,
                MAX_EDGE_BROWSER_CALLER_SESSION_HEADER_BYTES,
            ),
            (
                EDGE_PAGE_ASSIST_GRANTS_HEADER,
                MAX_EDGE_PAGE_ASSIST_GRANTS_HEADER_BYTES,
            ),
            (
                EDGE_RELAYED_SOURCE_TURN_HEADER,
                MAX_EDGE_RELAYED_SOURCE_TURN_HEADER_BYTES,
            ),
        ] {
            let mut at_limit = br#"{}"#.to_vec();
            at_limit.resize(max, b' ');
            let headers = header(name, &at_limit);
            assert!(
                trusted_edge_header_text(true, &headers, name, max).is_ok(),
                "{name} must accept exactly {max} bytes"
            );
            let mut over = br#"{}"#.to_vec();
            over.resize(max + 1, b' ');
            let headers = header(name, &over);
            assert!(
                trusted_edge_header_text(true, &headers, name, max).is_err(),
                "{name} must reject {} bytes",
                max + 1
            );
        }

        // JSON shape and key parity per header.
        let grants = header(
            EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
            br#"[{"endpoint_ref":"be_a","provider":"chatgpt","account_ref":"br_b"}]"#,
        );
        assert_eq!(
            trusted_edge_webchat_control_grants(&trusted, &grants)
                .unwrap()
                .len(),
            1
        );
        assert!(
            trusted_edge_webchat_control_grants(
                &trusted,
                &header(EDGE_WEBCHAT_CONTROL_GRANTS_HEADER, b"not json")
            )
            .is_err()
        );
        assert!(
            trusted_edge_webchat_control_grants(
                &trusted,
                &header(
                    EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
                    br#"{"endpoint_ref":"be_a"}"#
                )
            )
            .is_err()
        );
        assert!(
            trusted_edge_webchat_control_grants(
                &trusted,
                &header(
                    EDGE_WEBCHAT_CONTROL_GRANTS_HEADER,
                    br#"[{"endpoint_ref":"be_a","provider":"chatgpt","account_ref":"br_b","token":"secret"}]"#
                )
            )
            .is_err(),
            "an unknown grant key stays rejected"
        );

        let page_assist = header(
            EDGE_PAGE_ASSIST_GRANTS_HEADER,
            br#"[{"endpoint_ref":"be_a"}]"#,
        );
        assert_eq!(
            trusted_edge_page_assist_grants(&trusted, &page_assist)
                .unwrap()
                .len(),
            1
        );
        assert!(
            trusted_edge_page_assist_grants(
                &trusted,
                &header(
                    EDGE_PAGE_ASSIST_GRANTS_HEADER,
                    br#"[{"endpoint_ref":"be_a","account_ref":"br_b"}]"#
                )
            )
            .is_err(),
            "page-assist grants stay exactly one field"
        );

        let authorization = header(
            EDGE_WEBCHAT_AUTHORIZATION_HEADER,
            br#"{"principal_ref":"connector:conn_auditconnector123","connector_id":"conn_auditconnector123","grant_generation":1}"#,
        );
        let parsed = trusted_edge_webchat_authorization(&trusted, &authorization)
            .unwrap()
            .expect("trusted listener admits a three-field authorization");
        assert_eq!(parsed.principal_ref, "connector:conn_auditconnector123");
        assert_eq!(parsed.grant_generation, 1);
        assert!(
            trusted_edge_webchat_authorization(
                &trusted,
                &header(
                    EDGE_WEBCHAT_AUTHORIZATION_HEADER,
                    br#"{"principal_ref":"connector:conn_auditconnector123","connector_id":"conn_auditconnector123","grant_generation":1,"extra":"x"}"#
                )
            )
            .is_err(),
            "a fourth authorization field stays rejected"
        );
        assert!(
            trusted_edge_webchat_authorization(
                &trusted,
                &header(
                    EDGE_WEBCHAT_AUTHORIZATION_HEADER,
                    br#"["connector:conn_auditconnector123"]"#
                )
            )
            .is_err()
        );

        let session = header(
            EDGE_BROWSER_CALLER_SESSION_HEADER,
            br#"{"provider":"chatgpt","opaque_session_id":"openai-session-anon-1"}"#,
        );
        assert_eq!(
            trusted_edge_browser_caller_session(&trusted, &session)
                .unwrap()
                .expect("trusted listener admits a two-field session"),
            BrowserCallerSessionIdentity {
                provider: "chatgpt".to_owned(),
                opaque_session_id: "openai-session-anon-1".to_owned(),
            }
        );
        assert!(
            trusted_edge_browser_caller_session(
                &trusted,
                &header(
                    EDGE_BROWSER_CALLER_SESSION_HEADER,
                    br#"{"provider":"chatgpt","opaque_session_id":"s","device_id":"d"}"#
                )
            )
            .is_err(),
            "a third session field stays rejected"
        );

        // The boolean marker accepts exactly the literal `true`.
        for (raw, expected) in [
            ("true", Ok(true)),
            ("TRUE", Err(())),
            ("1", Err(())),
            ("true ", Err(())),
            (" true", Err(())),
        ] {
            assert_eq!(
                trusted_edge_caller_browser_on_other_device(
                    &trusted,
                    &header(EDGE_CALLER_BROWSER_ON_OTHER_DEVICE_HEADER, raw.as_bytes())
                ),
                expected,
                "on-other-device marker for {raw:?}"
            );
        }

        // Relayed source turn keeps its allowlist, not a closed struct.
        let relayed = header(
            EDGE_RELAYED_SOURCE_TURN_HEADER,
            br#"{"owning_device_id":"dev_a","session_ref":"br_self_archive","user_text_sha256":"0000000000000000000000000000000000000000000000000000000000000000","expected_generation":7,"observed_at":1000,"expires_at":2000,"provider":"chatgpt","endpoint_ref":"be_a"}"#,
        );
        assert!(trusted_edge_relayed_source_turn(&trusted, &relayed).is_ok());
        assert!(
            trusted_edge_relayed_source_turn(
                &trusted,
                &header(
                    EDGE_RELAYED_SOURCE_TURN_HEADER,
                    br#"{"owning_device_id":"dev_a","session_ref":"br_self_archive","user_text_sha256":"0000000000000000000000000000000000000000000000000000000000000000","expected_generation":7,"observed_at":1000,"expires_at":2000,"provider":"chatgpt","endpoint_ref":"be_a","token":"secret"}"#
                )
            )
            .is_err(),
            "an unknown relayed-source-turn key stays rejected"
        );

        std::fs::remove_dir_all(root).ok();
    }

    /// user keeps the same project key after the fallback was folded into a
    /// helper | Given a declared `git:` key for one root and none for another |
    /// When the fallback runs | Then it returns the declared key or `dir:<root>`
    /// and never rediscovers Git from disk, and the single-key rule is unchanged
    #[test]
    fn project_key_fallback_matches_the_inline_chain() {
        let mut declared = std::collections::HashMap::new();
        declared.insert("/tmp/repo".to_owned(), "git:abc123".to_owned());

        assert_eq!(
            project_key_from_declared_or_directory("/tmp/repo", &declared),
            "git:abc123"
        );
        assert_eq!(
            project_key_from_declared_or_directory("/tmp/undeclared", &declared),
            "dir:/tmp/undeclared"
        );
        assert_eq!(
            project_key_from_declared_or_directory("", &std::collections::HashMap::new()),
            "dir:"
        );
        assert_eq!(declared_git_project_key("abc123"), "git:abc123");

        // One distinct key is projected; two are ambiguous and stay absent.
        let single = vec!["/tmp/repo".to_owned(), "/tmp/repo".to_owned()];
        assert_eq!(
            push_local_project_key(&single, &declared),
            Some("git:abc123".to_owned())
        );
        let ambiguous = vec!["/tmp/repo".to_owned(), "/tmp/undeclared".to_owned()];
        assert_eq!(push_local_project_key(&ambiguous, &declared), None);
        let empty_roots = vec![String::new(), "/tmp/repo".to_owned()];
        assert_eq!(
            push_local_project_key(&empty_roots, &declared),
            Some("git:abc123".to_owned()),
            "empty roots stay filtered out"
        );
    }

    #[tokio::test]
    async fn cross_device_private_routes_enforce_loopback_isolation_and_identity_fence() {
        use axum::body::Body;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "herdr-cross-dev-iso-{}-{}",
            std::process::id(),
            crate::cross_device_pool::generate_hm_client_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_token = "loopback-secret-token";
        let state_store = Arc::new(Mutex::new(StateStore::open_in_dir(&dir, "state").unwrap()));
        let app_state = AppState {
            client: HerdrClient::new(dir.join("missing-herdr.sock")),
            cache: Arc::new(EventCache::detached()),
            exec: ExecRegistry::new(dir.join("exec")).unwrap(),
            prompt: PromptRegistry::with_store(state_store.clone()),
            skill: SkillService::new(),
            state_store,
            sessions: SessionRegistry::default(),
            activity: McpActivityRegistry::default(),
            bearer_token: Arc::<[u8]>::from(runtime_token.as_bytes().to_vec()),
            trusted_extension_ipc: false,
            listen_port: 8772,
            runtime_generation: Some("rust-test-gen".to_owned()),
            local_device_id: Some("dev_01J9Z000000000000000000001".to_owned()),
            browser_actuation: BrowserActuationBroker::default(),
            browser_mutation_gate: Arc::new(RwLock::new(())),
            browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
            runtime_backend: crate::test_env::tui_backend_selection(),
            admitted_config: crate::test_env::pinned_tui_admission(&dir),
            tailnet_status: Arc::new(RwLock::new(tailnet::TailnetRuntimeStatus::disabled())),
            host_status: None,
            mcp_success_count: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            dispatch_hang_gate: None,
        };
        let private_state = TailnetPrivateState {
            bearer_token: app_state.bearer_token.clone(),
            listen_port: 8772,
            runtime_generation: app_state.runtime_generation.clone(),
            instance_label: "default".to_owned(),
            local_device_id: app_state.local_device_id.clone(),
            runtime_backend: app_state.runtime_backend.clone(),
            admitted_config: app_state.admitted_config.clone(),
            tailnet_status: app_state.tailnet_status.clone(),
            tailnet_admission: None,
            host_status: None,
            cross_device_pool: Arc::new(RwLock::new(None)),
        };

        // 1. Trusted Unix extension IPC (`candidate_router`) must NOT expose `/internal/cross-device/*`.
        let mut ext_state = app_state.clone();
        ext_state.trusted_extension_ipc = true;
        let ext_router = candidate_router(ext_state);
        for path in [
            CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH,
            CROSS_DEVICE_PRIVATE_DEVICES_PATH,
            CROSS_DEVICE_PRIVATE_RPC_PATH,
            CROSS_DEVICE_PRIVATE_ATTACH_PATH,
        ] {
            let method = if path == CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH
                || path == CROSS_DEVICE_PRIVATE_DEVICES_PATH
            {
                "GET"
            } else {
                "POST"
            };
            let ext_resp = ext_router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", format!("Bearer {runtime_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ext_resp.status(), StatusCode::NOT_FOUND, "path={path}");
        }

        let router = loopback_candidate_router(app_state, private_state);

        // 2. Missing ConnectInfo (non-TCP / IPC) -> 403 cross_device_loopback_only.
        let no_peer = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(CROSS_DEVICE_PRIVATE_DEVICES_PATH)
                    .header("host", "127.0.0.1:8772")
                    .header("authorization", format!("Bearer {runtime_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_peer.status(), StatusCode::FORBIDDEN);

        // 3. Non-loopback peer -> 403.
        let mut req = Request::builder()
            .method("GET")
            .uri(CROSS_DEVICE_PRIVATE_DEVICES_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([100, 64, 0, 9], 50000))));
        let non_loopback = router.clone().oneshot(req).await.unwrap();
        assert_eq!(non_loopback.status(), StatusCode::FORBIDDEN);

        // 4. Loopback peer + Origin header -> 403.
        let mut req = Request::builder()
            .method("GET")
            .uri(CROSS_DEVICE_PRIVATE_DEVICES_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50001))));
        let with_origin = router.clone().oneshot(req).await.unwrap();
        assert_eq!(with_origin.status(), StatusCode::FORBIDDEN);

        // 5. Loopback peer + missing or wrong bearer -> 401 on GET & both POST routes.
        for (method, path) in [
            ("GET", CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH),
            ("GET", CROSS_DEVICE_PRIVATE_DEVICES_PATH),
            ("POST", CROSS_DEVICE_PRIVATE_RPC_PATH),
            ("POST", CROSS_DEVICE_PRIVATE_ATTACH_PATH),
        ] {
            let mut missing_req = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:8772")
                .body(Body::empty())
                .unwrap();
            missing_req
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50002))));
            let missing_auth = router.clone().oneshot(missing_req).await.unwrap();
            assert_eq!(
                missing_auth.status(),
                StatusCode::UNAUTHORIZED,
                "missing bearer on {method} {path}"
            );

            let mut wrong_req = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:8772")
                .header("authorization", "Bearer wrong-token")
                .body(Body::empty())
                .unwrap();
            wrong_req
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50002))));
            let bad_auth = router.clone().oneshot(wrong_req).await.unwrap();
            assert_eq!(
                bad_auth.status(),
                StatusCode::UNAUTHORIZED,
                "wrong bearer on {method} {path}"
            );
        }

        // 6. Loopback peer + valid bearer + mismatched device_id fence -> 409 not_delivered.
        let mut req = Request::builder()
            .method("GET")
            .uri(CROSS_DEVICE_PRIVATE_DEVICES_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .header(
                crate::cross_device_pool::EXPECTED_DEVICE_ID_HEADER,
                "dev_01J9Z000000000000000000099",
            )
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50003))));
        let fence_mismatch = router.clone().oneshot(req).await.unwrap();
        assert_eq!(fence_mismatch.status(), StatusCode::CONFLICT);

        // 7. Valid bearer on `/capabilities` -> 200 `{ ok: true, version: 1, pool_ready: false, max_rpc_body_bytes: 16 MiB }`.
        let mut cap_req = Request::builder()
            .method("GET")
            .uri(CROSS_DEVICE_PRIVATE_CAPABILITIES_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .header("x-herdr-expected-instance", "default")
            .header(
                crate::cross_device_pool::EXPECTED_DEVICE_ID_HEADER,
                "dev_01J9Z000000000000000000001",
            )
            .body(Body::empty())
            .unwrap();
        cap_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50004))));
        let cap_resp = router.clone().oneshot(cap_req).await.unwrap();
        assert_eq!(cap_resp.status(), StatusCode::OK);
        let cap_bytes = cap_resp.into_body().collect().await.unwrap().to_bytes();
        let cap_json: Value = serde_json::from_slice(&cap_bytes).unwrap();
        assert_eq!(cap_json["version"], 1);
        assert_eq!(cap_json["pool_ready"], false);
        assert_eq!(
            cap_json["max_rpc_body_bytes"],
            CROSS_DEVICE_RPC_MAX_BODY_BYTES
        );

        // 8. Valid bearer + matching fence + unconfigured pool -> 503 cross_device_pool_unavailable.
        let mut req = Request::builder()
            .method("GET")
            .uri(CROSS_DEVICE_PRIVATE_DEVICES_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .header("x-herdr-expected-instance", "default")
            .header(
                crate::cross_device_pool::EXPECTED_DEVICE_ID_HEADER,
                "dev_01J9Z000000000000000000001",
            )
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50005))));
        let pool_missing = router.clone().oneshot(req).await.unwrap();
        assert_eq!(pool_missing.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 9. POST /rpc >2 MiB (3 MiB) bypasses Axum's 2 MiB default and reaches handler (503 unconfigured pool, NOT 413);
        //    >16 MiB on /rpc and >4 KiB on /attach-endpoint return structured JSON 413 payload_too_large.
        let pad_3mib = "a".repeat(3 * 1024 * 1024);
        let body_3mib = serde_json::to_vec(&json!({
            "target_device_id": "dev_01J9Z000000000000000000002",
            "request": { "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "pad": pad_3mib } },
            "request_id": 1
        }))
        .unwrap();
        let mut req_3mib = Request::builder()
            .method("POST")
            .uri(CROSS_DEVICE_PRIVATE_RPC_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .body(Body::from(body_3mib))
            .unwrap();
        req_3mib
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50006))));
        let resp_3mib = router.clone().oneshot(req_3mib).await.unwrap();
        assert_eq!(resp_3mib.status(), StatusCode::SERVICE_UNAVAILABLE);

        let over_16mib = vec![b'x'; CROSS_DEVICE_RPC_MAX_BODY_BYTES + 1];
        let mut req_over_16 = Request::builder()
            .method("POST")
            .uri(CROSS_DEVICE_PRIVATE_RPC_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .body(Body::from(over_16mib))
            .unwrap();
        req_over_16
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50007))));
        let resp_over_16 = router.clone().oneshot(req_over_16).await.unwrap();
        assert_eq!(resp_over_16.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes_over_16 = resp_over_16.into_body().collect().await.unwrap().to_bytes();
        let json_over_16: Value = serde_json::from_slice(&bytes_over_16).unwrap();
        assert_eq!(json_over_16["code"], "payload_too_large");
        assert_eq!(json_over_16["delivery_state"], "not_delivered");

        let over_4kib = vec![b'x'; CROSS_DEVICE_ATTACH_MAX_BODY_BYTES + 1];
        let mut req_over_4k = Request::builder()
            .method("POST")
            .uri(CROSS_DEVICE_PRIVATE_ATTACH_PATH)
            .header("host", "127.0.0.1:8772")
            .header("authorization", format!("Bearer {runtime_token}"))
            .body(Body::from(over_4kib))
            .unwrap();
        req_over_4k
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50008))));
        let resp_over_4k = router.oneshot(req_over_4k).await.unwrap();
        assert_eq!(resp_over_4k.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes_over_4k = resp_over_4k.into_body().collect().await.unwrap().to_bytes();
        let json_over_4k: Value = serde_json::from_slice(&bytes_over_4k).unwrap();
        assert_eq!(json_over_4k["code"], "payload_too_large");
        assert_eq!(json_over_4k["delivery_state"], "not_delivered");

        std::fs::remove_dir_all(dir).ok();
    }
}
