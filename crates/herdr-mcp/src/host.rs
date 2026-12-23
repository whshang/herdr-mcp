//! Single host mode (P1-1; isolated candidate by default, no production cutover).
//!
//! Runs the four long-lived herdr-mcp subsystems inside one process:
//! 1. MCP HTTP candidate (`/health`, `/mcp`, loopback private tailnet routes,
//!    optional extension IPC) on a bounded Tokio runtime;
//! 2. Herdr dependency supervisor reconcile loop as a supervised task;
//! 3. Link daemon as a lazy supervised task (started only when Edge config
//!    exists; transient Link failures never restart MCP). It connects only after
//!    `link/handover.rs` proves the previous split Link owner absent and the
//!    instance `LinkOwnerLock` is held, and it owns no external
//!    `runtime-control*.json` plane: its generation is pinned to the running
//!    host executable;
//! 4. In-process read-only TCC capability (`tcc_broker::dispatch_in_process_readonly`,
//!    reusing allowlist, path validation, and size caps; protected-root exec
//!    remains refused).
//!
//! Never mutates production LaunchAgents, `runtime/current`, TCC permissions,
//! or `~/.config/herdr-mcp`.

use crate::config::Config;
use crate::herdr_supervisor::{self, SupervisorTickSnapshot};
use crate::link::daemon::HostLinkMode;
use crate::link::daemon::run_link_daemon_with_shutdown;
use crate::link::handover::{
    HANDOVER_BLOCKED_REASON, LegacyLinkHandoverProbe, SplitToSingleHandover,
};
use crate::link::ownership::{LinkOwnerLock, LinkOwnerLockStatus};
use crate::link::policy::LinkExitKind;
use crate::link::run::{load_link_config_for_host, probe_edge_contract_for_host};
use crate::link::telemetry as link_telemetry;
use crate::mcp_http::{self, PreparedCandidateServer};
use crate::paths::RuntimePaths;
use crate::runtime_adapter::{RuntimeBackend, RuntimeBackendSelection};
use crate::single_host::{SubsystemHealthState, TccAuthorizationState};
use crate::tcc_broker::{self, InProcessTccGuard};
use futures_util::FutureExt as _;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// Bounded worker thread pool for the single-host candidate Tokio runtime
/// (P1-design §3 memory budget: avoid per-core default worker stacks).
const HOST_TOKIO_WORKER_THREADS: usize = 2;
/// Schema version of the `/health.single_host` object. Promoted from the
/// candidate-only payload to the production-capable host contract.
pub(crate) const HOST_HEALTH_SCHEMA_VERSION: u32 = 1;
const HOST_TOTAL_BLOCKING_THREADS: usize = 16;
// Keep the total blocking thread budget at 16 while reserving MAX_HTTP_CHECKS
// dedicated admission workers outside Tokio's general blocking pool.
const HOST_TOKIO_MAX_BLOCKING_THREADS: usize =
    HOST_TOTAL_BLOCKING_THREADS - mcp_http::MAX_HTTP_CHECKS;

/// Default bounded restart budget for supervised subsystem tasks.
pub(crate) const DEFAULT_TASK_RESTART_MAX: u32 = 5;
pub(crate) const DEFAULT_TASK_RESTART_WINDOW: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_TASK_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub(crate) const DEFAULT_TASK_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Non-zero exit code returned when a supervised subsystem exhausts its
/// crash-loop restart budget or triggers a host-level fatal condition so the
/// external service manager (launchd/systemd) applies process-level backoff.
pub(crate) const HOST_EXIT_CRASH_LOOP: u8 = 75;

const MCP_WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);
const MCP_WATCHDOG_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MCP_WATCHDOG_FAILURE_THRESHOLD: u32 = 3;
const MCP_WATCHDOG_MARKER_FILE: &str = "mcp-watchdog-exit.json";
const MAX_WATCHDOG_RESPONSE_BYTES: usize = 64 * 1024;

const LINK_SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);
const SUPERVISOR_SHUTDOWN_DRAIN: Duration = Duration::from_secs(3);
const LINK_OWNER_LOCK_POLL: Duration = Duration::from_millis(150);
/// While the in-process Link is online, re-prove the split→single handover this
/// often. A reappearing legacy external Link owner drains this Link instead of
/// leaving two Edge owners for the same device.
#[cfg(not(test))]
const LINK_HANDOVER_WATCH_INTERVAL: Duration = Duration::from_secs(15);
#[cfg(test)]
const LINK_HANDOVER_WATCH_INTERVAL: Duration = Duration::from_millis(50);
const LINK_OFFLINE_PROBE_RETRY_BASE: Duration = Duration::from_secs(1);
const LINK_OFFLINE_PROBE_RETRY_MAX: Duration = Duration::from_secs(30);
/// A blocked handover gate can outlive this whole host process (a managed
/// migration's stop proof lands only with P1-4F), so its retry probe backs off
/// from the lock poll cadence to a bounded ceiling instead of spawning two
/// `launchctl` children ~13 times per second forever.
const LINK_HANDOVER_RETRY_BASE: Duration = Duration::from_secs(1);
const LINK_HANDOVER_RETRY_MAX: Duration = Duration::from_secs(30);

/// Bounded sliding-window restart budget for an in-process supervised task.
#[derive(Debug, Clone)]
pub(crate) struct RestartBudget {
    max_restarts: u32,
    window: Duration,
    backoff_base: Duration,
    backoff_max: Duration,
    recent_failures: VecDeque<Instant>,
    total_restarts: u32,
}

impl RestartBudget {
    pub(crate) fn new(
        max_restarts: u32,
        window: Duration,
        backoff_base: Duration,
        backoff_max: Duration,
    ) -> Self {
        Self {
            max_restarts,
            window,
            backoff_base,
            backoff_max,
            recent_failures: VecDeque::new(),
            total_restarts: 0,
        }
    }

    pub(crate) fn default_budget() -> Self {
        Self::new(
            DEFAULT_TASK_RESTART_MAX,
            DEFAULT_TASK_RESTART_WINDOW,
            DEFAULT_TASK_BACKOFF_BASE,
            DEFAULT_TASK_BACKOFF_MAX,
        )
    }

    pub(crate) fn max_restarts(&self) -> u32 {
        self.max_restarts
    }

    pub(crate) fn total_restarts(&self) -> u32 {
        self.total_restarts
    }

    /// Record a task failure at `now`. Returns `Some(backoff_delay)` if the
    /// task may be restarted within the sliding window, or `None` once the
    /// budget is exhausted.
    pub(crate) fn record_failure(&mut self, now: Instant) -> Option<Duration> {
        while let Some(&oldest) = self.recent_failures.front() {
            if now.saturating_duration_since(oldest) >= self.window {
                self.recent_failures.pop_front();
            } else {
                break;
            }
        }
        if self.recent_failures.len() >= self.max_restarts as usize {
            return None;
        }
        let streak = self.recent_failures.len() as u32;
        self.recent_failures.push_back(now);
        self.total_restarts = self.total_restarts.saturating_add(1);
        let shift = streak.min(16);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
        let delay = self
            .backoff_base
            .checked_mul(multiplier)
            .unwrap_or(self.backoff_max)
            .min(self.backoff_max);
        Some(delay)
    }
}

/// Outcome of one supervised task attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskAttemptOutcome {
    /// Clean cooperative stop (e.g. host shutdown). Do not restart.
    Stopped,
    /// Non-retryable terminal exit (e.g. Link auth/contract rejected).
    Terminal { reason: String },
    /// Transient failure or task panic eligible for bounded task-level restart.
    Transient { reason: String },
    /// Host-level safety/state corruption requiring orderly host exit so the
    /// external service manager restarts the process.
    #[allow(dead_code)]
    FatalHost { reason: String },
}

/// Host-level escalation signaled when in-process task supervision gives up
/// to the external service manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostEscalation {
    CrashLoop {
        subsystem: &'static str,
        restarts: u32,
        reason: String,
    },
    Fatal {
        subsystem: &'static str,
        reason: String,
    },
}

/// Host-level supervision summary projected into `/health`.
#[derive(Debug, Clone, Default)]
pub(crate) struct HostSupervisionStatus {
    pub(crate) crash_loop: bool,
    pub(crate) escalated_to_external_manager: bool,
    pub(crate) exit_reason: Option<String>,
}

/// Live status of the MCP HTTP subsystem inside the single-host process.
#[derive(Debug, Clone)]
pub(crate) struct McpTaskStatus {
    pub(crate) state: SubsystemHealthState,
    pub(crate) running: bool,
    pub(crate) bound_port: Option<u16>,
    pub(crate) reason: Option<String>,
}

/// Live status of the lazy supervised Link task inside the single-host process.
#[derive(Debug, Clone)]
pub(crate) struct LinkTaskStatus {
    pub(crate) configured: bool,
    pub(crate) state: SubsystemHealthState,
    pub(crate) running: bool,
    pub(crate) transport_state: Option<String>,
    pub(crate) restarts: u32,
    pub(crate) restart_budget: u32,
    pub(crate) budget_exhausted: bool,
    pub(crate) crash_loop: bool,
    pub(crate) reason: Option<String>,
}

/// Live status of the supervised Herdr dependency reconcile task.
#[derive(Debug, Clone)]
pub(crate) struct SupervisorTaskStatus {
    pub(crate) state: SubsystemHealthState,
    pub(crate) running: bool,
    pub(crate) health_state: Option<String>,
    pub(crate) reconciles: u64,
    pub(crate) restarts: u32,
    pub(crate) restart_budget: u32,
    pub(crate) budget_exhausted: bool,
    pub(crate) crash_loop: bool,
    pub(crate) reason: Option<String>,
}

/// Live projection of all four single-host subsystems from one PID.
#[derive(Debug, Clone)]
pub(crate) struct HostRuntimeStatus {
    pub(crate) pid: u32,
    pub(crate) supervision: HostSupervisionStatus,
    pub(crate) mcp: McpTaskStatus,
    pub(crate) link: LinkTaskStatus,
    pub(crate) supervisor: SupervisorTaskStatus,
    pub(crate) tcc: Option<Arc<crate::tcc_auth::HostTccController>>,
}

/// Layout declared by the managed service plist that launched this process.
/// An isolated `host run` has no marker, so it stays a candidate.
fn managed_service_layout() -> Option<crate::service_manager::ServiceLayout> {
    std::env::var(crate::service_manager::SERVICE_LAYOUT_ENV_KEY)
        .ok()
        .as_deref()
        .and_then(crate::service_manager::ServiceLayout::parse)
}

/// `/health.single_host.mode`: only the managed single-host service is the
/// production mode; every other invocation keeps the isolated candidate value.
fn host_health_mode(layout: Option<crate::service_manager::ServiceLayout>) -> &'static str {
    match layout {
        Some(layout) if layout.is_single_host() => "single_host",
        _ => "single_host_candidate",
    }
}

fn path_present_or_unreadable(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => true,
    }
}

fn legacy_link_artifact_present(paths: &RuntimePaths) -> bool {
    let _ = paths;
    #[cfg(target_os = "windows")]
    {
        let runtime_root = paths.config_dir.join("runtime");
        path_present_or_unreadable(&runtime_root.join("windows-link-process.json"))
            || path_present_or_unreadable(&runtime_root.join("windows-runtime-process.json"))
    }
    #[cfg(target_os = "macos")]
    {
        let Some(home) = crate::paths::home_dir() else {
            return true;
        };
        let agents = home.join("Library").join("LaunchAgents");
        path_present_or_unreadable(
            &agents.join(format!("{}.plist", crate::link::ownership::LINK_PROD_LABEL)),
        ) || path_present_or_unreadable(
            &agents.join(format!("{}.plist", crate::link::ownership::LINK_LABEL)),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let runtime_root = paths.config_dir.join("runtime");
        if path_present_or_unreadable(&runtime_root.join("link-process.json")) {
            return true;
        }
        let Some(home) = crate::paths::home_dir() else {
            return true;
        };
        path_present_or_unreadable(
            &home
                .join(".config")
                .join("systemd")
                .join("user")
                .join("herdr-mcp-link.service"),
        )
    }
}

fn default_instance_requires_stop_proof(config_dir: &Path, legacy_artifact_present: bool) -> bool {
    legacy_artifact_present || !crate::migration_journal::has_no_migration_journal(config_dir)
}

fn link_handover_probe(
    paths: &RuntimePaths,
    stop_proof: Option<crate::link::handover::SplitLinkStopProof>,
) -> LegacyLinkHandoverProbe {
    #[cfg(target_os = "linux")]
    if managed_service_layout() == Some(crate::service_manager::ServiceLayout::SingleHostV1) {
        return LegacyLinkHandoverProbe::for_linux_service();
    }
    if paths.instance.is_named() {
        return LegacyLinkHandoverProbe::for_instance(true, stop_proof);
    }
    let require_stop_proof = default_instance_requires_stop_proof(
        &paths.config_dir,
        legacy_link_artifact_present(paths),
    );
    #[cfg(target_os = "windows")]
    let windows_probe = {
        let config_dir = paths.config_dir.clone();
        Some(Box::new(move || {
            crate::windows_service_manager::legacy_link_process_active(&config_dir)
        }) as Box<dyn Fn() -> Option<bool> + Send + Sync>)
    };
    #[cfg(not(target_os = "windows"))]
    let windows_probe = None;
    LegacyLinkHandoverProbe::for_default_instance(require_stop_proof, stop_proof, windows_probe)
}

impl HostRuntimeStatus {
    pub(crate) fn new(pid: u32) -> Self {
        Self {
            pid,
            supervision: HostSupervisionStatus::default(),
            mcp: McpTaskStatus {
                state: SubsystemHealthState::Unknown,
                running: false,
                bound_port: None,
                reason: Some("mcp_starting".to_owned()),
            },
            link: LinkTaskStatus {
                configured: false,
                state: SubsystemHealthState::Absent,
                running: false,
                transport_state: None,
                restarts: 0,
                restart_budget: DEFAULT_TASK_RESTART_MAX,
                budget_exhausted: false,
                crash_loop: false,
                reason: Some("edge_not_configured".to_owned()),
            },
            supervisor: SupervisorTaskStatus {
                state: SubsystemHealthState::Unknown,
                running: false,
                health_state: None,
                reconciles: 0,
                restarts: 0,
                restart_budget: DEFAULT_TASK_RESTART_MAX,
                budget_exhausted: false,
                crash_loop: false,
                reason: Some("supervisor_starting".to_owned()),
            },
            tcc: None,
        }
    }

    pub(crate) fn health_json(&self) -> Value {
        let (tcc_requests_total, tcc_requests_denied) = tcc_broker::in_process_tcc_stats();
        let tcc_active = tcc_broker::in_process_readonly_enabled();
        let mode = host_health_mode(managed_service_layout());
        let tcc_snapshot = self.tcc.as_ref().map(|controller| controller.snapshot());
        let (tcc_state, protected_exec_refused, tcc_reason) = match tcc_snapshot.as_ref() {
            Some(snapshot)
                if snapshot.authorization_state == TccAuthorizationState::Granted
                    && snapshot.ready =>
            {
                (SubsystemHealthState::Ready, false, None)
            }
            Some(snapshot) if snapshot.authorization_state.requires_authorization() => (
                SubsystemHealthState::Degraded,
                true,
                snapshot
                    .reason
                    .clone()
                    .or_else(|| Some("tcc_authorization_required".to_owned())),
            ),
            Some(snapshot) => (
                SubsystemHealthState::Unknown,
                true,
                snapshot.reason.clone().or_else(|| {
                    if tcc_active {
                        Some("in_process_readonly_active_tcc_unverified".to_owned())
                    } else {
                        Some("in_process_readonly_inactive".to_owned())
                    }
                }),
            ),
            None => (
                SubsystemHealthState::Unknown,
                true,
                if tcc_active {
                    Some("in_process_readonly_active_tcc_unverified".to_owned())
                } else {
                    Some("in_process_readonly_inactive".to_owned())
                },
            ),
        };
        json!({
            "schema_version": HOST_HEALTH_SCHEMA_VERSION,
            "pid": self.pid,
            "mode": mode,
            "supervision": {
                "crash_loop": self.supervision.crash_loop,
                "escalated_to_external_manager": self.supervision.escalated_to_external_manager,
                "exit_reason": self.supervision.exit_reason,
            },
            "subsystems": {
                "mcp": {
                    "state": self.mcp.state,
                    "running": self.mcp.running,
                    "bound_port": self.mcp.bound_port,
                    "reason": self.mcp.reason,
                },
                "link": {
                    "state": self.link.state,
                    "configured": self.link.configured,
                    "running": self.link.running,
                    "transport_state": self.link.transport_state,
                    "restarts": self.link.restarts,
                    "restart_budget": self.link.restart_budget,
                    "budget_exhausted": self.link.budget_exhausted,
                    "crash_loop": self.link.crash_loop,
                    "reason": self.link.reason,
                },
                "supervisor": {
                    "state": self.supervisor.state,
                    "running": self.supervisor.running,
                    "health_state": self.supervisor.health_state,
                    "reconciles": self.supervisor.reconciles,
                    "restarts": self.supervisor.restarts,
                    "restart_budget": self.supervisor.restart_budget,
                    "budget_exhausted": self.supervisor.budget_exhausted,
                    "crash_loop": self.supervisor.crash_loop,
                    "reason": self.supervisor.reason,
                },
                "tcc": {
                    "state": tcc_state,
                    "mode": if protected_exec_refused {
                        "in_process_readonly"
                    } else {
                        "managed_host"
                    },
                    "running": tcc_active,
                    "allowed_ops": tcc_broker::IN_PROCESS_READONLY_OPS,
                    "protected_exec_refused": protected_exec_refused,
                    "requests_total": tcc_requests_total,
                    "requests_denied": tcc_requests_denied,
                    "reason": tcc_reason,
                },
            }
        })
    }
}

/// Entrypoint for `herdr-mcp host run --port <p>`.
pub fn run_host(port: u16, runtime_backend: RuntimeBackendSelection) -> Result<ExitCode, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(HOST_TOKIO_WORKER_THREADS)
        .max_blocking_threads(HOST_TOKIO_MAX_BLOCKING_THREADS)
        .enable_all()
        .build()
        .map_err(|error| format!("cannot build single-host Tokio runtime: {error}"))?;
    runtime.block_on(run_host_async(
        port,
        runtime_backend,
        mcp_http::shutdown_signal(),
    ))
}

/// The supervised Link attempt, polled inline by the lock-owning task (never
/// spawned), so cancelling the supervisor cancels the attempt with it.
type LinkAttemptFuture =
    std::pin::Pin<Box<dyn Future<Output = Result<LinkExitKind, String>> + Send>>;

#[cfg(test)]
type LinkAttemptFactory = Box<
    dyn FnMut(
            watch::Receiver<bool>,
            Arc<RwLock<HostRuntimeStatus>>,
            Arc<dyn Fn(&'static str) + Send + Sync>,
        ) -> LinkAttemptFuture
        + Send,
>;

#[cfg(test)]
struct HostTestHooks {
    bound_port_tx: Option<tokio::sync::oneshot::Sender<u16>>,
    status_tx: Option<tokio::sync::oneshot::Sender<Arc<RwLock<HostRuntimeStatus>>>>,
    link_budget: Option<RestartBudget>,
    link_attempt_factory: Option<LinkAttemptFactory>,
    handover_probe: Option<LegacyLinkHandoverProbe>,
    #[cfg(target_os = "macos")]
    precommit_action: Option<crate::service_manager::HostStartRecoveryAction>,
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn run_host_for_bridge_takeover_test<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    shutdown: F,
) -> impl Future<Output = Result<ExitCode, String>> + Send
where
    F: Future<Output = ()> + Send + 'static,
{
    run_host_async_inner(port, runtime_backend, shutdown, None)
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn run_host_for_precommit_test<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    action: crate::service_manager::HostStartRecoveryAction,
    shutdown: F,
) -> impl Future<Output = Result<ExitCode, String>> + Send
where
    F: Future<Output = ()> + Send + 'static,
{
    run_host_async_inner(
        port,
        runtime_backend,
        shutdown,
        Some(HostTestHooks {
            bound_port_tx: None,
            status_tx: None,
            link_budget: None,
            link_attempt_factory: None,
            handover_probe: None,
            precommit_action: Some(action),
        }),
    )
}

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum PrecommitWaitResult {
    AdmitBusiness(u16),
    Shutdown,
}

#[cfg(target_os = "macos")]
const PRECOMMIT_GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
async fn run_precommit_health_only(
    port: u16,
    transaction_id: &str,
    generation_id: &str,
    config_dir: &Path,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<PrecommitWaitResult, String> {
    run_precommit_health_only_with_stop_timeout(
        port,
        transaction_id,
        generation_id,
        config_dir,
        shutdown_rx,
        PRECOMMIT_GRACEFUL_STOP_TIMEOUT,
    )
    .await
}

#[cfg(target_os = "macos")]
async fn run_precommit_health_only_with_stop_timeout(
    port: u16,
    transaction_id: &str,
    generation_id: &str,
    config_dir: &Path,
    mut shutdown_rx: watch::Receiver<bool>,
    graceful_stop_timeout: Duration,
) -> Result<PrecommitWaitResult, String> {
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    let pid = u64::from(std::process::id());
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|error| format!("cannot bind precommit health listener to {address}: {error}"))?;
    let bound_port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(port);

    let health_payload = json!({
        "ok": true,
        "runtime": "rust-candidate",
        "version": crate::runtime_meta::runtime_version(),
        "channel": crate::runtime_meta::runtime_channel(),
        "runtime_generation": generation_id,
        "build": crate::runtime_meta::build_info(),
        "precommit": {
            "mode": "health_only",
            "transaction_id": transaction_id,
            "generation_id": generation_id,
            "pid": pid,
            "business_admitted": false,
        },
        "single_host": {
            "mode": "single_host",
            "pid": pid,
            "precommit_health_only": true,
            "business_admitted": false,
            "supervision": { "crash_loop": false },
            "subsystems": {
                "mcp": {
                    "state": "precommit_health_only",
                    "running": false,
                    "bound_port": bound_port,
                },
                "supervisor": { "state": "absent", "running": false },
                "link": { "state": "absent", "running": false },
                "tcc": { "running": true },
            }
        }
    });
    let refused_payload = json!({
        "ok": false,
        "error": "precommit_business_not_admitted",
        "transaction_id": transaction_id,
        "generation_id": generation_id,
    });
    let app = Router::new()
        .route(
            "/health",
            get({
                let payload = health_payload;
                move || {
                    let payload = payload.clone();
                    async move { (StatusCode::OK, Json(payload)) }
                }
            }),
        )
        .fallback({
            let payload = refused_payload;
            move || {
                let payload = payload.clone();
                async move { (StatusCode::SERVICE_UNAVAILABLE, Json(payload)) }
            }
        });

    let (server_stop_tx, mut server_stop_rx) = watch::channel(false);
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !*server_stop_rx.borrow() {
                    if server_stop_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
    });

    let outcome = loop {
        if *shutdown_rx.borrow() {
            break Ok(PrecommitWaitResult::Shutdown);
        }
        match crate::service_manager::poll_precommit_candidate_status(
            config_dir,
            transaction_id,
            generation_id,
            pid,
        ) {
            crate::service_manager::PrecommitPollOutcome::Wait => {}
            crate::service_manager::PrecommitPollOutcome::Committed => {
                break Ok(PrecommitWaitResult::AdmitBusiness(bound_port));
            }
            crate::service_manager::PrecommitPollOutcome::Aborted(reason) => {
                break Err(format!(
                    "precommit candidate aborted before commit: {reason}"
                ));
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break Ok(PrecommitWaitResult::Shutdown);
                }
            }
        }
    };

    let _ = server_stop_tx.send(true);
    let mut server_handle = server_handle;
    if tokio::time::timeout(graceful_stop_timeout, &mut server_handle)
        .await
        .is_err()
    {
        server_handle.abort();
        let _ = server_handle.await;
    }
    outcome
}

async fn run_host_async<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    shutdown: F,
) -> Result<ExitCode, String>
where
    F: Future<Output = ()> + Send + 'static,
{
    #[cfg(test)]
    {
        run_host_async_inner(port, runtime_backend, shutdown, None).await
    }
    #[cfg(not(test))]
    {
        run_host_async_inner_with_lock(port, runtime_backend, shutdown).await
    }
}

#[cfg(test)]
fn run_host_async_inner<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    shutdown: F,
    test_hooks: Option<HostTestHooks>,
) -> impl Future<Output = Result<ExitCode, String>> + Send
where
    F: Future<Output = ()> + Send + 'static,
{
    let test_lock_token = crate::test_env::lock_token_if_owned();
    run_host_async_inner_with_lock(port, runtime_backend, shutdown, test_hooks, test_lock_token)
}

async fn run_host_async_inner_with_lock<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    shutdown: F,
    #[cfg(test)] mut test_hooks: Option<HostTestHooks>,
    #[cfg(test)] test_lock_token: Option<crate::test_env::LockToken>,
) -> Result<ExitCode, String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let host_status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
    let (tcc_guard, host_generation, host_tcc, host_tcc_guard) = {
        #[cfg(test)]
        let _adopted_test_lock = crate::test_env::adopt_lock_token(test_lock_token);
        let tcc_guard = InProcessTccGuard::activate();
        let runtime_paths = RuntimePaths::discover()?;
        // Capture and validate the running binary's generation once, before any
        // readiness or Link work, so no Link attempt can re-derive a different one.
        let host_generation = std::env::current_exe()
            .map(|executable| {
                crate::link::daemon::managed_host_generation_for_config(
                    &executable,
                    &runtime_paths.config_dir,
                    crate::runtime_meta::runtime_generation().as_deref(),
                )
            })
            .unwrap_or_else(|_| crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned());
        let host_tcc = Arc::new(crate::tcc_auth::HostTccController::new_for_host(
            &runtime_paths,
            &host_generation,
        ));
        let host_tcc_guard = crate::tcc_auth::HostTccActiveGuard::activate(host_tcc.clone());
        (tcc_guard, host_generation, host_tcc, host_tcc_guard)
    };
    update_status(&host_status, |status| {
        status.tcc = Some(host_tcc.clone());
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx_for_task = shutdown_tx.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        let _ = shutdown_tx_for_task.send(true);
    });

    #[cfg(target_os = "macos")]
    let mut listen_port = port;
    #[cfg(not(target_os = "macos"))]
    let listen_port = port;

    #[cfg(target_os = "macos")]
    {
        #[cfg(test)]
        let action = match test_hooks
            .as_mut()
            .and_then(|hooks| hooks.precommit_action.take())
        {
            Some(action) => action,
            None => crate::service_manager::recover_app_transaction_on_host_start()?,
        };
        #[cfg(not(test))]
        let action = crate::service_manager::recover_app_transaction_on_host_start()?;
        match action {
            crate::service_manager::HostStartRecoveryAction::Proceed => {}
            crate::service_manager::HostStartRecoveryAction::HandedOffToService => {
                shutdown_task.abort();
                return Ok(ExitCode::SUCCESS);
            }
            crate::service_manager::HostStartRecoveryAction::PrecommitHealthOnly {
                transaction_id,
                generation_id,
                config_dir,
            } => {
                match run_precommit_health_only(
                    port,
                    &transaction_id,
                    &generation_id,
                    &config_dir,
                    shutdown_rx.clone(),
                )
                .await
                {
                    Ok(PrecommitWaitResult::AdmitBusiness(bound_port)) => {
                        let precheck = crate::paths::RuntimePaths::discover().and_then(|p| {
                            crate::updater::precheck_bridge_owner_takeover_paths(
                                &p.config_dir,
                                &p.effective_candidate_state_dir(),
                            )
                        });
                        if let Err(error) = precheck {
                            shutdown_task.abort();
                            return Err(error);
                        }
                        listen_port = bound_port;
                        eprintln!("{}", crate::child_process::reap_confirmed_orphans_on_boot());
                    }
                    Ok(PrecommitWaitResult::Shutdown) => {
                        shutdown_task.abort();
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(error) => {
                        shutdown_task.abort();
                        return Err(error);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        match crate::linux_service_manager::recover_interrupted_on_host_start()? {
            crate::linux_service_manager::LinuxHostStartAction::Proceed => {}
            crate::linux_service_manager::LinuxHostStartAction::ConvergedToBaseline => {
                shutdown_task.abort();
                return Ok(ExitCode::SUCCESS);
            }
        }
    }

    let initial_tcc_probe = tokio::task::spawn_blocking({
        let controller = host_tcc.clone();
        move || {
            #[cfg(test)]
            let _adopted_test_lock = crate::test_env::adopt_lock_token(test_lock_token);
            controller.verify_now()
        }
    });

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut prepared =
        mcp_http::prepare_candidate_server(listen_port, runtime_backend, Some(host_status.clone()))
            .await?;

    let bound_address = prepared.bound_address;
    let bound_port = bound_address.port();
    let paths = prepared.paths.clone();
    let config = prepared.config.clone();
    let runtime_token = prepared.runtime_token.clone();
    let mcp_success_count = prepared.mcp_success_count.clone();
    let cross_device_pool_slot = prepared.cross_device_pool.clone();
    let allow_spawn_herdr =
        should_allow_supervisor_spawn_herdr(&paths, prepared.runtime_backend.backend);

    update_status(&host_status, |status| {
        status.mcp.state = SubsystemHealthState::Ready;
        status.mcp.running = true;
        status.mcp.bound_port = Some(bound_port);
        status.mcp.reason = None;
    });

    #[cfg(test)]
    if let Some(hooks) = test_hooks.as_mut() {
        if let Some(tx) = hooks.bound_port_tx.take() {
            let _ = tx.send(bound_port);
        }
        if let Some(tx) = hooks.status_tx.take() {
            let _ = tx.send(host_status.clone());
        }
    }

    let (escalation_tx, mut escalation_rx) = watch::channel::<Option<HostEscalation>>(None);

    let (supervisor_stop_tx, supervisor_stop_rx) = watch::channel(false);
    let hygiene_task = {
        let hygiene_paths = paths.clone();
        let mut hygiene_shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let startup_paths = hygiene_paths.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(i64::MAX as u128) as i64;
                crate::log_rotate::rotate_runtime_logs(&startup_paths);
                let _ =
                    crate::native_host_install::sweep_stale_native_backups(&startup_paths, now_ms);
                let _ = crate::updater::sweep_terminal_update_job_dirs(&startup_paths, now_ms);
            })
            .await;

            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    changed = hygiene_shutdown_rx.changed() => {
                        if changed.is_err() || *hygiene_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        let tick_paths = hygiene_paths.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::log_rotate::rotate_runtime_logs(&tick_paths);
                        })
                        .await;
                    }
                }
            }
        })
    };
    let supervisor_task = if prepared.runtime_backend.backend == RuntimeBackend::Tui {
        Some(tokio::spawn(supervise_supervisor_task(
            paths.clone(),
            allow_spawn_herdr,
            host_status.clone(),
            supervisor_stop_rx,
            escalation_tx.clone(),
            #[cfg(test)]
            test_lock_token,
        )))
    } else {
        let backend_label = prepared.runtime_backend.backend.as_str();
        update_status(&host_status, |status| {
            status.supervisor.state = SubsystemHealthState::Absent;
            status.supervisor.running = false;
            status.supervisor.health_state = Some("not_applicable".to_owned());
            status.supervisor.reason = Some(format!(
                "supervisor_not_applicable_for_backend_{backend_label}"
            ));
        });
        None
    };

    let (link_stop_tx, link_stop_rx) = watch::channel(false);
    #[cfg(test)]
    let (link_budget_override, link_factory_override, handover_probe_override) =
        match test_hooks.as_mut() {
            Some(hooks) => (
                hooks.link_budget.take(),
                hooks.link_attempt_factory.take(),
                hooks.handover_probe.take(),
            ),
            None => (None, None, None),
        };
    let link_task = start_lazy_link_task(
        &paths,
        &config,
        bound_port,
        &runtime_token,
        host_generation,
        host_status.clone(),
        cross_device_pool_slot,
        link_stop_rx,
        escalation_tx.clone(),
        #[cfg(test)]
        link_budget_override,
        #[cfg(test)]
        link_factory_override,
        #[cfg(test)]
        handover_probe_override,
    );

    #[cfg(target_os = "macos")]
    let bridge_takeover = prepared.bridge_takeover.take();
    #[cfg(target_os = "macos")]
    let bridge_state_store = prepared.state_store.clone();
    #[cfg(target_os = "macos")]
    let bridge_takeover_task = bridge_takeover.map(|takeover| {
        let host_status = host_status.clone();
        let shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let takeover_for_retry = takeover.clone();
            crate::updater::run_bridge_owner_finalization_with_retry(
                &takeover,
                "herdr-host",
                shutdown_rx.clone(),
                move |_attempt| {
                    let takeover = takeover_for_retry.clone();
                    let bridge_state_store = bridge_state_store.clone();
                    let host_status = host_status.clone();
                    let shutdown_rx = shutdown_rx.clone();
                    async move {
                        let link_result = wait_for_host_link_health_for_takeover(
                            takeover.paths(),
                            &host_status,
                            shutdown_rx.clone(),
                        )
                        .await;
                        if *shutdown_rx.borrow() {
                            return Err("host shut down before takeover finalization".to_owned());
                        }
                        let join_res = tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            let _adopted_test_lock =
                                crate::test_env::adopt_lock_token(test_lock_token);
                            crate::updater::finalize_bridge_owner_takeover(
                                &takeover,
                                &bridge_state_store,
                                bound_port,
                                &shutdown_rx,
                                move || link_result,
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
        "herdr-mcp host {} listening on http://{bound_address}/mcp (pid={})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );

    let _ = initial_tcc_probe.await;
    let watchdog_exit_armed = watchdog_exit_armed_for_service_impl(
        std::env::var("HERDR_MCP_SERVICE_IMPL").ok().as_deref(),
        std::env::consts::OS,
    );
    let watchdog = spawn_mcp_watchdog(McpWatchdogConfig {
        bound_address,
        bearer_token: runtime_token,
        marker_path: paths
            .effective_candidate_state_dir()
            .join(MCP_WATCHDOG_MARKER_FILE),
        interval: MCP_WATCHDOG_INTERVAL,
        probe_timeout: MCP_WATCHDOG_PROBE_TIMEOUT,
        failure_threshold: MCP_WATCHDOG_FAILURE_THRESHOLD,
        mcp_success_count,
        exit_on_trigger: watchdog_exit_armed,
    });
    let watchdog_stop = watchdog.stop_signal();

    let combined_shutdown = async move {
        let mut shutdown_rx = shutdown_rx;
        let wait_shutdown = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = wait_shutdown => {}
            _ = wait_for_escalation(&mut escalation_rx) => {}
        }
        signal_watchdog_stop(&watchdog_stop);
    };

    let mcp_result = serve_mcp_and_track(prepared, host_status.clone(), combined_shutdown).await;
    watchdog.stop_and_join();
    let _ = shutdown_tx.send(true);
    shutdown_task.abort();
    await_bounded_task("hygiene", hygiene_task, LINK_SHUTDOWN_DRAIN).await;

    #[cfg(target_os = "macos")]
    if let Some(task) = bridge_takeover_task {
        await_bounded_task("bridge_takeover", task, LINK_SHUTDOWN_DRAIN).await;
    }

    // Ordered shutdown (P1-design §1): stop Link first (releasing LinkOwnerLock),
    // drop host TCC guards, then stop Supervisor and wait bounded drain windows.
    let _ = link_stop_tx.send(true);
    if let Some(task) = link_task {
        await_bounded_task("link", task, LINK_SHUTDOWN_DRAIN).await;
    }

    drop(host_tcc_guard);
    drop(tcc_guard);

    let _ = supervisor_stop_tx.send(true);
    if let Some(task) = supervisor_task {
        await_bounded_task("supervisor", task, SUPERVISOR_SHUTDOWN_DRAIN).await;
    }

    mcp_result?;
    if let Some(escalation) = escalation_tx.borrow().clone() {
        match escalation {
            HostEscalation::CrashLoop {
                subsystem,
                restarts,
                reason,
            } => {
                eprintln!(
                    "[herdr-host] error subsystem={subsystem} crash-loop budget exhausted ({restarts}); exiting with code {HOST_EXIT_CRASH_LOOP} for external service manager backoff: {reason}"
                );
            }
            HostEscalation::Fatal { subsystem, reason } => {
                eprintln!(
                    "[herdr-host] error subsystem={subsystem} fatal host condition; exiting with code {HOST_EXIT_CRASH_LOOP} for external service manager restart: {reason}"
                );
            }
        }
        return Ok(ExitCode::from(HOST_EXIT_CRASH_LOOP));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "macos")]
async fn wait_for_host_link_health_for_takeover(
    paths: &RuntimePaths,
    host_status: &Arc<RwLock<HostRuntimeStatus>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    #[cfg(test)]
    if crate::updater::has_bridge_owner_link_health_override(&paths.config_dir) {
        return Ok(());
    }
    #[cfg(not(test))]
    let _ = paths;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        enum LinkCheck {
            Ready,
            Wait,
            Fail(String),
        }
        let state = {
            let guard = host_status
                .read()
                .map_err(|_| "host status lock poisoned".to_owned())?;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            let online_ok = link_telemetry::verify_link_online_observation(
                guard.link.transport_state.as_deref(),
                (guard.link.state == SubsystemHealthState::Ready && guard.link.running)
                    .then_some(now_ms),
                now_ms,
                link_telemetry::LINK_ONLINE_FRESHNESS_WINDOW_MS,
            )
            .is_ok();
            if !guard.link.configured || online_ok {
                LinkCheck::Ready
            } else if guard.link.state == SubsystemHealthState::Stopped
                || guard.link.crash_loop
                || guard.link.budget_exhausted
            {
                LinkCheck::Fail(
                    guard
                        .link
                        .reason
                        .clone()
                        .unwrap_or_else(|| "link_not_running".to_owned()),
                )
            } else if !guard.link.running {
                let reason = guard.link.reason.as_deref().unwrap_or("");
                if reason.starts_with("link_owner_")
                    || reason.starts_with(HANDOVER_BLOCKED_REASON)
                    || reason == "link_starting"
                {
                    LinkCheck::Wait
                } else {
                    LinkCheck::Fail(if reason.is_empty() {
                        "link_not_running".to_owned()
                    } else {
                        reason.to_owned()
                    })
                }
            } else {
                LinkCheck::Wait
            }
        };
        match state {
            LinkCheck::Ready => return Ok(()),
            LinkCheck::Fail(reason) => {
                return Err(format!("link health check failed: {reason}"));
            }
            LinkCheck::Wait => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("link health check timed out before reaching online".to_owned());
        }
        if *shutdown_rx.borrow() {
            return Err("host shut down before link became healthy".to_owned());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return Err("host shut down before link became healthy".to_owned());
                }
            }
        }
    }
}

async fn serve_mcp_and_track<F>(
    prepared: PreparedCandidateServer,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    shutdown: F,
) -> Result<(), String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let result = mcp_http::serve_prepared_candidate(prepared, shutdown).await;
    update_status(&host_status, |status| {
        status.mcp.running = false;
        match &result {
            Ok(()) => {
                status.mcp.state = SubsystemHealthState::Stopped;
                status.mcp.reason = Some("host_stopped".to_owned());
            }
            Err(error) => {
                status.mcp.state = SubsystemHealthState::Degraded;
                status.mcp.reason = Some(error.clone());
            }
        }
    });
    result
}

fn should_allow_supervisor_spawn_herdr(paths: &RuntimePaths, backend: RuntimeBackend) -> bool {
    if backend != RuntimeBackend::Tui {
        return false;
    }
    if paths.instance.is_named() {
        return std::env::var_os("HERDR_BIN").is_some();
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn start_lazy_link_task(
    paths: &RuntimePaths,
    config: &Config,
    bound_port: u16,
    runtime_token: &str,
    host_generation: String,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    cross_device_pool_slot: crate::mcp_http::CrossDevicePoolSlot,
    stop_rx: watch::Receiver<bool>,
    escalation_tx: watch::Sender<Option<HostEscalation>>,
    #[cfg(test)] budget_override: Option<RestartBudget>,
    #[cfg(test)] attempt_factory_override: Option<LinkAttemptFactory>,
    #[cfg(test)] handover_probe_override: Option<LegacyLinkHandoverProbe>,
) -> Option<tokio::task::JoinHandle<()>> {
    match load_link_config_for_host(paths, config, bound_port, runtime_token) {
        Ok(None) => {
            update_status(&host_status, |status| {
                status.link.configured = false;
                status.link.state = SubsystemHealthState::Absent;
                status.link.running = false;
                status.link.transport_state = None;
                status.link.reason = Some("edge_not_configured".to_owned());
            });
            None
        }
        Err(error) => {
            eprintln!("[herdr-host] warn link task disabled due to config error: {error}");
            update_status(&host_status, |status| {
                status.link.configured = true;
                status.link.state = SubsystemHealthState::Degraded;
                status.link.running = false;
                status.link.transport_state = None;
                status.link.reason = Some(error);
            });
            None
        }
        Ok(Some(link_config)) => {
            // The migration executor (P1-4F) supplies the captured-PID exit proof;
            // until that proof is persisted in the active migration journal,
            // managed split→single admission stays blocked while a named-instance
            // rehearsal reasons over an isolated launchd plane.
            let stop_proof =
                crate::migration_journal::read_split_link_stop_proof(&paths.config_dir);
            #[cfg(test)]
            let handover_probe = Arc::new(
                handover_probe_override
                    .unwrap_or_else(|| link_handover_probe(paths, stop_proof.clone())),
            );
            #[cfg(not(test))]
            let handover_probe = Arc::new(link_handover_probe(paths, stop_proof));
            #[cfg(test)]
            let budget = budget_override.unwrap_or_else(RestartBudget::default_budget);
            #[cfg(not(test))]
            let budget = RestartBudget::default_budget();
            update_status(&host_status, |status| {
                status.link.configured = true;
                status.link.state = SubsystemHealthState::Degraded;
                status.link.running = true;
                status.link.restart_budget = budget.max_restarts();
                status.link.transport_state = Some(link_telemetry::STATE_CONNECTING.to_owned());
                status.link.reason = Some("link_starting".to_owned());
            });
            let cross_device_pool = config
                .edge_public_origin
                .as_deref()
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .and_then(|origin| {
                    let identity = crate::contract::identity().ok()?;
                    let xdev_cfg = crate::mcp_stdio_shim::CrossDeviceClientConfig::from_parts(
                        link_config.workstation_id.clone(),
                        paths.instance.name().unwrap_or("default").to_owned(),
                        origin.to_owned(),
                        link_config.device_auth.clone(),
                        u64::from(identity.epoch),
                        identity.hash,
                    );
                    crate::cross_device_pool::CrossDevicePool::new(xdev_cfg)
                        .ok()
                        .map(Arc::new)
                });
            if let Some(pool) = cross_device_pool.as_ref()
                && let Ok(mut guard) = cross_device_pool_slot.write()
            {
                *guard = Some(Arc::clone(pool));
            }
            Some(tokio::spawn(supervise_link_task_with_pool(
                link_config,
                bound_port,
                paths.config_dir.clone(),
                host_generation,
                handover_probe,
                budget,
                host_status,
                cross_device_pool,
                stop_rx,
                escalation_tx,
                #[cfg(test)]
                attempt_factory_override,
            )))
        }
    }
}

fn make_link_transport_state_callback(
    host_status: Arc<RwLock<HostRuntimeStatus>>,
) -> Arc<dyn Fn(&'static str) + Send + Sync> {
    Arc::new(move |transport_state| {
        update_status(&host_status, |host| {
            host.link.transport_state = Some(transport_state.to_owned());
            match transport_state {
                link_telemetry::STATE_ONLINE => {
                    host.link.state = SubsystemHealthState::Ready;
                    host.link.running = true;
                    host.link.reason = None;
                }
                link_telemetry::STATE_CONNECTING => {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = true;
                    host.link.reason = Some("link_transport_connecting".to_owned());
                }
                link_telemetry::STATE_RECONNECTING => {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = true;
                    host.link.reason = Some("link_transport_reconnecting".to_owned());
                }
                _ => {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = false;
                    host.link.reason = Some("link_transport_offline".to_owned());
                }
            }
        });
    })
}

/// Acquire the per-instance `link-owner.lock` before opening any Edge
/// connection. While another live host/Link owns the lock (e.g. during update
/// handoff), wait cooperatively without opening a duplicate Link or consuming
/// the crash-loop restart budget.
///
/// The split→single handover gate runs first and again after the lock is held:
/// a legacy external Link owner (`link-prod`/`link`) that predates
/// `LinkOwnerLock` must be stopped and its plist moved out before this process
/// may connect. Evidence unknown is never treated as absence.
async fn acquire_link_owner_lock_or_wait(
    lock_dir: &Path,
    handover_probe: &LegacyLinkHandoverProbe,
    workstation_id: &str,
    bound_port: u16,
    host_status: &Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<Option<LinkOwnerLock>, String> {
    // Consecutive gate-blocked probes, used only to space out the handover
    // retry; a clear gate resets it so a later block starts at the base delay.
    let mut blocked_streak = 0_u32;
    loop {
        if *stop_rx.borrow() {
            return Ok(None);
        }
        if let SplitToSingleHandover::Blocked(evidence) = handover_probe.assess() {
            report_link_handover_blocked(host_status, &evidence);
            if !wait_handover_retry(blocked_streak, stop_rx).await {
                return Ok(None);
            }
            blocked_streak = blocked_streak.saturating_add(1);
            continue;
        }
        blocked_streak = 0;
        match LinkOwnerLock::try_acquire(lock_dir, "single_host", workstation_id, Some(bound_port))?
        {
            LinkOwnerLockStatus::Acquired(lock) => {
                // Close the race between the gate and the lock: a legacy owner
                // may have reappeared while this process was waiting.
                if let SplitToSingleHandover::Blocked(evidence) = handover_probe.assess() {
                    drop(lock);
                    report_link_handover_blocked(host_status, &evidence);
                    if !wait_handover_retry(0, stop_rx).await {
                        return Ok(None);
                    }
                    blocked_streak = 1;
                    continue;
                }
                return Ok(Some(lock));
            }
            LinkOwnerLockStatus::HeldBy(holder) => {
                let reason = match holder {
                    Some(info) => format!("link_owner_held_by_pid:{}", info.pid),
                    None => "link_owner_lock_held".to_owned(),
                };
                update_status(host_status, |host| {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(reason);
                });
                tokio::select! {
                    _ = tokio::time::sleep(LINK_OWNER_LOCK_POLL) => {}
                    _ = wait_until_stopped(stop_rx) => return Ok(None),
                }
            }
        }
    }
}

/// Bounded exponential delay for `streak` consecutive blocked gate probes.
fn handover_retry_delay(streak: u32) -> Duration {
    let multiplier = 1_u32 << streak.min(5);
    LINK_HANDOVER_RETRY_BASE
        .saturating_mul(multiplier)
        .min(LINK_HANDOVER_RETRY_MAX)
}

/// Sleep before re-probing a blocked handover gate. `false` means the host is
/// stopping, so the caller must give up instead of probing again.
async fn wait_handover_retry(streak: u32, stop_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(handover_retry_delay(streak)) => true,
        _ = wait_until_stopped(stop_rx) => false,
    }
}

/// Map a finished Link attempt onto a supervision outcome.
fn link_attempt_outcome(result: Result<LinkExitKind, String>) -> TaskAttemptOutcome {
    match result {
        Ok(LinkExitKind::Stopped) => TaskAttemptOutcome::Stopped,
        Ok(
            kind @ (LinkExitKind::AuthRejected
            | LinkExitKind::ContractRejected
            | LinkExitKind::Superseded),
        ) => TaskAttemptOutcome::Terminal {
            reason: format!("link_exit_{}", kind.as_str()),
        },
        Ok(kind) => TaskAttemptOutcome::Transient {
            reason: format!("link_exit_{}", kind.as_str()),
        },
        Err(error) => TaskAttemptOutcome::Transient { reason: error },
    }
}

/// Stop a Link attempt and wait for it (bounded). A graceful stop closes the
/// Edge socket and only returns once the socket driver reported the close, so
/// "attempt ended" also means "no Edge connection left": the caller may release
/// `LinkOwnerLock` afterwards.
///
/// Forced cancellation is the bounded fallback and is ownership-safe on its own:
/// the attempt's transport layer (in-flight dial and socket driver) holds a
/// share of the same lock, so `LinkOwnerLock` stays taken until the last socket
/// of this owner is gone, even when the daemon task is aborted.
async fn drain_link_attempt<F, T>(attempt_stop: &watch::Sender<bool>, attempt: &mut F) -> Option<T>
where
    F: Future<Output = T> + Unpin,
{
    let _ = attempt_stop.send(true);
    // On timeout the future is dropped right here, in the lock-owning task, so
    // any socket it still owns is torn down with it.
    tokio::time::timeout(LINK_SHUTDOWN_DRAIN, attempt)
        .await
        .ok()
}

fn report_link_handover_blocked(host_status: &Arc<RwLock<HostRuntimeStatus>>, evidence: &[String]) {
    let reason = format!(
        "{}:{}",
        crate::link::handover::HANDOVER_BLOCKED_REASON,
        evidence.join(",")
    );
    update_status(host_status, |host| {
        host.link.state = SubsystemHealthState::Degraded;
        host.link.running = false;
        host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
        host.link.reason = Some(reason);
    });
}

/// Watch the split→single handover while the in-process Link is online.
///
/// Returns the blocked reason as soon as a legacy external Link owner reappears,
/// so the caller can drain this Link rather than hold a second Edge owner.
async fn wait_for_handover_revocation(
    probe: Arc<LegacyLinkHandoverProbe>,
    host_status: &Arc<RwLock<HostRuntimeStatus>>,
) -> String {
    loop {
        tokio::time::sleep(LINK_HANDOVER_WATCH_INTERVAL).await;
        if let SplitToSingleHandover::Blocked(evidence) = probe.assess() {
            report_link_handover_blocked(host_status, &evidence);
            return format!("{HANDOVER_BLOCKED_REASON}:{}", evidence.join(","));
        }
    }
}

const MAX_CONCURRENT_EDGE_PROBES: usize = 1;

enum OffPoolProbeOutcome {
    Completed(Result<(), crate::link::edge_contract::EdgeContractError>),
    Stopped,
    Failed(String),
}

async fn run_edge_contract_probe_off_pool_with_semaphore(
    probe_cfg: crate::link::daemon::LinkDaemonConfig,
    stop_rx: &mut watch::Receiver<bool>,
    semaphore: Arc<tokio::sync::Semaphore>,
) -> OffPoolProbeOutcome {
    run_edge_contract_probe_off_pool_with_probe(
        probe_cfg,
        stop_rx,
        semaphore,
        probe_edge_contract_for_host,
    )
    .await
}

async fn run_edge_contract_probe_off_pool_with_probe<F>(
    probe_cfg: crate::link::daemon::LinkDaemonConfig,
    stop_rx: &mut watch::Receiver<bool>,
    semaphore: Arc<tokio::sync::Semaphore>,
    probe_fn: F,
) -> OffPoolProbeOutcome
where
    F: FnOnce(
            &crate::link::daemon::LinkDaemonConfig,
        ) -> Result<(), crate::link::edge_contract::EdgeContractError>
        + Send
        + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return OffPoolProbeOutcome::Failed(
            "edge_health_probe_concurrency_limit_reached".to_owned(),
        );
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    #[cfg(test)]
    let lock_token = crate::test_env::lock_token_if_owned();
    if let Err(error) = std::thread::Builder::new()
        .name("herdr-link-edge-probe".to_owned())
        .spawn(move || {
            #[cfg(test)]
            let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
            let _permit = permit;
            let _ = tx.send(probe_fn(&probe_cfg));
        })
    {
        return OffPoolProbeOutcome::Failed(format!("edge_health_probe_spawn_failed: {error}"));
    }
    tokio::select! {
        res = rx => match res {
            Ok(result) => OffPoolProbeOutcome::Completed(result),
            Err(_) => OffPoolProbeOutcome::Failed("edge_health_probe_panicked".to_owned()),
        },
        _ = wait_until_stopped(stop_rx) => OffPoolProbeOutcome::Stopped,
    }
}

/// Wait for the Edge `/health` contract preflight to succeed when Edge is
/// transiently unreachable (e.g. offline laptop), without falsely triggering
/// host crash-loop escalation. Incompatible contracts still fail closed
/// immediately as `Terminal`.
async fn probe_edge_contract_until_reachable(
    cfg: &crate::link::daemon::LinkDaemonConfig,
    host_status: &Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: &mut watch::Receiver<bool>,
    edge_probe_semaphore: &Arc<tokio::sync::Semaphore>,
) -> Option<TaskAttemptOutcome> {
    let mut streak = 0_u32;
    loop {
        if *stop_rx.borrow() {
            return Some(TaskAttemptOutcome::Stopped);
        }
        match run_edge_contract_probe_off_pool_with_semaphore(
            cfg.clone(),
            stop_rx,
            Arc::clone(edge_probe_semaphore),
        )
        .await
        {
            OffPoolProbeOutcome::Completed(Ok(())) => return None,
            OffPoolProbeOutcome::Completed(Err(error)) if error.is_transport_unavailable() => {
                let shift = streak.min(16);
                streak = streak.saturating_add(1);
                let multiplier = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
                let delay = LINK_OFFLINE_PROBE_RETRY_BASE
                    .checked_mul(multiplier)
                    .unwrap_or(LINK_OFFLINE_PROBE_RETRY_MAX)
                    .min(LINK_OFFLINE_PROBE_RETRY_MAX);
                let reason = format!("edge_health_unreachable: {error}");
                update_status(host_status, |host| {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_RECONNECTING.to_owned());
                    host.link.reason = Some(reason);
                });
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wait_until_stopped(stop_rx) => return Some(TaskAttemptOutcome::Stopped),
                }
            }
            OffPoolProbeOutcome::Completed(Err(error)) => {
                return Some(TaskAttemptOutcome::Terminal {
                    reason: format!("edge_contract_rejected: {error}"),
                });
            }
            OffPoolProbeOutcome::Stopped => return Some(TaskAttemptOutcome::Stopped),
            OffPoolProbeOutcome::Failed(reason) => {
                return Some(TaskAttemptOutcome::Transient { reason });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
async fn supervise_link_task(
    link_config: crate::link::daemon::LinkDaemonConfig,
    bound_port: u16,
    lock_dir: std::path::PathBuf,
    host_generation: String,
    handover_probe: Arc<LegacyLinkHandoverProbe>,
    budget: RestartBudget,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: watch::Receiver<bool>,
    escalation_tx: watch::Sender<Option<HostEscalation>>,
    #[cfg(test)] attempt_factory_override: Option<LinkAttemptFactory>,
) {
    supervise_link_task_with_pool(
        link_config,
        bound_port,
        lock_dir,
        host_generation,
        handover_probe,
        budget,
        host_status,
        None,
        stop_rx,
        escalation_tx,
        #[cfg(test)]
        attempt_factory_override,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn supervise_link_task_with_pool(
    link_config: crate::link::daemon::LinkDaemonConfig,
    bound_port: u16,
    lock_dir: std::path::PathBuf,
    host_generation: String,
    handover_probe: Arc<LegacyLinkHandoverProbe>,
    budget: RestartBudget,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    cross_device_pool: Option<Arc<crate::cross_device_pool::CrossDevicePool>>,
    stop_rx: watch::Receiver<bool>,
    escalation_tx: watch::Sender<Option<HostEscalation>>,
    #[cfg(test)] mut attempt_factory_override: Option<LinkAttemptFactory>,
) {
    #[cfg(test)]
    let should_run_startup_self_claim = attempt_factory_override.is_none();
    #[cfg(not(test))]
    let should_run_startup_self_claim = true;
    if should_run_startup_self_claim
        && link_config.device_auth.bearer_secret().is_some()
        && link_config.device_auth.ed25519_keypair().is_none()
    {
        // Best-effort non-blocking OS thread: never await `tokio::task::spawn_blocking`
        // here so Link startup remains immune to blocking-pool saturation.
        let claim_dir = lock_dir.clone();
        let mut claim_cfg = link_config.clone();
        let claim_pool = cross_device_pool.clone();
        let _ = std::thread::Builder::new()
            .name("herdr-self-claim".to_owned())
            .spawn(move || {
                crate::link::run::maybe_self_claim_on_startup_in(&claim_dir, &mut claim_cfg);
                if claim_cfg.device_auth.ed25519_keypair().is_some()
                    && let Some(pool) = claim_pool
                {
                    pool.update_auth(claim_cfg.device_auth);
                }
            });
    }
    let status_for_events = host_status.clone();
    let edge_probe_semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_EDGE_PROBES));
    let direct_recovery_semaphore = crate::link::io_loop::new_direct_recovery_semaphore();
    // Admission gate feeding the daemon's dial-time check.
    let dial_admission = {
        let probe = Arc::clone(&handover_probe);
        Arc::new(move || probe.assess().blocked_reason())
            as Arc<dyn Fn() -> Option<String> + Send + Sync>
    };

    #[cfg(test)]
    let factory_cell = Arc::new(tokio::sync::Mutex::new(attempt_factory_override.take()));

    run_supervised_task(
        "link",
        budget,
        stop_rx,
        move |mut attempt_stop_rx| {
            let cfg = link_config.clone();
            let status = host_status.clone();
            let lock_dir = lock_dir.clone();
            let host_generation = host_generation.clone();
            let handover_probe = Arc::clone(&handover_probe);
            let dial_admission = Arc::clone(&dial_admission);
            let edge_probe_semaphore = Arc::clone(&edge_probe_semaphore);
            let direct_recovery_semaphore = Arc::clone(&direct_recovery_semaphore);
            #[cfg(test)]
            let factory_cell = factory_cell.clone();
            async move {
                let owner_lock = Arc::new(
                    match acquire_link_owner_lock_or_wait(
                        &lock_dir,
                        handover_probe.as_ref(),
                        &cfg.workstation_id,
                        bound_port,
                        &status,
                        &mut attempt_stop_rx,
                    )
                    .await
                    {
                        Ok(Some(lock)) => lock,
                        Ok(None) => return TaskAttemptOutcome::Stopped,
                        Err(error) => return TaskAttemptOutcome::Transient { reason: error },
                    },
                );

                // Every stop of this attempt goes through an attempt-local
                // channel, so a handover revocation drains the daemon (closing its
                // Edge socket) instead of detaching it.
                let (attempt_stop_tx, attempt_stop) = watch::channel(*attempt_stop_rx.borrow());
                let mut parent_stop_rx = attempt_stop_rx;
                let on_state = make_link_transport_state_callback(status.clone());

                #[cfg(test)]
                let attempt_from_factory = {
                    let mut guard = factory_cell.lock().await;
                    guard.as_mut().map(|factory| {
                        factory(attempt_stop.clone(), status.clone(), on_state.clone())
                    })
                };
                #[cfg(not(test))]
                let attempt_from_factory: Option<LinkAttemptFuture> = None;

                // The attempt future is polled *in this task*, next to the lock and
                // the revocation watcher: cancelling the supervisor cancels the
                // daemon too, so no socket-owning task can be left detached.
                let attempt = match attempt_from_factory {
                    Some(attempt) => attempt,
                    None => {
                        if let Some(early) = probe_edge_contract_until_reachable(
                            &cfg,
                            &status,
                            &mut parent_stop_rx,
                            &edge_probe_semaphore,
                        )
                        .await
                        {
                            return early;
                        }
                        Box::pin(run_link_daemon_with_shutdown(
                            cfg,
                            attempt_stop,
                            Some(on_state),
                            Some(HostLinkMode {
                                generation: host_generation.clone(),
                                dial_admission: Some(Arc::clone(&dial_admission)),
                                owner_lock: Arc::clone(&owner_lock),
                                direct_recovery_semaphore,
                            }),
                        ))
                    }
                };

                // Panic isolation without a second task: a panicking attempt is
                // caught here, unwinding its own state (and sockets) first.
                let mut attempt = std::panic::AssertUnwindSafe(attempt).catch_unwind();

                // `owner_lock` lives in this task and every exit path first waits
                // for the attempt to end, so the lock is released exactly when no
                // Edge connection of this owner is left.
                let outcome = tokio::select! {
                    result = &mut attempt => match result {
                        Ok(result) => link_attempt_outcome(result),
                        Err(_) => TaskAttemptOutcome::Transient {
                            reason: "link_attempt_panicked".to_owned(),
                        },
                    },
                    _ = wait_until_stopped(&mut parent_stop_rx) => {
                        let _ = drain_link_attempt(&attempt_stop_tx, &mut attempt).await;
                        TaskAttemptOutcome::Stopped
                    }
                    reason = wait_for_handover_revocation(
                        Arc::clone(&handover_probe),
                        &status,
                    ) => {
                        // Revoked by a reappearing legacy owner: drain this Link
                        // (close the Edge socket) before the lock is released.
                        match drain_link_attempt(&attempt_stop_tx, &mut attempt).await {
                            Some(Ok(_)) => {}
                            Some(Err(_)) => eprintln!(
                                "[herdr-host] warn link panicked during handover drain"
                            ),
                            None => eprintln!(
                                "[herdr-host] warn link drain after handover revocation timed out"
                            ),
                        }
                        TaskAttemptOutcome::Transient { reason }
                    }
                };
                // Explicit order: the attempt future (and with it every socket it
                // still owns) is dropped before this task's lock share.
                drop(attempt);
                drop(owner_lock);
                outcome
            }
        },
        move |event| {
            let mut escalation = None;
            update_status(&status_for_events, |host| match &event {
                SupervisionEvent::RestartScheduled {
                    restarts, reason, ..
                } => {
                    host.link.restarts = *restarts;
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(reason.clone());
                }
                SupervisionEvent::BudgetExhausted { restarts, reason } => {
                    host.link.restarts = *restarts;
                    host.link.budget_exhausted = true;
                    host.link.crash_loop = true;
                    host.link.state = SubsystemHealthState::Stopped;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(format!("crash_loop_budget_exhausted: {reason}"));
                    host.supervision.crash_loop = true;
                    host.supervision.escalated_to_external_manager = true;
                    host.supervision.exit_reason = Some(format!("link_crash_loop: {reason}"));
                    escalation = Some(HostEscalation::CrashLoop {
                        subsystem: "link",
                        restarts: *restarts,
                        reason: reason.clone(),
                    });
                }
                SupervisionEvent::FatalHost { reason } => {
                    host.link.state = SubsystemHealthState::Stopped;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(reason.clone());
                    host.supervision.escalated_to_external_manager = true;
                    host.supervision.exit_reason = Some(format!("link_fatal: {reason}"));
                    escalation = Some(HostEscalation::Fatal {
                        subsystem: "link",
                        reason: reason.clone(),
                    });
                }
                SupervisionEvent::Terminal { reason } => {
                    host.link.state = SubsystemHealthState::Degraded;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(reason.clone());
                }
                SupervisionEvent::Stopped => {
                    host.link.state = SubsystemHealthState::Stopped;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some("host_stopped".to_owned());
                }
            });
            if let Some(esc) = escalation {
                let _ = escalation_tx.send(Some(esc));
            }
        },
    )
    .await;
}

async fn supervise_supervisor_task(
    paths: RuntimePaths,
    allow_spawn_herdr: bool,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: watch::Receiver<bool>,
    escalation_tx: watch::Sender<Option<HostEscalation>>,
    #[cfg(test)] test_lock_token: Option<crate::test_env::LockToken>,
) {
    let budget = RestartBudget::default_budget();
    let status_for_events = host_status.clone();
    run_supervised_task(
        "supervisor",
        budget,
        stop_rx,
        move |mut attempt_stop_rx| {
            let paths = paths.clone();
            let status = host_status.clone();
            async move {
                let (sync_stop_tx, sync_stop_rx) = std::sync::mpsc::channel();
                let bridge = tokio::spawn(async move {
                    if *attempt_stop_rx.borrow() {
                        let _ = sync_stop_tx.send(());
                        return;
                    }
                    while attempt_stop_rx.changed().await.is_ok() {
                        if *attempt_stop_rx.borrow() {
                            let _ = sync_stop_tx.send(());
                            break;
                        }
                    }
                });
                let update_status_ref = status.clone();
                let on_update: Arc<dyn Fn(SupervisorTickSnapshot) + Send + Sync> =
                    Arc::new(move |tick| {
                        update_status(&update_status_ref, |host| {
                            host.supervisor.reconciles =
                                host.supervisor.reconciles.saturating_add(1);
                            host.supervisor.health_state = Some(tick.health_state.clone());
                            match tick.health_state.as_str() {
                                "healthy" => {
                                    host.supervisor.state = SubsystemHealthState::Ready;
                                    host.supervisor.running = true;
                                    host.supervisor.reason = None;
                                }
                                "user_stopped" => {
                                    host.supervisor.state = SubsystemHealthState::Stopped;
                                    host.supervisor.running = false;
                                    host.supervisor.reason = tick
                                        .last_reason
                                        .or_else(|| Some("user_stopped".to_owned()));
                                }
                                "not_applicable" => {
                                    host.supervisor.state = SubsystemHealthState::Absent;
                                    host.supervisor.running = false;
                                    host.supervisor.reason = tick.last_reason;
                                }
                                "unknown" => {
                                    host.supervisor.state = SubsystemHealthState::Unknown;
                                    host.supervisor.running = true;
                                    host.supervisor.reason = tick.last_reason;
                                }
                                other => {
                                    host.supervisor.state = SubsystemHealthState::Degraded;
                                    host.supervisor.running = true;
                                    host.supervisor.reason =
                                        Some(tick.last_reason.unwrap_or_else(|| {
                                            format!("supervisor_state:{other}")
                                        }));
                                }
                            }
                        });
                    });
                let result = tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    let _adopted_test_lock = crate::test_env::adopt_lock_token(test_lock_token);
                    herdr_supervisor::run_in_process_loop(
                        paths,
                        allow_spawn_herdr,
                        sync_stop_rx,
                        on_update,
                    )
                })
                .await;
                bridge.abort();
                match result {
                    Ok(Ok(())) => TaskAttemptOutcome::Stopped,
                    Ok(Err(error)) => TaskAttemptOutcome::Transient { reason: error },
                    Err(join_error) => TaskAttemptOutcome::Transient {
                        reason: format!("supervisor_task_panicked: {join_error}"),
                    },
                }
            }
        },
        move |event| {
            let mut escalation = None;
            update_status(&status_for_events, |host| match &event {
                SupervisionEvent::RestartScheduled {
                    restarts, reason, ..
                } => {
                    host.supervisor.restarts = *restarts;
                    host.supervisor.state = SubsystemHealthState::Degraded;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some(reason.clone());
                }
                SupervisionEvent::BudgetExhausted { restarts, reason } => {
                    host.supervisor.restarts = *restarts;
                    host.supervisor.budget_exhausted = true;
                    host.supervisor.crash_loop = true;
                    host.supervisor.state = SubsystemHealthState::Stopped;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some(format!("crash_loop_budget_exhausted: {reason}"));
                    host.supervision.crash_loop = true;
                    host.supervision.escalated_to_external_manager = true;
                    host.supervision.exit_reason = Some(format!("supervisor_crash_loop: {reason}"));
                    escalation = Some(HostEscalation::CrashLoop {
                        subsystem: "supervisor",
                        restarts: *restarts,
                        reason: reason.clone(),
                    });
                }
                SupervisionEvent::FatalHost { reason } => {
                    host.supervisor.state = SubsystemHealthState::Stopped;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some(reason.clone());
                    host.supervision.escalated_to_external_manager = true;
                    host.supervision.exit_reason = Some(format!("supervisor_fatal: {reason}"));
                    escalation = Some(HostEscalation::Fatal {
                        subsystem: "supervisor",
                        reason: reason.clone(),
                    });
                }
                SupervisionEvent::Terminal { reason } => {
                    host.supervisor.state = SubsystemHealthState::Degraded;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some(reason.clone());
                }
                SupervisionEvent::Stopped => {
                    host.supervisor.state = SubsystemHealthState::Stopped;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some("host_stopped".to_owned());
                }
            });
            if let Some(esc) = escalation {
                let _ = escalation_tx.send(Some(esc));
            }
        },
    )
    .await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SupervisionEvent {
    RestartScheduled {
        restarts: u32,
        delay: Duration,
        reason: String,
    },
    BudgetExhausted {
        restarts: u32,
        reason: String,
    },
    FatalHost {
        reason: String,
    },
    Terminal {
        reason: String,
    },
    Stopped,
}

/// Generic bounded-restart task supervisor loop.
///
/// Transient failures within budget never propagate to sibling tasks or MCP.
/// Once the restart budget is exhausted (crash loop) or a host-level fatal
/// outcome occurs, supervision stops retrying and emits an event so the host
/// can yield to the external service manager.
pub(crate) async fn run_supervised_task<F, Fut, E>(
    name: &'static str,
    mut budget: RestartBudget,
    mut stop_rx: watch::Receiver<bool>,
    mut run_attempt: F,
    mut on_event: E,
) where
    F: FnMut(watch::Receiver<bool>) -> Fut,
    Fut: Future<Output = TaskAttemptOutcome>,
    E: FnMut(SupervisionEvent),
{
    loop {
        if *stop_rx.borrow() {
            on_event(SupervisionEvent::Stopped);
            return;
        }
        match run_attempt(stop_rx.clone()).await {
            TaskAttemptOutcome::Stopped => {
                on_event(SupervisionEvent::Stopped);
                return;
            }
            TaskAttemptOutcome::Terminal { reason } => {
                eprintln!("[herdr-host] warn subsystem={name} terminal exit: {reason}");
                on_event(SupervisionEvent::Terminal { reason });
                return;
            }
            TaskAttemptOutcome::FatalHost { reason } => {
                eprintln!("[herdr-host] error subsystem={name} fatal host condition: {reason}");
                on_event(SupervisionEvent::FatalHost { reason });
                return;
            }
            TaskAttemptOutcome::Transient { reason } => {
                if *stop_rx.borrow() {
                    on_event(SupervisionEvent::Stopped);
                    return;
                }
                match budget.record_failure(Instant::now()) {
                    Some(delay) => {
                        let restarts = budget.total_restarts();
                        eprintln!(
                            "[herdr-host] warn subsystem={name} transient failure ({restarts}/{}): {reason}; restarting in {}ms",
                            budget.max_restarts(),
                            delay.as_millis()
                        );
                        on_event(SupervisionEvent::RestartScheduled {
                            restarts,
                            delay,
                            reason,
                        });
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = wait_until_stopped(&mut stop_rx) => {
                                on_event(SupervisionEvent::Stopped);
                                return;
                            }
                        }
                    }
                    None => {
                        let restarts = budget.total_restarts();
                        eprintln!(
                            "[herdr-host] error subsystem={name} restart budget exhausted ({restarts}/{}): {reason}",
                            budget.max_restarts()
                        );
                        on_event(SupervisionEvent::BudgetExhausted { restarts, reason });
                        return;
                    }
                }
            }
        }
    }
}

async fn wait_until_stopped(stop_rx: &mut watch::Receiver<bool>) {
    if *stop_rx.borrow() {
        return;
    }
    while stop_rx.changed().await.is_ok() {
        if *stop_rx.borrow() {
            return;
        }
    }
}

async fn wait_for_escalation(escalation_rx: &mut watch::Receiver<Option<HostEscalation>>) {
    if escalation_rx.borrow().is_some() {
        return;
    }
    while escalation_rx.changed().await.is_ok() {
        if escalation_rx.borrow().is_some() {
            return;
        }
    }
}

async fn await_bounded_task(
    name: &'static str,
    mut handle: tokio::task::JoinHandle<()>,
    timeout: Duration,
) {
    tokio::select! {
        _ = &mut handle => {}
        _ = tokio::time::sleep(timeout) => {
            eprintln!("[herdr-host] warn subsystem={name} did not stop within {}ms; aborting task", timeout.as_millis());
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn update_status(
    status: &Arc<RwLock<HostRuntimeStatus>>,
    mutate: impl FnOnce(&mut HostRuntimeStatus),
) {
    if let Ok(mut guard) = status.write() {
        mutate(&mut guard);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct McpWatchdogDiagnostic {
    kind: String,
    exit_code: u8,
    exit_armed: bool,
    pid: u32,
    bound_address: String,
    consecutive_failures: u32,
    interval_ms: u64,
    probe_timeout_ms: u64,
    last_error: String,
    mcp_success_count_at_window_start: u64,
    mcp_success_count_at_exit: u64,
    triggered_at_ms: u64,
}

struct McpWatchdogConfig {
    bound_address: SocketAddr,
    bearer_token: String,
    marker_path: PathBuf,
    interval: Duration,
    probe_timeout: Duration,
    failure_threshold: u32,
    mcp_success_count: Arc<AtomicU64>,
    exit_on_trigger: bool,
}

/// Only self-terminate with exit(75) when an external supervisor (`launchd` on
/// macOS, `systemd --user` on Linux) is proven by `HERDR_MCP_SERVICE_IMPL` to
/// restart the process automatically. Unsupervised deployments (Windows,
/// Linux `rust-process-user`, foreground `host run`) emit diagnostics without
/// killing the host.
fn watchdog_exit_armed_for_service_impl(service_impl: Option<&str>, target_os: &str) -> bool {
    (target_os == "macos" && service_impl == Some("rust-v1"))
        || (target_os == "linux" && service_impl == Some("rust-systemd-user"))
}

struct McpWatchdogHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl McpWatchdogHandle {
    fn stop_signal(&self) -> Arc<(Mutex<bool>, Condvar)> {
        Arc::clone(&self.stop)
    }

    fn stop_and_join(mut self) {
        signal_watchdog_stop(&self.stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for McpWatchdogHandle {
    fn drop(&mut self) {
        signal_watchdog_stop(&self.stop);
    }
}

fn signal_watchdog_stop(stop: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = stop;
    let mut stopped = lock.lock().unwrap_or_else(|error| error.into_inner());
    *stopped = true;
    cvar.notify_all();
}

fn is_watchdog_stopped(stop: &(Mutex<bool>, Condvar)) -> bool {
    let (lock, _) = stop;
    *lock.lock().unwrap_or_else(|error| error.into_inner())
}

fn wait_watchdog_interval_or_stop(stop: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let (lock, cvar) = stop;
    let guard = lock.lock().unwrap_or_else(|error| error.into_inner());
    let (guard, _) = cvar
        .wait_timeout_while(guard, duration, |stopped| !*stopped)
        .unwrap_or_else(|error| error.into_inner());
    !*guard
}

fn spawn_mcp_watchdog(config: McpWatchdogConfig) -> McpWatchdogHandle {
    spawn_mcp_watchdog_with_handler(config, |diagnostic| {
        if diagnostic.exit_armed {
            std::process::exit(i32::from(HOST_EXIT_CRASH_LOOP));
        }
    })
}

fn spawn_mcp_watchdog_with_handler<F>(config: McpWatchdogConfig, on_trigger: F) -> McpWatchdogHandle
where
    F: FnMut(McpWatchdogDiagnostic) + Send + 'static,
{
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let stop_for_thread = Arc::clone(&stop);
    #[cfg(test)]
    let lock_token = crate::test_env::lock_token_if_owned();
    let thread = std::thread::Builder::new()
        .name("herdr-mcp-watchdog".to_owned())
        .spawn(move || {
            #[cfg(test)]
            let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
            run_mcp_watchdog_loop(config, stop_for_thread, on_trigger);
        });
    match thread {
        Ok(handle) => McpWatchdogHandle {
            stop,
            thread: Some(handle),
        },
        Err(error) => {
            eprintln!("[herdr-host-watchdog] warn failed to spawn watchdog OS thread: {error}");
            McpWatchdogHandle { stop, thread: None }
        }
    }
}

fn run_mcp_watchdog_loop<F>(
    config: McpWatchdogConfig,
    stop: Arc<(Mutex<bool>, Condvar)>,
    mut on_trigger: F,
) where
    F: FnMut(McpWatchdogDiagnostic),
{
    if !wait_watchdog_interval_or_stop(&stop, config.interval) {
        return;
    }

    let mut seq = 0_u64;
    let mut failure_streak = 0_u32;
    let mut window_start_successes = 0_u64;
    let mut unsupervised_alerted = false;

    loop {
        if is_watchdog_stopped(&stop) {
            return;
        }
        seq = seq.saturating_add(1);
        let pre_probe_successes = config.mcp_success_count.load(Ordering::Acquire);
        match probe_local_mcp_ping(
            config.bound_address,
            &config.bearer_token,
            config.probe_timeout,
            seq,
        ) {
            Ok(()) => {
                failure_streak = 0;
                unsupervised_alerted = false;
            }
            Err(error) => {
                if is_watchdog_stopped(&stop) {
                    return;
                }
                let post_probe_successes = config.mcp_success_count.load(Ordering::Acquire);
                if failure_streak == 0 {
                    window_start_successes = pre_probe_successes;
                }
                if post_probe_successes > window_start_successes {
                    failure_streak = 0;
                    unsupervised_alerted = false;
                } else {
                    failure_streak = failure_streak.saturating_add(1);
                    if failure_streak >= config.failure_threshold {
                        let current_successes = config.mcp_success_count.load(Ordering::Acquire);
                        if is_watchdog_stopped(&stop) || current_successes > window_start_successes
                        {
                            failure_streak = 0;
                            unsupervised_alerted = false;
                        } else if config.exit_on_trigger || !unsupervised_alerted {
                            let triggered_at_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
                                .unwrap_or(0);
                            let diagnostic = McpWatchdogDiagnostic {
                                kind: "herdr_mcp_watchdog_exit".to_owned(),
                                exit_code: if config.exit_on_trigger {
                                    HOST_EXIT_CRASH_LOOP
                                } else {
                                    0
                                },
                                exit_armed: config.exit_on_trigger,
                                pid: std::process::id(),
                                bound_address: config.bound_address.to_string(),
                                consecutive_failures: failure_streak,
                                interval_ms: config.interval.as_millis().min(u64::MAX as u128)
                                    as u64,
                                probe_timeout_ms: config
                                    .probe_timeout
                                    .as_millis()
                                    .min(u64::MAX as u128)
                                    as u64,
                                last_error: error,
                                mcp_success_count_at_window_start: window_start_successes,
                                mcp_success_count_at_exit: current_successes,
                                triggered_at_ms,
                            };
                            write_watchdog_diagnostic_marker(&config.marker_path, &diagnostic);
                            if config.exit_on_trigger {
                                eprintln!(
                                    "[herdr-host-watchdog] error /mcp unresponsive for {} consecutive probes (last_error={}); exiting with code {} for service manager restart",
                                    diagnostic.consecutive_failures,
                                    diagnostic.last_error,
                                    HOST_EXIT_CRASH_LOOP
                                );
                                on_trigger(diagnostic);
                                return;
                            }
                            unsupervised_alerted = true;
                            eprintln!(
                                "[herdr-host-watchdog] error /mcp unresponsive for {} consecutive probes (last_error={}); host is unsupervised so keeping process alive and writing diagnostic marker {}",
                                diagnostic.consecutive_failures,
                                diagnostic.last_error,
                                config.marker_path.display()
                            );
                            on_trigger(diagnostic);
                        }
                    }
                }
            }
        }
        if !wait_watchdog_interval_or_stop(&stop, config.interval) {
            return;
        }
    }
}

fn write_watchdog_diagnostic_marker(marker_path: &Path, diagnostic: &McpWatchdogDiagnostic) {
    if let Some(parent) = marker_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(bytes) = serde_json::to_vec_pretty(diagnostic) else {
        return;
    };
    let tmp_path = marker_path.with_extension("json.tmp");
    if std::fs::write(&tmp_path, &bytes).is_ok() {
        if std::fs::rename(&tmp_path, marker_path).is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
    let _ = std::fs::write(marker_path, &bytes);
}

fn remaining_probe_budget(deadline: Instant) -> Result<Duration, String> {
    let now = Instant::now();
    if now >= deadline {
        return Err("probe_timeout".to_owned());
    }
    Ok(deadline.saturating_duration_since(now))
}

fn parse_content_length(headers_raw: &str) -> Option<usize> {
    for line in headers_raw.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

fn is_chunked_encoding(headers_raw: &str) -> bool {
    headers_raw.split("\r\n").skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    })
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0_usize;
    loop {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("incomplete_chunk_header".to_owned());
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_crlf])
            .map_err(|_| "non_utf8_chunk_size".to_owned())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len =
            usize::from_str_radix(size_hex, 16).map_err(|_| "invalid_chunk_size".to_owned())?;
        pos += rel_crlf + 2;
        if chunk_len == 0 {
            return Ok(out);
        }
        if pos + chunk_len + 2 > raw.len() {
            return Err("truncated_chunk_payload".to_owned());
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len + 2;
    }
}

fn probe_local_mcp_ping(
    addr: SocketAddr,
    bearer_token: &str,
    timeout: Duration,
    seq: u64,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| format!("connect_failed: {error}"))?;
    let expected_id = format!("watchdog-{seq}");
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": expected_id,
        "method": "ping",
        "params": {}
    }))
    .map_err(|error| format!("serialize_failed: {error}"))?;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer_token}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );

    stream
        .set_write_timeout(Some(remaining_probe_budget(deadline)?))
        .map_err(|error| format!("set_write_timeout_failed: {error}"))?;
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write_failed: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("flush_failed: {error}"))?;

    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut expected_total: Option<usize> = None;
    loop {
        let budget = remaining_probe_budget(deadline)?;
        stream
            .set_read_timeout(Some(budget))
            .map_err(|error| format!("set_read_timeout_failed: {error}"))?;
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                if raw.len() + read > MAX_WATCHDOG_RESPONSE_BYTES {
                    return Err("response_too_large".to_owned());
                }
                raw.extend_from_slice(&buf[..read]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers_raw = std::str::from_utf8(&raw[..pos])
                        .map_err(|_| "non_utf8_headers".to_owned())?;
                    if let Some(len) = parse_content_length(headers_raw) {
                        expected_total = Some(end.saturating_add(len));
                    }
                }
                if let Some(total) = expected_total
                    && raw.len() >= total
                {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err("probe_timeout".to_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("read_failed: {error}")),
        }
    }

    let Some(body_start) = header_end else {
        return Err("missing_http_headers".to_owned());
    };
    let headers_raw =
        std::str::from_utf8(&raw[..body_start - 4]).map_err(|_| "non_utf8_headers".to_owned())?;
    let status_line = headers_raw.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed_status_line: {status_line}"))?;
    if status_code != 200 {
        return Err(format!("http_{status_code}"));
    }

    let body_slice = &raw[body_start..];
    let decoded_body = if is_chunked_encoding(headers_raw) {
        decode_chunked_body(body_slice)?
    } else {
        body_slice.to_vec()
    };
    let payload: Value =
        serde_json::from_slice(&decoded_body).map_err(|error| format!("invalid_json: {error}"))?;
    if payload.get("id").and_then(Value::as_str) != Some(expected_id.as_str()) {
        return Err("rpc_id_mismatch".to_owned());
    }
    if payload.get("error").is_some() || payload.get("result").is_none() {
        return Err("rpc_error_or_missing_result".to_owned());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::{Command, HostCommand, LinkCommand, parse};
    #[cfg(target_os = "macos")]
    use crate::exec_sessions::ExecRegistry;
    #[cfg(target_os = "macos")]
    use crate::herdr::HerdrClient;
    use crate::instance::InstanceId;
    use crate::single_host::{
        HostOwnerMode, LiveSingleHostHealth, SingleHostLiveProbes, SubsystemOwner,
        TccAuthorizationState, collect_inventory_in,
    };
    #[cfg(target_os = "macos")]
    use crate::state_store::StateStore;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    #[cfg(target_os = "macos")]
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn single_host_main_path_cli_in_process_tcc_and_doctor_projection() {
        let _env_guard = crate::test_env::lock();

        // 1. CLI parsing for explicit `host run`, while `candidate` and `link run` stay intact.
        assert_eq!(
            parse(
                ["host", "run", "--port", "19873"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .unwrap()
            .command,
            Command::Host(HostCommand::Run { port: 19873 })
        );
        assert_eq!(
            parse(
                ["candidate", "--port", "19874"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .unwrap()
            .command,
            Command::Candidate { port: Some(19874) }
        );
        assert_eq!(
            parse(["link", "run"].into_iter().map(str::to_owned))
                .unwrap()
                .command,
            Command::Link(LinkCommand::Run)
        );

        // 2. Lazy Link detection: absent without Edge config, active when configured.
        let empty_cfg = Config::missing_file_default_for_instance(&InstanceId::default_instance());
        assert!(!crate::link::run::host_edge_config_present(
            &empty_cfg,
            &HashMap::new()
        ));
        let mut with_edge_env = HashMap::new();
        with_edge_env.insert(
            "HERDR_EDGE_URL".to_owned(),
            "ws://127.0.0.1:19999/ws".to_owned(),
        );
        assert!(crate::link::run::host_edge_config_present(
            &empty_cfg,
            &with_edge_env
        ));

        // 3. In-process read-only TCC dispatch reads a temp dir file without spawning
        //    a broker binary, and protected-root exec stays refused.
        let root = unique_temp_dir("herdr-p11-main");
        let project = root.join("proj");
        fs::create_dir_all(&project).unwrap();
        let sample = project.join("hello.txt");
        fs::write(&sample, "hello single-host\n").unwrap();
        let canonical_project = fs::canonicalize(&project).unwrap();
        let canonical_sample = canonical_project.join("hello.txt");
        let snapshot = json!({
            "workspaces": [{"id": "w1", "name": "main", "cwd": canonical_project.to_string_lossy()}],
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": canonical_project.to_string_lossy()}],
            "agents": []
        });

        let _tcc_guard = InProcessTccGuard::activate();
        let routed = tcc_broker::route_fs_git(
            "fs_read",
            &snapshot,
            &json!({"path": canonical_sample.to_string_lossy()}),
        )
        .expect("single-host must route fs_read in-process")
        .expect("in-process fs_read should succeed");
        assert_eq!(routed["ok"], true, "unexpected fs_read response: {routed}");
        assert!(
            routed["content"]
                .as_str()
                .unwrap_or_default()
                .contains("hello single-host")
        );

        #[cfg(target_os = "macos")]
        {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("home"));
            let protected_root = home.join("Documents").join("p11-protected-check");
            let client = HerdrClient::new(root.join("unused.sock"));
            let registry = ExecRegistry::new(root.join("exec")).unwrap();
            let store = Arc::new(Mutex::new(
                StateStore::open_in_dir(&root, "state-p11").unwrap(),
            ));
            let exec_refusal = crate::utility_exec::run_durable(
                &client,
                &snapshot,
                &registry,
                &store,
                &json!({
                    "workspace": "w1",
                    "project_root": protected_root.to_string_lossy(),
                    "command": "pwd"
                }),
            );
            assert_eq!(exec_refusal["ok"], false);
            assert_eq!(
                exec_refusal["code"],
                "protected_root_authorization_required"
            );
            assert_eq!(exec_refusal["delivery_state"], "not_delivered");

            let start_refusal = crate::exec_tools::start(
                &client,
                &snapshot,
                &registry,
                &json!({
                    "root": protected_root.to_string_lossy(),
                    "command": "pwd"
                }),
            );
            assert_eq!(start_refusal["ok"], false);
            assert_eq!(
                start_refusal["code"],
                "protected_root_authorization_required"
            );
            assert_eq!(start_refusal["delivery_state"], "not_delivered");
        }

        // 4. Health -> doctor single_host section reports all four subsystems from one PID.
        let mut status = HostRuntimeStatus::new(42424);
        status.mcp.state = SubsystemHealthState::Ready;
        status.mcp.running = true;
        status.mcp.bound_port = Some(19873);
        status.mcp.reason = None;
        status.link.configured = true;
        status.link.state = SubsystemHealthState::Ready;
        status.link.running = true;
        status.link.transport_state = Some("online".to_owned());
        status.link.reason = None;
        status.supervisor.state = SubsystemHealthState::Ready;
        status.supervisor.running = true;
        status.supervisor.health_state = Some("healthy".to_owned());
        status.supervisor.reconciles = 2;
        status.supervisor.reason = None;

        let health_value = status.health_json();
        assert_eq!(
            health_value["schema_version"],
            json!(HOST_HEALTH_SCHEMA_VERSION)
        );
        assert_eq!(health_value["mode"], json!("single_host_candidate"));
        let live: LiveSingleHostHealth = serde_json::from_value(health_value).unwrap();
        let home_dir = root.join("iso-home");
        let cfg_dir = root.join("iso-cfg");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();
        let probes = SingleHostLiveProbes {
            live_single_host: Some(&live),
            ..SingleHostLiveProbes::default()
        };
        let state = collect_inventory_in(
            &home_dir,
            &cfg_dir,
            &InstanceId::parse("p11test").unwrap(),
            Some(&empty_cfg),
            &probes,
        );
        assert_eq!(state.host_pid, Some(42424));
        assert_eq!(state.owner.mode, HostOwnerMode::SingleHost);
        assert_eq!(state.subsystems.mcp.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.mcp.state, SubsystemHealthState::Ready);
        assert_eq!(state.subsystems.link.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.link.state, SubsystemHealthState::Ready);
        assert_eq!(
            state.subsystems.supervisor.owner,
            SubsystemOwner::SingleHost
        );
        assert_eq!(
            state.subsystems.supervisor.state,
            SubsystemHealthState::Ready
        );
        assert_eq!(state.subsystems.tcc.owner, SubsystemOwner::SingleHost);
        assert_eq!(state.subsystems.tcc.running, Some(true));
        // Fail-closed: unprobed TCC never reports Granted/Ready.
        assert_eq!(
            state.tcc.authorization_state,
            if cfg!(target_os = "macos") {
                TccAuthorizationState::Unknown
            } else {
                TccAuthorizationState::NotApplicable
            }
        );
        assert_eq!(state.subsystems.tcc.state, SubsystemHealthState::Unknown);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_health_mode_is_production_only_for_the_managed_single_host_layout() {
        // An isolated `host run` (no managed plist marker) stays a candidate.
        assert_eq!(host_health_mode(None), "single_host_candidate");
        assert_eq!(
            host_health_mode(Some(
                crate::service_manager::ServiceLayout::SplitCandidateV1
            )),
            "single_host_candidate"
        );
        // Only the managed single-host service is the production contract.
        assert_eq!(
            host_health_mode(Some(crate::service_manager::ServiceLayout::SingleHostV1)),
            "single_host"
        );
        assert_eq!(
            host_health_mode(Some(crate::service_manager::ServiceLayout::SingleHostAppV1)),
            "single_host"
        );
    }

    #[test]
    fn single_host_failure_path_task_budget_and_readonly_tcc_refusal() {
        let _env_guard = crate::test_env::lock();

        // 1. CLI rejects invalid host subcommand; `--port 0` is valid and asks
        // the OS for a free port, which the host reports on stdout.
        assert!(parse(["host", "stop"].into_iter().map(str::to_owned)).is_err());
        assert_eq!(
            parse(
                ["host", "run", "--port", "0"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .unwrap()
            .command,
            Command::Host(HostCommand::Run { port: 0 })
        );

        // 2. In-process TCC refuses mutating ops, unknown ops, and oversized payloads.
        let _tcc_guard = InProcessTccGuard::activate();
        for forbidden in ["fs_write", "fs_edit", "fs_patch", "exec"] {
            let err = tcc_broker::dispatch_in_process_readonly(forbidden, &json!({}), &json!({}))
                .unwrap_err();
            assert!(
                matches!(err, tcc_broker::BrokerError::NotStarted(_)),
                "forbidden op {forbidden} must fail before execution: {err}"
            );
        }
        let oversized = "x".repeat(tcc_broker::MAX_REQUEST_BYTES + 128);
        let err = tcc_broker::dispatch_in_process_readonly(
            "fs_read",
            &json!({}),
            &json!({"path": oversized}),
        )
        .unwrap_err();
        assert!(matches!(err, tcc_broker::BrokerError::NotStarted(_)));

        // 3. Supervised Link task with transient failures obeys bounded restart budget
        //    and exits cleanly on budget exhaustion without crashing the runtime.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let budget = RestartBudget::new(
                2,
                Duration::from_secs(60),
                Duration::from_millis(5),
                Duration::from_millis(10),
            );
            let (_stop_tx, stop_rx) = watch::channel(false);
            let mut attempts = 0_u32;
            let mut events = Vec::new();
            run_supervised_task(
                "link",
                budget,
                stop_rx,
                |_| {
                    attempts += 1;
                    async {
                        TaskAttemptOutcome::Transient {
                            reason: "simulated_link_drop".to_owned(),
                        }
                    }
                },
                |event| events.push(event),
            )
            .await;
            assert_eq!(attempts, 3, "initial attempt + 2 bounded restarts");
            assert!(matches!(
                events.last(),
                Some(SupervisionEvent::BudgetExhausted { restarts: 2, .. })
            ));

            // Terminal exit (e.g., auth/contract rejection) does not retry.
            let (_stop_tx2, stop_rx2) = watch::channel(false);
            let mut terminal_attempts = 0_u32;
            let mut terminal_events = Vec::new();
            run_supervised_task(
                "link",
                RestartBudget::new(
                    2,
                    Duration::from_secs(60),
                    Duration::from_millis(5),
                    Duration::from_millis(10),
                ),
                stop_rx2,
                |_| {
                    terminal_attempts += 1;
                    async {
                        TaskAttemptOutcome::Terminal {
                            reason: "link_exit_auth_rejected".to_owned(),
                        }
                    }
                },
                |event| terminal_events.push(event),
            )
            .await;
            assert_eq!(terminal_attempts, 1);
            assert_eq!(
                terminal_events,
                vec![SupervisionEvent::Terminal {
                    reason: "link_exit_auth_rejected".to_owned(),
                }]
            );
        });
    }

    struct ScopedEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ScopedEnv {
        fn apply(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(vars.len());
            for &(key, value) in vars {
                saved.push((key, std::env::var_os(key)));
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
            Self { saved }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (key, prev) in self.saved.drain(..).rev() {
                unsafe {
                    match prev {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    fn clear_proxy_env() -> ScopedEnv {
        ScopedEnv::apply(&[
            ("HERDR_LINK_PROXY", None),
            ("HTTP_PROXY", None),
            ("http_proxy", None),
            ("HTTPS_PROXY", None),
            ("https_proxy", None),
            ("ALL_PROXY", None),
            ("all_proxy", None),
            ("NO_PROXY", None),
            ("no_proxy", None),
        ])
    }

    async fn loopback_http_json(
        port: u16,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&str>,
    ) -> (u16, Value) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect to single-host loopback HTTP");
        let payload = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(token) = bearer {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(payload);
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, body_raw) = text
            .split_once("\r\n\r\n")
            .expect("HTTP response must include header/body separator");
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("valid HTTP status code");
        let parsed = serde_json::from_str::<Value>(body_raw.trim()).unwrap_or(Value::Null);
        (status, parsed)
    }

    fn setup_isolated_host_env(
        root: &Path,
        instance: &str,
        device_id: &str,
        runtime_token: &str,
    ) -> (PathBuf, ScopedEnv) {
        let home = root.join("home");
        let cfg = root.join("config");
        let state = root.join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(
            cfg.join("config.json"),
            serde_json::to_string_pretty(&json!({
                "runtime": { "port": 19901, "backend": "tui" },
                "edge": { "device_id": device_id },
            }))
            .unwrap(),
        )
        .unwrap();
        let fake_sock = root.join("herdr-unused.sock");
        let home_s = home.to_string_lossy().into_owned();
        let cfg_s = cfg.to_string_lossy().into_owned();
        let state_s = state.to_string_lossy().into_owned();
        let sock_s = fake_sock.to_string_lossy().into_owned();
        let env = ScopedEnv::apply(&[
            ("HOME", Some(&home_s)),
            ("HERDR_MCP_INSTANCE", Some(instance)),
            ("HERDR_MCP_CONFIG_DIR", Some(&cfg_s)),
            ("HERDR_MCP_STATE_DIR", Some(&state_s)),
            ("HERDR_SOCKET_PATH", Some(&sock_s)),
            ("HERDR_MCP_TOKEN", Some(runtime_token)),
            ("HERDR_EDGE_URL", Some("ws://127.0.0.1:19999/ws")),
            ("HERDR_WORKSTATION_ID", Some(device_id)),
            ("HERDR_LINK_TOKEN", Some("p12-test-link-token")),
            ("HERDR_LINK_ROUTE", None),
            (crate::service_manager::SERVICE_LAYOUT_ENV_KEY, None),
            ("HERDR_LINK_KEYCHAIN_SERVICE", None),
            ("HERDR_LINK_PROXY", None),
            ("HTTP_PROXY", None),
            ("http_proxy", None),
            ("HTTPS_PROXY", None),
            ("https_proxy", None),
            ("ALL_PROXY", None),
            ("all_proxy", None),
            ("NO_PROXY", None),
            ("no_proxy", None),
            ("HERDR_PUBLIC_ORIGIN", None),
            ("HERDR_LINK_UPSTREAM_ORIGIN", None),
            ("HERDR_RUNTIME_GENERATION", None),
            ("HERDR_CONTRACT_HASH", None),
            ("HERDR_CONTRACT_EPOCH", None),
            ("HERDR_RUNTIME_CONTROL_DIR", None),
            ("HERDR_RUNTIME_CONTROL_PATH", None),
            ("HERDR_RUNTIME_STATUS_PATH", None),
            ("HERDR_RUNTIME_ENDPOINT", None),
            ("HERDR_BIN", None),
            ("HERDR_EXTENSION_IPC_SOCKET", None),
            ("HERDR_MCP_RUNTIME_BACKEND", Some("tui")),
        ]);
        (cfg, env)
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows mandatory File::try_lock blocks reading holder JSON from locked owner lock file (follow-up: unlock-safe metadata read on Windows)"
    )]
    fn single_host_link_panic_keeps_mcp_serving_and_restarts_link_with_bounded_backoff() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-p12-link-panic");
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let runtime_token = "p12-runtime-token-main";
        let (cfg_dir, _scoped_env) =
            setup_isolated_host_env(&root, "p12panic", device_id, runtime_token);

        let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
        rt_builder.worker_threads(2).enable_all();
        crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
        let rt = rt_builder.build().unwrap();

        rt.block_on(async {
            let (bound_port_tx, bound_port_rx) = tokio::sync::oneshot::channel();
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let (panicked_tx, panicked_rx) = tokio::sync::oneshot::channel::<()>();
            let panicked_tx = Arc::new(std::sync::Mutex::new(Some(panicked_tx)));
            let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let attempts_for_factory = attempts.clone();

            let factory: LinkAttemptFactory = Box::new(move |mut stop_rx, _status, on_state| {
                let attempt =
                    attempts_for_factory.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let panicked_tx = panicked_tx.clone();
                Box::pin(async move {
                    if attempt == 1 {
                        if let Some(tx) = panicked_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        panic!("simulated link task panic");
                    }
                    on_state(link_telemetry::STATE_ONLINE);
                    wait_until_stopped(&mut stop_rx).await;
                    Ok(LinkExitKind::Stopped)
                })
            });

            let hooks = HostTestHooks {
                bound_port_tx: Some(bound_port_tx),
                status_tx: None,
                link_budget: Some(RestartBudget::new(
                    3,
                    Duration::from_secs(60),
                    Duration::from_millis(80),
                    Duration::from_millis(160),
                )),
                link_attempt_factory: Some(factory),
                handover_probe: None,
                #[cfg(target_os = "macos")]
                precommit_action: None,
            };

            let host_handle = tokio::spawn(run_host_async_inner(
                0,
                crate::test_env::tui_backend_selection(),
                async move {
                    let _ = shutdown_rx.await;
                },
                Some(hooks),
            ));

            let port = bound_port_rx.await.expect("host must bind ephemeral port");
            panicked_rx.await.expect("attempt 1 must execute and panic");

            // MCP must keep serving on the SAME PID immediately after Link panics.
            let (health_status, health_during_panic) =
                loopback_http_json(port, "GET", "/health", None, None).await;
            assert_eq!(health_status, 200);
            assert_eq!(
                health_during_panic["single_host"]["pid"],
                json!(std::process::id())
            );
            assert_eq!(
                health_during_panic["single_host"]["subsystems"]["mcp"]["state"],
                json!("ready")
            );
            assert_eq!(
                health_during_panic["single_host"]["supervision"]["crash_loop"],
                json!(false)
            );

            let init_body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "p12-panic-test", "version": "1.0" }
                }
            })
            .to_string();
            let (mcp_status, mcp_body) =
                loopback_http_json(port, "POST", "/mcp", Some(runtime_token), Some(&init_body))
                    .await;
            assert_eq!(mcp_status, 200, "MCP must still serve during Link panic");
            assert!(mcp_body.get("result").is_some());

            // Wait for Link to restart with bounded backoff and reach Ready.
            let deadline = Instant::now() + Duration::from_secs(5);
            let recovered_health = loop {
                let (st, body) = loopback_http_json(port, "GET", "/health", None, None).await;
                if st == 200
                    && body["single_host"]["subsystems"]["link"]["state"] == json!("ready")
                    && body["single_host"]["subsystems"]["link"]["restarts"] == json!(1)
                {
                    break body;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for Link recovery; last health={body}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            assert_eq!(
                recovered_health["single_host"]["pid"],
                json!(std::process::id())
            );
            assert_eq!(
                recovered_health["single_host"]["subsystems"]["link"]["transport_state"],
                json!("online")
            );
            assert_eq!(
                recovered_health["single_host"]["subsystems"]["link"]["budget_exhausted"],
                json!(false)
            );

            // While Link is active, a second contender cannot acquire LinkOwnerLock (no duplicate Link).
            let contended =
                LinkOwnerLock::try_acquire(&cfg_dir, "single_host", device_id, Some(port + 1))
                    .expect("lock probe must not error");
            match contended {
                LinkOwnerLockStatus::HeldBy(Some(holder)) => {
                    assert_eq!(holder.pid, std::process::id());
                    assert_eq!(holder.owner, "single_host");
                }
                other => panic!("expected LinkOwnerLock HeldBy current host, got {other:?}"),
            }

            let _ = shutdown_tx.send(());
            let exit = host_handle.await.unwrap().expect("clean host shutdown");
            assert_eq!(exit, ExitCode::SUCCESS);
            assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

            // After shutdown, LinkOwnerLock is released for the next host.
            let after_stop =
                LinkOwnerLock::try_acquire(&cfg_dir, "single_host", device_id, Some(port))
                    .expect("lock after shutdown must succeed");
            assert!(
                matches!(after_stop, LinkOwnerLockStatus::Acquired(_)),
                "expected lock to be released on host shutdown"
            );
        });

        let _ = fs::remove_dir_all(&root);
    }

    /// Server-side session counters of the loopback fake Edge below.
    pub(crate) struct FakeEdgeSessions {
        pub(crate) live: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) max_live: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) sessions: Arc<std::sync::atomic::AtomicU32>,
    }

    /// Real loopback Edge used by the handover/revocation tests: it answers
    /// `/health` with this build's contract and counts server-side WebSocket
    /// sessions, so a test can prove how many Edge connections really existed.
    pub(crate) async fn spawn_counted_fake_edge() -> (
        std::net::SocketAddr,
        FakeEdgeSessions,
        tokio::task::JoinHandle<()>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge_addr = listener.local_addr().unwrap();
        let live = Arc::new(AtomicUsize::new(0));
        let max_live = Arc::new(AtomicUsize::new(0));
        let sessions = Arc::new(AtomicU32::new(0));
        let health_body = format!(
            "{{\"currentRuntimeContractEpoch\":{},\"currentRuntimeContractHash\":\"{}\"}}",
            crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
            crate::link::daemon::PUBLIC_CONTRACT_HASH
        );
        let server = {
            let live = Arc::clone(&live);
            let max_live = Arc::clone(&max_live);
            let sessions = Arc::clone(&sessions);
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let health_body = health_body.clone();
                    let live = Arc::clone(&live);
                    let max_live = Arc::clone(&max_live);
                    let sessions = Arc::clone(&sessions);
                    tokio::spawn(async move {
                        // Peek (never consume) the request head so the WS
                        // handshake bytes stay intact for tungstenite.
                        let mut buf = [0u8; 512];
                        loop {
                            let Ok(available) = stream.peek(&mut buf).await else {
                                return;
                            };
                            if available == 0 {
                                return;
                            }
                            if buf[..available]
                                .windows(4)
                                .any(|window| window == b"\r\n\r\n")
                            {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        if buf.starts_with(b"GET /health ") {
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                health_body.len(),
                                health_body
                            );
                            use tokio::io::AsyncWriteExt;
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        #[allow(clippy::result_large_err)]
                        let callback = |_req: &Request, response: Response| {
                            let (parts, body) = response.into_parts();
                            let mut response = Response::from_parts(parts, body);
                            response.headers_mut().insert(
                                SEC_WEBSOCKET_PROTOCOL,
                                HeaderValue::from_static(
                                    crate::link::socket_driver::LINK_SUBPROTOCOL,
                                ),
                            );
                            Ok(response)
                        };
                        let Ok(mut ws) =
                            tokio_tungstenite::accept_hdr_async(stream, callback).await
                        else {
                            return;
                        };
                        sessions.fetch_add(1, Ordering::SeqCst);
                        let current = live.fetch_add(1, Ordering::SeqCst) + 1;
                        max_live.fetch_max(current, Ordering::SeqCst);
                        while let Some(Ok(frame)) = ws.next().await {
                            match frame {
                                Message::Close(_) => break,
                                Message::Text(text) => {
                                    if let Ok(hello) = serde_json::from_str::<Value>(&text)
                                        && hello["kind"] == "hello"
                                        && let Some(device_id) = hello["workstation_id"].as_str()
                                    {
                                        let ack = json!({"protocol_version": 1, "kind": "hello_ack", "workstation_id": device_id, "ok": true});
                                        if ws
                                            .send(Message::Text(ack.to_string().into()))
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        // Decrement before this task drops the socket: a
                        // successor can only complete its dial after that FIN,
                        // which keeps the measured overlap deterministic.
                        live.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            })
        };
        (
            edge_addr,
            FakeEdgeSessions {
                live,
                max_live,
                sessions,
            },
            server,
        )
    }

    async fn connect_ws(
        addr: std::net::SocketAddr,
        device_id: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

        let mut request = format!("ws://{addr}/ws/{device_id}")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(crate::link::socket_driver::LINK_SUBPROTOCOL),
        );
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (ws, _) = tokio_tungstenite::client_async(request, tcp)
            .await
            .expect("fake Edge WS handshake");
        ws
    }

    async fn close_and_drain(mut ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) {
        use futures_util::StreamExt;

        let _ = ws.close(None).await;
        while ws.next().await.is_some() {}
    }

    const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    /// Deadline-bounded poll for an observable transition (a dial, an Edge
    /// session). Handover/revocation tests never assert on a fixed sleep, so a
    /// slow machine only fails through this shared timeout.
    async fn wait_until(timeout: Duration, message: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "{message}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn host_link_config(lock_dir: &Path, device_id: &str) -> crate::link::daemon::LinkDaemonConfig {
        crate::link::daemon::LinkDaemonConfig {
            edge_url: "ws://127.0.0.1:9/ws".to_owned(),
            workstation_id: device_id.to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "p14c-link-token",
            ),
            runtime_token: "p14c-runtime-token".to_owned(),
            runtime_endpoint: "http://127.0.0.1:9/mcp".to_owned(),
            runtime_generation: "local-mcp-active".to_owned(),
            runtime_version: None,
            contract_epoch: crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
            contract_hash: crate::link::daemon::PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: lock_dir.join("runtime-control.json"),
            runtime_status_path: lock_dir.join("runtime-status.json"),
            runtime_control_poll_ms: 100,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        }
    }

    fn start_link_task(
        lock_dir: &Path,
        device_id: &str,
        probe: LegacyLinkHandoverProbe,
        factory: LinkAttemptFactory,
        stop_rx: watch::Receiver<bool>,
    ) -> (tokio::task::JoinHandle<()>, Arc<RwLock<HostRuntimeStatus>>) {
        let status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
        let (escalation_tx, _escalation_rx) = watch::channel(None);
        let handle = tokio::spawn(supervise_link_task(
            host_link_config(lock_dir, device_id),
            40_001,
            lock_dir.to_path_buf(),
            crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
            Arc::new(probe),
            RestartBudget::new(
                3,
                Duration::from_secs(60),
                Duration::from_millis(20),
                Duration::from_millis(40),
            ),
            Arc::clone(&status),
            stop_rx,
            escalation_tx,
            Some(factory),
        ));
        (handle, status)
    }

    /// P1-4C: a split→single migration and a lock-aware host→host handoff must
    /// never produce two live Edge connections for one device. The fake Edge is a
    /// real WebSocket server that counts server-side live sessions; the legacy
    /// owner is a real non-lock-aware client that stays connected until the
    /// migration stops it.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows mandatory File::try_lock blocks reading holder JSON from locked owner lock file (follow-up: unlock-safe metadata read on Windows)"
    )]
    fn single_host_link_handover_blocks_legacy_owner_and_keeps_one_edge_connection() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let root = unique_temp_dir("herdr-p14c-handover");
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let lock_dir = root.join("config");
        fs::create_dir_all(&lock_dir).unwrap();

        // Migration evidence is launchd's live answer: unknown and reported-live
        // both block admission, and only a stopped job clears it.
        let legacy_loaded = Arc::new(AtomicBool::new(true));
        let launchd_unknown = Arc::new(AtomicBool::new(false));
        // The migration's captured-PID exit proof is a fixed input here; the
        // missing/unexited classification is covered by the handover unit test.
        let make_probe = || {
            let loaded = Arc::clone(&legacy_loaded);
            let unknown = Arc::clone(&launchd_unknown);
            LegacyLinkHandoverProbe::with_launchd_probe(
                move |label| {
                    if unknown.load(Ordering::SeqCst) {
                        return None;
                    }
                    if label == crate::link::ownership::LINK_PROD_LABEL {
                        Some(loaded.load(Ordering::SeqCst))
                    } else {
                        Some(false)
                    }
                },
                Some(crate::link::handover::SplitLinkStopProof {
                    captured_pid: Some(std::process::id()),
                    pid_exited: true,
                }),
            )
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let (edge_addr, edge, edge_server) = spawn_counted_fake_edge().await;
            let FakeEdgeSessions {
                live,
                max_live,
                sessions,
            } = edge;

            // A non-lock-aware legacy split Link owner is already connected.
            let legacy_ws = connect_ws(edge_addr, device_id).await;
            wait_until(WAIT_TIMEOUT, "legacy Edge session must connect", || {
                live.load(Ordering::SeqCst) > 0
            })
            .await;

            let host_dials = Arc::new(AtomicU32::new(0));
            let make_factory = || {
                let dials = Arc::clone(&host_dials);
                let factory: LinkAttemptFactory =
                    Box::new(move |mut stop_rx, _status, on_state| {
                        let dials = Arc::clone(&dials);
                        Box::pin(async move {
                            dials.fetch_add(1, Ordering::SeqCst);
                            let ws = connect_ws(edge_addr, device_id).await;
                            on_state(link_telemetry::STATE_ONLINE);
                            wait_until_stopped(&mut stop_rx).await;
                            close_and_drain(ws).await;
                            Ok(LinkExitKind::Stopped)
                        })
                    });
                factory
            };

            let link_reason = |status: &Arc<RwLock<HostRuntimeStatus>>| {
                status.read().unwrap().link.reason.clone()
            };

            let (stop_a, stop_a_rx) = watch::channel(false);
            let (task_a, status_a) = start_link_task(
                &lock_dir,
                device_id,
                make_probe(),
                make_factory(),
                stop_a_rx,
            );

            // Phase 1: launchd proves the old job loaded (its plist may already be
            // gone); the live job itself blocks admission.
            let deadline = Instant::now() + Duration::from_secs(5);
            while link_reason(&status_a).as_deref()
                != Some("stale_external_link_owner:dev.herdr-mcp.link-prod:launchd_loaded")
            {
                assert!(
                    Instant::now() < deadline,
                    "host Link must report the live split owner; last reason={:?}",
                    link_reason(&status_a)
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Phase 3: unknown launchd state can never be promoted to absence.
            launchd_unknown.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !link_reason(&status_a)
                .as_deref()
                .is_some_and(|reason| reason.contains("launchd_state_unknown"))
            {
                assert!(
                    Instant::now() < deadline,
                    "host Link must report unknown launchd state; last reason={:?}",
                    link_reason(&status_a)
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                host_dials.load(Ordering::SeqCst),
                0,
                "host Link must not dial while split ownership is unproven"
            );

            // Phase 4: migration stopped the old Link (client gone, launchd says
            // unloaded) and proved the captured PID exited. Only now may it dial.
            launchd_unknown.store(false, Ordering::SeqCst);
            close_and_drain(legacy_ws).await;
            legacy_loaded.store(false, Ordering::SeqCst);
            wait_until(
                WAIT_TIMEOUT,
                "host Link must dial once the split owner is proven stopped",
                || host_dials.load(Ordering::SeqCst) > 0,
            )
            .await;
            wait_until(
                WAIT_TIMEOUT,
                "host Link must hold the single Edge session",
                || live.load(Ordering::SeqCst) > 0,
            )
            .await;
            assert!(
                matches!(
                    LinkOwnerLock::try_acquire(&lock_dir, "single_host", device_id, Some(1))
                        .expect("lock probe must not error"),
                    LinkOwnerLockStatus::HeldBy(Some(_))
                ),
                "the connected Link task must hold LinkOwnerLock for the device"
            );

            // Host→host handoff: the second task waits for the lock (no dial).
            let (stop_b, stop_b_rx) = watch::channel(false);
            let (task_b, status_b) = start_link_task(
                &lock_dir,
                device_id,
                make_probe(),
                make_factory(),
                stop_b_rx,
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !link_reason(&status_b)
                .as_deref()
                .is_some_and(|reason| reason.starts_with("link_owner_held_by_pid:"))
            {
                assert!(
                    Instant::now() < deadline,
                    "second Link task must wait for the lock; last reason={:?}",
                    link_reason(&status_b)
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                host_dials.load(Ordering::SeqCst),
                1,
                "the waiting host must not dial while another owner holds the lock"
            );

            let _ = stop_a.send(true);
            task_a.await.unwrap();
            wait_until(
                WAIT_TIMEOUT,
                "second Link task must dial after the first releases the lock",
                || host_dials.load(Ordering::SeqCst) >= 2,
            )
            .await;
            let _ = stop_b.send(true);
            task_b.await.unwrap();
            // Wait for both sockets to be fully closed server-side before judging
            // the maximum concurrent session count.
            wait_until(
                WAIT_TIMEOUT,
                "all Edge sessions must close after shutdown",
                || live.load(Ordering::SeqCst) == 0,
            )
            .await;
            // One legacy session plus one per host: the serialization proof does
            // not come from a low session count but from the live maximum below.
            assert_eq!(sessions.load(Ordering::SeqCst), 3);
            assert_eq!(
                max_live.load(Ordering::SeqCst),
                1,
                "at most one live Edge session for the device across migration and handoff"
            );
            edge_server.abort();
        });

        let _ = fs::remove_dir_all(&root);
    }

    /// P1-4C D3: a permanently blocked handover gate (the P1-4F stop proof is
    /// still missing) must probe `launchctl` at a bounded, exponentially growing
    /// cadence, and must stop promptly during the capped sleep. Uses Tokio's
    /// virtual clock: no wall-clock waiting.
    #[tokio::test(start_paused = true)]
    async fn link_handover_wait_backs_off_and_stops_promptly_when_blocked() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let probes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        let probe = LegacyLinkHandoverProbe::with_launchd_probe(
            move |label| {
                if label == crate::link::ownership::LINK_PROD_LABEL {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                Some(true)
            },
            Some(crate::link::handover::SplitLinkStopProof {
                captured_pid: Some(4242),
                pid_exited: true,
            }),
        );
        let status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
        let lock_dir = std::path::PathBuf::from("/nonexistent-herdr-p14c-lock-dir");
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            acquire_link_owner_lock_or_wait(
                &lock_dir,
                &probe,
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                40_001,
                &status,
                &mut stop_rx,
            )
            .await
        });

        // 63 virtual seconds in 1s steps so the waiter's own chained timers fire:
        // base 1s doubling gives probes at 0,1,3,7,15,31,61 = 7. The previous
        // constant 150ms lock-poll cadence would probe ~420 times in that window.
        for _ in 0..420 {
            tokio::time::advance(LINK_OWNER_LOCK_POLL).await;
            tokio::task::yield_now().await;
        }
        let blocked_probes = probes.load(Ordering::SeqCst);
        assert!(
            (5..=9).contains(&blocked_probes),
            "a blocked gate must back off to the bounded cadence; saw {blocked_probes} probes in 63s"
        );

        // Cancellable while parked in the capped sleep: stopping returns at once
        // with no further probe.
        let before_stop = probes.load(Ordering::SeqCst);
        let _ = stop_tx.send(true);
        let outcome = waiter.await.expect("the wait must not panic");
        assert!(
            matches!(outcome, Ok(None)),
            "a stopping host must give up waiting for the lock"
        );
        assert_eq!(
            probes.load(Ordering::SeqCst),
            before_stop,
            "no handover probe may run after the host stops"
        );
    }

    /// P1-4C D1: a reappearing legacy split Link owner must be revoked by
    /// closing the Edge connection *before* `LinkOwnerLock` is released, and the
    /// revoked attempt must never survive as a detached second Edge owner.
    ///
    /// This drives the **production** daemon (`run_link_daemon_with_shutdown`
    /// with its real connector and socket driver) against a loopback Edge. The
    /// fake Edge withholds its Close reply until the test has checked the lock,
    /// so the ownership ordering is asserted while the transport is provably
    /// still open -- not inferred from a sleep.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "Windows mandatory File::try_lock blocks reading holder JSON from locked owner lock file (follow-up: unlock-safe metadata read on Windows)"
    )]
    fn single_host_link_revocation_closes_edge_before_releasing_owner_lock() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let root = unique_temp_dir("herdr-p14c-revocation");
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let lock_dir = root.join("config");
        fs::create_dir_all(&lock_dir).unwrap();

        let legacy_loaded = Arc::new(AtomicBool::new(false));
        let probe = {
            let loaded = Arc::clone(&legacy_loaded);
            LegacyLinkHandoverProbe::with_launchd_probe(
                move |label| {
                    if label == crate::link::ownership::LINK_PROD_LABEL {
                        Some(loaded.load(Ordering::SeqCst))
                    } else {
                        Some(false)
                    }
                },
                Some(crate::link::handover::SplitLinkStopProof {
                    captured_pid: Some(std::process::id()),
                    pid_exited: true,
                }),
            )
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
            use tokio_tungstenite::tungstenite::http::HeaderValue;
            use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let edge_addr = listener.local_addr().unwrap();
            let live = Arc::new(AtomicU32::new(0));
            let sessions = Arc::new(AtomicU32::new(0));
            let close_seen = Arc::new(AtomicBool::new(false));
            let (release_close_tx, release_close) = watch::channel(false);
            let health_body = format!(
                "{{\"currentRuntimeContractEpoch\":{},\"currentRuntimeContractHash\":\"{}\"}}",
                crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                crate::link::daemon::PUBLIC_CONTRACT_HASH
            );
            let edge_server = {
                let live = Arc::clone(&live);
                let sessions = Arc::clone(&sessions);
                let close_seen = Arc::clone(&close_seen);
                let release_close = release_close.clone();
                tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = listener.accept().await else {
                            return;
                        };
                        let health_body = health_body.clone();
                        let live = Arc::clone(&live);
                        let sessions = Arc::clone(&sessions);
                        let close_seen = Arc::clone(&close_seen);
                        let mut release_close = release_close.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 512];
                            loop {
                                let Ok(available) = stream.peek(&mut buf).await else {
                                    return;
                                };
                                if available == 0 {
                                    return;
                                }
                                if buf[..available]
                                    .windows(4)
                                    .any(|window| window == b"\r\n\r\n")
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                            if buf.starts_with(b"GET /health ") {
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    health_body.len(),
                                    health_body
                                );
                                use tokio::io::AsyncWriteExt;
                                let _ = stream.write_all(response.as_bytes()).await;
                                return;
                            }
                            #[allow(clippy::result_large_err)]
                            let callback = |_req: &Request, response: Response| {
                                let (parts, body) = response.into_parts();
                                let mut response = Response::from_parts(parts, body);
                                response.headers_mut().insert(
                                    SEC_WEBSOCKET_PROTOCOL,
                                    HeaderValue::from_static(
                                        crate::link::socket_driver::LINK_SUBPROTOCOL,
                                    ),
                                );
                                Ok(response)
                            };
                            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback)
                                .await
                            else {
                                return;
                            };
                            sessions.fetch_add(1, Ordering::SeqCst);
                            live.fetch_add(1, Ordering::SeqCst);
                            while let Some(Ok(frame)) = ws.next().await {
                                if matches!(frame, Message::Close(_)) {
                                    // The client closed: hold the reply until the
                                    // test has inspected the lock, so the session
                                    // is provably still open meanwhile.
                                    close_seen.store(true, Ordering::SeqCst);
                                    while !*release_close.borrow() {
                                        if release_close.changed().await.is_err() {
                                            return;
                                        }
                                    }
                                    // Answer the client's Close and flush it, so the
                                    // client really observes teardown completion.
                                    let _ = ws.close(None).await;
                                    let _ = ws.flush().await;
                                    break;
                                }
                            }
                            live.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                })
            };

            // Contract-compatible local runtime so the production daemon can boot.
            let catalog = vec![serde_json::json!({
                "name": "herdr_inspect",
                "description": "isolated p14c revocation runtime",
                "inputSchema": { "type": "object", "properties": {} },
            })];
            let contract_hash = crate::relay::contract::compute_contract_hash(&catalog).unwrap();
            let runtime_endpoint = {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = listener.accept().await else {
                            return;
                        };
                        let catalog = catalog.clone();
                        tokio::spawn(async move {
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 4096];
                            loop {
                                let Ok(n) = stream.read(&mut buf).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                raw.extend_from_slice(&buf[..n]);
                                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            let text = String::from_utf8_lossy(&raw);
                            let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
                            let parsed: serde_json::Value =
                                serde_json::from_str(body).unwrap_or(serde_json::json!({}));
                            let method =
                                parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id =
                                parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
                            let response = match method {
                                "server/discover" => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "serverInfo": {
                                            "name": "herdr",
                                            "version": env!("CARGO_PKG_VERSION"),
                                        }
                                    }
                                }),
                                "tools/list" => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "tools": catalog },
                                }),
                                _ => serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": "unsupported" }
                                }),
                            };
                            let payload = response.to_string();
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(payload.as_bytes()).await;
                            let _ = stream.shutdown().await;
                        });
                    }
                });
                format!("http://{address}/mcp")
            };

            // The supervised task acquires LinkOwnerLock itself, exactly as in
            // production; this test only observes it.
            let cfg = crate::link::daemon::LinkDaemonConfig {
                edge_url: format!("ws://{edge_addr}/ws"),
                workstation_id: device_id.to_owned(),
                device_name: None,
                device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    "p14c-link-token",
                ),
                runtime_token: "p14c-runtime-token".to_owned(),
                runtime_endpoint,
                runtime_generation: crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
                runtime_version: None,
                contract_epoch: crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                contract_hash,
                runtime_control_path: lock_dir.join("runtime-control.json"),
                runtime_status_path: lock_dir.join("runtime-status.json"),
                runtime_control_poll_ms: 100,
                public_origin: None,
                link_upstream_origin: None,
                preferred_route_kind: None,
                ladder: None,
            };

            let (stop_tx, stop_rx) = watch::channel(false);
            let (escalation_tx, _escalation_rx) = watch::channel(None);
            let status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
            let task = tokio::spawn(supervise_link_task(
                cfg,
                40_001,
                lock_dir.clone(),
                crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
                Arc::new(probe),
                RestartBudget::new(
                    3,
                    Duration::from_secs(60),
                    Duration::from_millis(20),
                    Duration::from_millis(40),
                ),
                Arc::clone(&status),
                stop_rx,
                escalation_tx,
                None,
            ));

            // The production daemon connects: exactly one Edge session.
            wait_until(
                Duration::from_secs(20),
                "the production host Link must open exactly one Edge session",
                || live.load(Ordering::SeqCst) == 1 && sessions.load(Ordering::SeqCst) == 1,
            )
            .await;

            // Revocation: the legacy split owner reappears.
            legacy_loaded.store(true, Ordering::SeqCst);
            wait_until(
                Duration::from_secs(20),
                "the revoked Link must start closing its Edge session",
                || close_seen.load(Ordering::SeqCst),
            )
            .await;

            // The Edge has seen the client's Close and has not replied yet, so the
            // transport is provably still open. The lock must still be taken.
            assert_eq!(
                live.load(Ordering::SeqCst),
                1,
                "the Edge session must still be open while the close reply is withheld"
            );
            assert!(
                matches!(
                    LinkOwnerLock::try_acquire(&lock_dir, "single_host", device_id, Some(40_001))
                        .expect("lock probe must not error"),
                    LinkOwnerLockStatus::HeldBy(_)
                ),
                "LinkOwnerLock must not be released while the revoked Edge session is still open"
            );

            // Let the teardown complete; only then may the lock be released.
            let _ = release_close_tx.send(true);
            wait_until(
                Duration::from_secs(20),
                "the revoked Edge session must be closed",
                || live.load(Ordering::SeqCst) == 0,
            )
            .await;
            // Bounded: a leaked lock must fail this test, never hang the suite.
            let reacquire_deadline = Instant::now() + Duration::from_secs(20);
            let acquired = loop {
                match LinkOwnerLock::try_acquire(&lock_dir, "single_host", device_id, Some(40_001))
                    .expect("lock probe must not error")
                {
                    LinkOwnerLockStatus::Acquired(lock) => break lock,
                    LinkOwnerLockStatus::HeldBy(_) => {
                        assert!(
                            Instant::now() < reacquire_deadline,
                            "the revoked Link must release LinkOwnerLock after its Edge session closed"
                        );
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            };
            drop(acquired);

            // Blocked admission: the revoked Link must not dial again.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                sessions.load(Ordering::SeqCst),
                1,
                "a revoked Link must not open a second Edge session while admission is blocked"
            );

            // Readmission: exactly one successor session, never overlapping.
            legacy_loaded.store(false, Ordering::SeqCst);
            wait_until(
                Duration::from_secs(20),
                "the Link must resume once the legacy owner is gone",
                || sessions.load(Ordering::SeqCst) == 2 && live.load(Ordering::SeqCst) == 1,
            )
            .await;

            let _ = stop_tx.send(true);
            tokio::time::timeout(Duration::from_secs(20), task)
                .await
                .expect("the supervised Link task must stop within the bounded drain")
                .unwrap();
            wait_until(
                Duration::from_secs(20),
                "the Edge session must close on shutdown",
                || live.load(Ordering::SeqCst) == 0,
            )
            .await;
            // Judged after shutdown so a late extra dial cannot slip past the
            // earlier assertions.
            assert_eq!(
                sessions.load(Ordering::SeqCst),
                2,
                "revocation plus readmission must produce exactly two Edge sessions"
            );
            edge_server.abort();
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_host_crash_loop_is_bounded_and_gives_up_to_external_manager() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-p12-crash-loop");
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let runtime_token = "p12-runtime-token-loop";
        let (cfg_dir, _scoped_env) =
            setup_isolated_host_env(&root, "p12loop", device_id, runtime_token);

        let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
        rt_builder.worker_threads(2).enable_all();
        crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
        let rt = rt_builder.build().unwrap();

        rt.block_on(async {
            let (status_tx, status_rx) = tokio::sync::oneshot::channel();
            let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let attempts_for_factory = attempts.clone();

            let factory: LinkAttemptFactory = Box::new(move |_stop_rx, _status, _on_state| {
                attempts_for_factory.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    panic!("simulated persistent link crash loop");
                })
            });

            let hooks = HostTestHooks {
                bound_port_tx: None,
                status_tx: Some(status_tx),
                link_budget: Some(RestartBudget::new(
                    2,
                    Duration::from_secs(60),
                    Duration::from_millis(15),
                    Duration::from_millis(30),
                )),
                link_attempt_factory: Some(factory),
                handover_probe: None,
                #[cfg(target_os = "macos")]
                precommit_action: None,
            };

            // Shutdown future never fires: the host MUST exit on its own once
            // the bounded restart budget is exhausted.
            let host_future = run_host_async_inner(
                0,
                crate::test_env::tui_backend_selection(),
                std::future::pending::<()>(),
                Some(hooks),
            );
            let exit = tokio::time::timeout(Duration::from_secs(10), host_future)
                .await
                .expect("crash-loop host must exit within bounded timeout")
                .expect("crash-loop host must perform orderly exit");

            assert_eq!(
                exit,
                ExitCode::from(HOST_EXIT_CRASH_LOOP),
                "crash-loop must return non-zero exit code for external service manager backoff"
            );
            assert_eq!(
                attempts.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "attempts must be strictly bounded to initial attempt + max_restarts (1 + 2)"
            );

            let host_status = status_rx.await.expect("status handle captured");
            let snapshot = host_status.read().unwrap().health_json();
            assert_eq!(snapshot["subsystems"]["link"]["restarts"], json!(2));
            assert_eq!(
                snapshot["subsystems"]["link"]["budget_exhausted"],
                json!(true)
            );
            assert_eq!(snapshot["subsystems"]["link"]["crash_loop"], json!(true));
            assert_eq!(snapshot["supervision"]["crash_loop"], json!(true));
            assert_eq!(
                snapshot["supervision"]["escalated_to_external_manager"],
                json!(true)
            );

            // Lock must be released when host gives up so external manager restart gets clean ownership.
            let after_exit =
                LinkOwnerLock::try_acquire(&cfg_dir, "single_host", device_id, Some(19902))
                    .expect("lock after crash-loop exit must succeed");
            assert!(matches!(after_exit, LinkOwnerLockStatus::Acquired(_)));
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn precommit_health_only_graceful_stop_is_bounded_by_timeout() {
        use std::io::Write as _;

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let dir = unique_temp_dir("herdr-precommit-stop-timeout");
        let tx_dir = dir.join("runtime").join("app-transactions");
        fs::create_dir_all(&tx_dir).unwrap();
        let _lease = crate::service_manager::ServiceMutationLease::acquire(&dir).unwrap();
        let journal_json = json!({
            "schema_version": 1,
            "transaction_id": "aptx-test-stop-timeout",
            "kind": "update",
            "state": "in_progress",
            "cutover_committed": false,
            "from_layout": "single_host_app_v1",
            "to_layout": "single_host_app_v1",
            "app_bundle": {
                "app_path": "/Applications/Herdr MCP.app",
                "new_bundle_sha256": "a".repeat(64),
                "new_generation_id": "gen-test-stop",
                "signing_certificate_fingerprint": "fp",
                "signing_designated_requirement": "req",
                "rename_stage": crate::migration_journal::AppBundleRenameStage::Bootstrapped,
                "new_owner_pid": u64::from(std::process::id()),
            },
            "created_at_ms": 1,
            "updated_at_ms": 1,
        });
        fs::write(
            tx_dir.join("aptx-test-stop-timeout.json"),
            serde_json::to_vec(&journal_json).unwrap(),
        )
        .unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let dir_clone = dir.clone();
            let handle = tokio::spawn(async move {
                run_precommit_health_only_with_stop_timeout(
                    port,
                    "aptx-test-stop-timeout",
                    "gen-test-stop",
                    &dir_clone,
                    shutdown_rx,
                    Duration::from_millis(120),
                )
                .await
            });

            // Wait until the precommit /health listener is accepting TCP connections.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut held_conn = loop {
                match std::net::TcpStream::connect(("127.0.0.1", port)) {
                    Ok(stream) => break stream,
                    Err(_) if std::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                    Err(error) => panic!("precommit listener failed to bind: {error}"),
                }
            };
            // Hold a keep-alive / incomplete HTTP request open so graceful shutdown stalls.
            held_conn
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .unwrap();

            let started = std::time::Instant::now();
            shutdown_tx.send(true).unwrap();
            let res = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("precommit health-only stop must not hang on stalled connection")
                .expect("precommit task must not panic");
            assert_eq!(res.unwrap(), PrecommitWaitResult::Shutdown);
            assert!(started.elapsed() < Duration::from_secs(1));
            drop(held_conn);
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_instance_stop_proof_gate_allows_clean_start_and_requires_proof_for_split_or_journal()
    {
        let root = unique_temp_dir("herdr-winlink-host-gate");
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();

        assert!(!default_instance_requires_stop_proof(&config_dir, false));
        assert!(default_instance_requires_stop_proof(&config_dir, true));

        let lease = crate::service_manager::ServiceMutationLease::acquire(&config_dir).unwrap();
        let opened = crate::migration_journal::executor::open_windows(
            &lease,
            "rust-fedcba9876543210",
            "rust-0123456789abcdef".to_owned(),
            crate::single_host::HostOwnerMode::SeparateWindowsOwners,
        )
        .unwrap();
        assert!(default_instance_requires_stop_proof(&config_dir, false));
        drop(opened);
        drop(lease);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_watchdog_triggers_exit_75_and_marker_when_dispatcher_hangs() {
        let root = unique_temp_dir("herdr-mcp-watchdog-hang");
        fs::create_dir_all(&root).unwrap();
        let token = "watchdog-test-token";
        let hang_gate = Arc::new((Mutex::new(true), Condvar::new()));
        let marker_path = root.join(MCP_WATCHDOG_MARKER_FILE);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();

        let (bound_addr, success_count, server_stop_tx, server_handle) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (router, success_count) =
                mcp_http::test_watchdog_router(&root, addr.port(), token, Some(hang_gate.clone()));
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    while !*stop_rx.borrow() {
                        if stop_rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
            });
            (addr, success_count, stop_tx, handle)
        });

        let (trigger_tx, trigger_rx) = std::sync::mpsc::channel();
        let handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: bound_addr,
                bearer_token: token.to_owned(),
                marker_path: marker_path.clone(),
                interval: Duration::from_millis(25),
                probe_timeout: Duration::from_millis(80),
                failure_threshold: 3,
                mcp_success_count: success_count,
                exit_on_trigger: true,
            },
            move |diagnostic| {
                let _ = trigger_tx.send(diagnostic);
            },
        );

        let diagnostic = trigger_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("watchdog must trigger when dispatcher hangs for 3 probes");
        assert_eq!(diagnostic.exit_code, HOST_EXIT_CRASH_LOOP);
        assert!(diagnostic.exit_armed);
        assert_eq!(diagnostic.consecutive_failures, 3);
        assert_eq!(diagnostic.mcp_success_count_at_window_start, 0);
        assert_eq!(diagnostic.mcp_success_count_at_exit, 0);
        assert!(!diagnostic.last_error.is_empty());

        let marker_raw = fs::read_to_string(&marker_path).expect("marker file must be written");
        assert!(
            !marker_raw.contains(token),
            "marker must never contain bearer token"
        );
        let marker_json: McpWatchdogDiagnostic = serde_json::from_str(&marker_raw).unwrap();
        assert_eq!(marker_json.exit_code, HOST_EXIT_CRASH_LOOP);
        assert_eq!(marker_json.consecutive_failures, 3);

        handle.stop_and_join();
        {
            let (lock, cvar) = &*hang_gate;
            *lock.lock().unwrap() = false;
            cvar.notify_all();
        }
        let _ = server_stop_tx.send(true);
        let _ = rt.block_on(server_handle);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_watchdog_guards_against_false_restarts_when_healthy_or_progressing_or_stopping() {
        let root = unique_temp_dir("herdr-mcp-watchdog-guards");
        fs::create_dir_all(&root).unwrap();
        let token = "watchdog-guard-token";
        let hang_gate = Arc::new((Mutex::new(false), Condvar::new()));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();

        let (bound_addr, success_count, server_stop_tx, server_handle) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (router, success_count) =
                mcp_http::test_watchdog_router(&root, addr.port(), token, Some(hang_gate.clone()));
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    while !*stop_rx.borrow() {
                        if stop_rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
            });
            (addr, success_count, stop_tx, handle)
        });

        // 1) Healthy server: multiple probe intervals pass with zero triggers and no marker.
        let healthy_marker = root.join("healthy-marker.json");
        let (trigger_tx, trigger_rx) = std::sync::mpsc::channel();
        let healthy_handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: bound_addr,
                bearer_token: token.to_owned(),
                marker_path: healthy_marker.clone(),
                interval: Duration::from_millis(20),
                probe_timeout: Duration::from_millis(500),
                failure_threshold: 3,
                mcp_success_count: success_count.clone(),
                exit_on_trigger: true,
            },
            move |diagnostic| {
                let _ = trigger_tx.send(diagnostic);
            },
        );
        std::thread::sleep(Duration::from_millis(160));
        assert!(
            success_count.load(Ordering::Acquire) >= 2,
            "healthy watchdog probes must traverse /mcp and succeed"
        );
        assert!(trigger_rx.try_recv().is_err());
        assert!(!healthy_marker.exists());
        healthy_handle.stop_and_join();

        // 2) Progress guard: probes fail against an unroutable port, but another /mcp success
        //    advances mcp_success_count within the window, preventing a false restart.
        let unused_addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let progress_marker = root.join("progress-marker.json");
        let (prog_tx, prog_rx) = std::sync::mpsc::channel();
        let progress_handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: unused_addr,
                bearer_token: token.to_owned(),
                marker_path: progress_marker.clone(),
                interval: Duration::from_millis(20),
                probe_timeout: Duration::from_millis(40),
                failure_threshold: 3,
                mcp_success_count: success_count.clone(),
                exit_on_trigger: true,
            },
            move |diagnostic| {
                let _ = prog_tx.send(diagnostic);
            },
        );
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(25));
            success_count.fetch_add(1, Ordering::Release);
        }
        assert!(
            prog_rx.try_recv().is_err(),
            "progress in window must suppress restart"
        );
        assert!(!progress_marker.exists());
        progress_handle.stop_and_join();

        // 3) Clean shutdown guard: stopping before threshold never triggers exit 75.
        let shutdown_marker = root.join("shutdown-marker.json");
        let (stop_trigger_tx, stop_trigger_rx) = std::sync::mpsc::channel();
        let stop_handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: unused_addr,
                bearer_token: token.to_owned(),
                marker_path: shutdown_marker.clone(),
                interval: Duration::from_millis(30),
                probe_timeout: Duration::from_millis(40),
                failure_threshold: 3,
                mcp_success_count: Arc::new(AtomicU64::new(0)),
                exit_on_trigger: true,
            },
            move |diagnostic| {
                let _ = stop_trigger_tx.send(diagnostic);
            },
        );
        std::thread::sleep(Duration::from_millis(45));
        stop_handle.stop_and_join();
        assert!(stop_trigger_rx.try_recv().is_err());
        assert!(!shutdown_marker.exists());

        // 4) Transient failures reset streak: 2 failures -> recovery -> 2 failures never triggers.
        let transient_marker = root.join("transient-marker.json");
        let (tr_tx, tr_rx) = std::sync::mpsc::channel();
        {
            let (lock, _) = &*hang_gate;
            *lock.lock().unwrap() = true;
        }
        let transient_handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: bound_addr,
                bearer_token: token.to_owned(),
                marker_path: transient_marker.clone(),
                interval: Duration::from_millis(30),
                probe_timeout: Duration::from_millis(40),
                failure_threshold: 3,
                mcp_success_count: success_count.clone(),
                exit_on_trigger: true,
            },
            move |diagnostic| {
                let _ = tr_tx.send(diagnostic);
            },
        );
        // Let ~2 failures occur while hung (< 3 * 70ms), then unhang so a probe succeeds,
        // then re-hang briefly without hitting 3 consecutive failures.
        std::thread::sleep(Duration::from_millis(120));
        {
            let (lock, cvar) = &*hang_gate;
            *lock.lock().unwrap() = false;
            cvar.notify_all();
        }
        std::thread::sleep(Duration::from_millis(80));
        {
            let (lock, _) = &*hang_gate;
            *lock.lock().unwrap() = true;
        }
        std::thread::sleep(Duration::from_millis(90));
        transient_handle.stop_and_join();
        {
            let (lock, cvar) = &*hang_gate;
            *lock.lock().unwrap() = false;
            cvar.notify_all();
        }
        assert!(
            tr_rx.try_recv().is_err(),
            "transient failure recovery must reset streak"
        );
        assert!(!transient_marker.exists());

        let _ = server_stop_tx.send(true);
        let _ = rt.block_on(server_handle);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_watchdog_exit_armed_only_for_supervised_service_impls() {
        assert!(watchdog_exit_armed_for_service_impl(
            Some("rust-v1"),
            "macos"
        ));
        assert!(watchdog_exit_armed_for_service_impl(
            Some("rust-systemd-user"),
            "linux"
        ));
        assert!(!watchdog_exit_armed_for_service_impl(
            Some("rust-process-user"),
            "linux"
        ));
        assert!(!watchdog_exit_armed_for_service_impl(
            Some("rust-windows-process-user"),
            "windows"
        ));
        assert!(!watchdog_exit_armed_for_service_impl(None, "macos"));
        assert!(!watchdog_exit_armed_for_service_impl(None, "linux"));
        assert!(!watchdog_exit_armed_for_service_impl(
            Some("rust-v1"),
            "linux"
        ));
        assert!(!watchdog_exit_armed_for_service_impl(
            Some("rust-systemd-user"),
            "macos"
        ));
    }

    #[test]
    fn mcp_watchdog_unsupervised_writes_marker_and_stays_alive_when_dispatcher_hangs() {
        let root = unique_temp_dir("herdr-mcp-watchdog-unsupervised");
        fs::create_dir_all(&root).unwrap();
        let token = "watchdog-unsupervised-token";
        let hang_gate = Arc::new((Mutex::new(true), Condvar::new()));
        let marker_path = root.join(MCP_WATCHDOG_MARKER_FILE);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();

        let (bound_addr, success_count, server_stop_tx, server_handle) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (router, success_count) =
                mcp_http::test_watchdog_router(&root, addr.port(), token, Some(hang_gate.clone()));
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    while !*stop_rx.borrow() {
                        if stop_rx.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await;
            });
            (addr, success_count, stop_tx, handle)
        });

        let (alert_tx, alert_rx) = std::sync::mpsc::channel();
        let handle = spawn_mcp_watchdog_with_handler(
            McpWatchdogConfig {
                bound_address: bound_addr,
                bearer_token: token.to_owned(),
                marker_path: marker_path.clone(),
                interval: Duration::from_millis(20),
                probe_timeout: Duration::from_millis(50),
                failure_threshold: 3,
                mcp_success_count: success_count.clone(),
                exit_on_trigger: false,
            },
            move |diagnostic| {
                let _ = alert_tx.send(diagnostic);
            },
        );

        let diagnostic = alert_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unsupervised watchdog must still emit diagnostic on 3 failures");
        assert!(!diagnostic.exit_armed);
        assert_eq!(diagnostic.exit_code, 0);
        assert_eq!(diagnostic.consecutive_failures, 3);

        let marker_raw = fs::read_to_string(&marker_path).expect("marker file must be written");
        let marker_json: McpWatchdogDiagnostic = serde_json::from_str(&marker_raw).unwrap();
        assert!(!marker_json.exit_armed);
        assert_eq!(marker_json.exit_code, 0);

        // Watchdog stays alive across extra hung probes without duplicate alerts, then recovers on unhang.
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            alert_rx.try_recv().is_err(),
            "unsupervised watchdog must alert once per hung episode"
        );
        {
            let (lock, cvar) = &*hang_gate;
            *lock.lock().unwrap() = false;
            cvar.notify_all();
        }
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            success_count.load(Ordering::Acquire) >= 1,
            "unsupervised watchdog stays running and probes again once recovered"
        );

        handle.stop_and_join();
        let _ = server_stop_tx.send(true);
        let _ = rt.block_on(server_handle);
        let _ = fs::remove_dir_all(&root);
    }

    async fn saturate_blocking_pool(count: usize) -> Vec<std::sync::mpsc::Sender<()>> {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..count {
            let started_tx = started_tx.clone();
            tokio::task::spawn_blocking(move || {
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                let _ = started_tx.send(release_tx);
                let _ = release_rx.recv();
            });
        }
        drop(started_tx);
        let mut releases = Vec::with_capacity(count);
        for _ in 0..count {
            releases.push(started_rx.recv().await.unwrap());
        }
        releases
    }

    async fn spawn_test_local_mcp_endpoint(catalog: Vec<Value>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let catalog = catalog.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head_text = String::from_utf8_lossy(&raw[..header_end]);
                    let content_length = head_text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while raw.len() < header_end + content_length {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                    }
                    let body = String::from_utf8_lossy(&raw[header_end..]);
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                    let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
                    let response = match method {
                        "server/discover" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "serverInfo": {
                                    "name": "herdr",
                                    "version": env!("CARGO_PKG_VERSION"),
                                }
                            }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "tools": catalog },
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "unsupported" }
                        }),
                    };
                    let payload = response.to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(payload.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{address}/mcp")
    }

    fn run_in_bounded_test_thread<F>(name: &'static str, timeout: Duration, body: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let lock_token = crate::test_env::lock_token_if_owned();
        let handle = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
                let _ = done_tx.send(outcome);
            })
            .expect("spawn bounded host test thread");
        match done_rx.recv_timeout(timeout) {
            Ok(Ok(())) => {
                let _ = handle.join();
            }
            Ok(Err(payload)) => {
                let _ = handle.join();
                std::panic::resume_unwind(payload);
            }
            Err(err) => {
                // Detach instead of joining so a hang regression fails instead of stalling cargo test.
                drop(handle);
                panic!("{name} timed out after {timeout:?}: {err}");
            }
        }
    }

    #[test]
    fn link_restart_completes_when_blocking_pool_saturated() {
        let _env_guard = crate::test_env::lock();
        let _proxy_env = clear_proxy_env();
        run_in_bounded_test_thread("link-restart-saturated", Duration::from_secs(30), || {
            use std::sync::atomic::{AtomicU32, Ordering};

            let root = unique_temp_dir("herdr-link-restart-saturated");
            let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
            let lock_dir = root.join("config");
            fs::create_dir_all(&lock_dir).unwrap();

            let probe = LegacyLinkHandoverProbe::with_launchd_probe(
                |_label| Some(false),
                Some(crate::link::handover::SplitLinkStopProof {
                    captured_pid: Some(std::process::id()),
                    pid_exited: true,
                }),
            );

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .enable_all()
                .build()
                .unwrap();

            rt.block_on(async {
                use futures_util::{SinkExt, StreamExt};
                use tokio_tungstenite::tungstenite::Message;
                use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
                use tokio_tungstenite::tungstenite::http::HeaderValue;
                use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

                let health_hits = Arc::new(AtomicU32::new(0));
                let ws_sessions = Arc::new(AtomicU32::new(0));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let edge_addr = listener.local_addr().unwrap();
                let health_body = format!(
                    "{{\"currentRuntimeContractEpoch\":{},\"currentRuntimeContractHash\":\"{}\"}}",
                    crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                    crate::link::daemon::PUBLIC_CONTRACT_HASH
                );
                let edge_server = {
                    let health_hits = Arc::clone(&health_hits);
                    let ws_sessions = Arc::clone(&ws_sessions);
                    let device_id = device_id.to_owned();
                    tokio::spawn(async move {
                        loop {
                            let Ok((mut stream, _)) = listener.accept().await else {
                                return;
                            };
                            let health_hits = Arc::clone(&health_hits);
                            let ws_sessions = Arc::clone(&ws_sessions);
                            let health_body = health_body.clone();
                            let device_id = device_id.clone();
                            tokio::spawn(async move {
                                let mut buf = [0u8; 512];
                                loop {
                                    let Ok(available) = stream.peek(&mut buf).await else {
                                        return;
                                    };
                                    if available == 0 {
                                        return;
                                    }
                                    if buf[..available].windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(2)).await;
                                }
                                if buf.starts_with(b"GET /health ") {
                                    let hit = health_hits.fetch_add(1, Ordering::SeqCst);
                                    if hit == 0 {
                                        // Drop the first /health connection so the retry loop exercises
                                        // TransportUnavailable backoff + recovery while blocking pool is saturated.
                                        return;
                                    }
                                    let response = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        health_body.len(),
                                        health_body
                                    );
                                    use tokio::io::AsyncWriteExt;
                                    let _ = stream.write_all(response.as_bytes()).await;
                                    return;
                                }
                                #[allow(clippy::result_large_err)]
                                let callback = |_req: &Request, response: Response| {
                                    let (parts, body) = response.into_parts();
                                    let mut response = Response::from_parts(parts, body);
                                    response.headers_mut().insert(
                                        SEC_WEBSOCKET_PROTOCOL,
                                        HeaderValue::from_static(
                                            crate::link::socket_driver::LINK_SUBPROTOCOL,
                                        ),
                                    );
                                    Ok(response)
                                };
                                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback)
                                    .await
                                else {
                                    return;
                                };
                                ws_sessions.fetch_add(1, Ordering::SeqCst);
                                while let Some(Ok(frame)) = ws.next().await {
                                    if let Message::Text(text) = frame {
                                        if let Ok(val) = serde_json::from_str::<Value>(&text)
                                            && val.get("kind").and_then(Value::as_str) == Some("hello")
                                        {
                                            let ack = json!({
                                                "protocol_version": 1,
                                                "kind": "hello_ack",
                                                "workstation_id": device_id,
                                                "ok": true,
                                                "server_version": "0.1.0-test",
                                                "reconnect": false,
                                                "resume": [],
                                                "completed": []
                                            });
                                            let _ = ws.send(Message::Text(ack.to_string().into())).await;
                                        }
                                    } else if matches!(frame, Message::Close(_)) {
                                        let _ = ws.close(None).await;
                                        break;
                                    }
                                }
                            });
                        }
                    })
                };

                let catalog = vec![json!({
                    "name": "herdr_inspect",
                    "description": "saturated blocking pool link test",
                    "inputSchema": { "type": "object", "properties": {} },
                })];
                let contract_hash = crate::relay::contract::compute_contract_hash(&catalog).unwrap();
                let runtime_endpoint = spawn_test_local_mcp_endpoint(catalog).await;

                // Saturate all 4 Tokio blocking threads BEFORE starting supervise_link_task.
                let blockers = saturate_blocking_pool(4).await;

                let cfg = crate::link::daemon::LinkDaemonConfig {
                    edge_url: format!("ws://127.0.0.1:{}/ws", edge_addr.port()),
                    workstation_id: device_id.to_owned(),
                    device_name: None,
                    device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        "test-link-token",
                    ),
                    runtime_token: "test-runtime-token".to_owned(),
                    runtime_endpoint,
                    runtime_generation: crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
                    runtime_version: None,
                    contract_epoch: crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                    contract_hash,
                    runtime_control_path: lock_dir.join("runtime-control.json"),
                    runtime_status_path: lock_dir.join("runtime-status.json"),
                    runtime_control_poll_ms: 100,
                    public_origin: None,
                    link_upstream_origin: None,
                    preferred_route_kind: None,
                    ladder: None,
                };

                let (stop_tx, stop_rx) = watch::channel(false);
                let (escalation_tx, _escalation_rx) = watch::channel(None);
                let status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
                let task = tokio::spawn(supervise_link_task(
                    cfg,
                    40_002,
                    lock_dir.clone(),
                    crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
                    Arc::new(probe),
                    RestartBudget::new(
                        3,
                        Duration::from_secs(60),
                        Duration::from_millis(20),
                        Duration::from_millis(40),
                    ),
                    Arc::clone(&status),
                    stop_rx,
                    escalation_tx,
                    None,
                ));

                wait_until(
                    Duration::from_secs(20),
                    "Link must complete /health probe retry, direct loopback dial, and reach online despite 100% saturated blocking pool",
                    || {
                        let guard = status.read().unwrap();
                        guard.link.state == SubsystemHealthState::Ready
                            && guard.link.transport_state.as_deref()
                                == Some(link_telemetry::STATE_ONLINE)
                    },
                )
                .await;
                assert!(health_hits.load(Ordering::SeqCst) >= 2);
                assert_eq!(ws_sessions.load(Ordering::SeqCst), 1);

                let _ = stop_tx.send(true);
                task.await.unwrap();
                edge_server.abort();
                drop(blockers);
            });

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn link_restart_budget_exhausts_to_exit_75_when_blocking_pool_saturated() {
        let _env_guard = crate::test_env::lock();
        let _proxy_env = clear_proxy_env();
        run_in_bounded_test_thread("link-exit75-saturated", Duration::from_secs(25), || {
            let root = unique_temp_dir("herdr-link-exit75-saturated");
            let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
            let lock_dir = root.join("config");
            fs::create_dir_all(&lock_dir).unwrap();

            let probe = LegacyLinkHandoverProbe::with_launchd_probe(
                |_label| Some(false),
                Some(crate::link::handover::SplitLinkStopProof {
                    captured_pid: Some(std::process::id()),
                    pid_exited: true,
                }),
            );

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .enable_all()
                .build()
                .unwrap();

            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let edge_addr = listener.local_addr().unwrap();
                let health_body = format!(
                    "{{\"currentRuntimeContractEpoch\":{},\"currentRuntimeContractHash\":\"{}\"}}",
                    crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                    crate::link::daemon::PUBLIC_CONTRACT_HASH
                );
                let edge_server = tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = listener.accept().await else {
                            return;
                        };
                        let health_body = health_body.clone();
                        tokio::spawn(async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 512];
                            loop {
                                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                                let Ok(n) = stream.read(&mut buf).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                raw.extend_from_slice(&buf[..n]);
                            }
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                health_body.len(),
                                health_body
                            );
                            let _ = stream.write_all(response.as_bytes()).await;
                            let _ = stream.shutdown().await;
                        });
                    }
                });

                let catalog = vec![json!({
                    "name": "herdr_inspect",
                    "description": "saturated blocking pool budget exhaust test",
                    "inputSchema": { "type": "object", "properties": {} },
                })];
                let contract_hash = crate::relay::contract::compute_contract_hash(&catalog).unwrap();
                let runtime_endpoint = spawn_test_local_mcp_endpoint(catalog).await;

                // Saturate all 4 Tokio blocking threads BEFORE starting supervise_link_task.
                let blockers = saturate_blocking_pool(4).await;

                // Request an unavailable initial transport so each attempt clears the Edge
                // /health preflight and then fails transiently, advancing RestartBudget.
                let mut cfg = host_link_config(&lock_dir, device_id);
                cfg.edge_url = format!("ws://127.0.0.1:{}/ws", edge_addr.port());
                cfg.runtime_endpoint = runtime_endpoint;
                cfg.contract_hash = contract_hash;
                cfg.preferred_route_kind = Some(crate::link::ladder::TransportRouteKind::SharedRelay);

                let (_stop_tx, stop_rx) = watch::channel(false);
                let (escalation_tx, mut escalation_rx) = watch::channel(None);
                let status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
                let task = tokio::spawn(supervise_link_task(
                    cfg,
                    40_003,
                    lock_dir.clone(),
                    crate::link::daemon::DEFAULT_RUNTIME_GENERATION.to_owned(),
                    Arc::new(probe),
                    RestartBudget::new(
                        2,
                        Duration::from_secs(60),
                        Duration::from_millis(15),
                        Duration::from_millis(30),
                    ),
                    Arc::clone(&status),
                    stop_rx,
                    escalation_tx,
                    None,
                ));

                let escalation = tokio::time::timeout(Duration::from_secs(15), async {
                    wait_for_escalation(&mut escalation_rx).await;
                    escalation_rx.borrow().clone()
                })
                .await
                .expect("Link restart budget must exhaust to exit 75 despite saturated blocking pool");

                assert!(matches!(
                    escalation,
                    Some(HostEscalation::CrashLoop {
                        subsystem: "link",
                        restarts: 2,
                        ..
                    })
                ));
                task.await.unwrap();
                edge_server.abort();
                drop(blockers);
            });

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn edge_contract_probe_fails_fast_when_permit_saturated() {
        run_in_bounded_test_thread("edge-probe-cap-test", Duration::from_secs(5), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let test_edge_probe_sem = Arc::new(tokio::sync::Semaphore::new(1));
                let held = Arc::clone(&test_edge_probe_sem)
                    .try_acquire_owned()
                    .unwrap();
                let root = unique_temp_dir("herdr-edge-probe-cap");
                let cfg = host_link_config(&root, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
                let (_stop_tx, mut stop_rx) = watch::channel(false);
                let started = Instant::now();
                let outcome = run_edge_contract_probe_off_pool_with_probe(
                    cfg,
                    &mut stop_rx,
                    Arc::clone(&test_edge_probe_sem),
                    |_| Ok(()),
                )
                .await;
                assert!(matches!(
                    outcome,
                    OffPoolProbeOutcome::Failed(ref reason)
                        if reason == "edge_health_probe_concurrency_limit_reached"
                ));
                assert!(started.elapsed() < Duration::from_millis(50));
                drop(held);
                let _ = fs::remove_dir_all(&root);
            });
        });
    }

    #[test]
    fn user_spawned_run_host_async_inner_panics_without_test_env_lock_and_preserves_owner_tcc() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-tcc-guard-host-panic");
        let (_cfg_dir, _scoped_env) = setup_isolated_host_env(
            &root,
            "tccpanic",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "tcc-panic-token",
        );

        let _tcc_guard = InProcessTccGuard::activate();
        let _ = tcc_broker::dispatch_in_process_readonly("exec", &json!({}), &json!({}));
        assert_eq!(tcc_broker::in_process_tcc_stats(), (1, 1));

        std::thread::spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let factory: LinkAttemptFactory = Box::new(|mut stop_rx, _status, _on_state| {
                    Box::pin(async move {
                        wait_until_stopped(&mut stop_rx).await;
                        Ok(LinkExitKind::Stopped)
                    })
                });
                let hooks = HostTestHooks {
                    bound_port_tx: None,
                    status_tx: None,
                    link_budget: None,
                    link_attempt_factory: Some(factory),
                    handover_probe: None,
                    #[cfg(target_os = "macos")]
                    precommit_action: Some(
                        crate::service_manager::HostStartRecoveryAction::HandedOffToService,
                    ),
                };
                let join_res = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::spawn(run_host_async_inner(
                        0,
                        crate::test_env::tui_backend_selection(),
                        async {},
                        Some(hooks),
                    )),
                )
                .await
                .expect("spawned run_host_async_inner must not hang");
                let Err(join_err) = join_res else {
                    panic!("expected spawned run_host_async_inner without test_env::lock to panic");
                };
                assert!(join_err.is_panic());
                let payload = join_err.into_panic();
                let panic_msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    String::new()
                };
                assert!(
                    panic_msg.contains(
                        "InProcessTccGuard::activate requires holding or adopting crate::test_env::lock()"
                    ),
                    "unexpected panic message: {panic_msg}"
                );
            });
        })
        .join()
        .unwrap();

        assert!(tcc_broker::in_process_readonly_enabled());
        assert_eq!(tcc_broker::in_process_tcc_stats(), (1, 1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn user_spawned_run_host_async_inner_inherits_test_env_lock_on_plain_multi_thread_runtime() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("herdr-tcc-guard-host-inherit");
        let (_cfg_dir, _scoped_env) = setup_isolated_host_env(
            &root,
            "tccinherit",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "tcc-inherit-token",
        );

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let factory: LinkAttemptFactory = Box::new(|mut stop_rx, _status, _on_state| {
                Box::pin(async move {
                    wait_until_stopped(&mut stop_rx).await;
                    Ok(LinkExitKind::Stopped)
                })
            });
            let hooks = HostTestHooks {
                bound_port_tx: None,
                status_tx: None,
                link_budget: None,
                link_attempt_factory: Some(factory),
                handover_probe: None,
                #[cfg(target_os = "macos")]
                precommit_action: None,
            };
            let res = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::spawn(run_host_async_inner(
                    0,
                    crate::test_env::tui_backend_selection(),
                    async {},
                    Some(hooks),
                )),
            )
            .await
            .expect("spawned run_host_async_inner must not hang");
            let exit = res
                .expect("spawned run_host_async_inner must not panic")
                .expect("spawned run_host_async_inner must succeed");
            assert_eq!(exit, ExitCode::SUCCESS);
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn host_populates_cross_device_pool_and_serves_loopback_devices_and_rpc() {
        let _env_guard = crate::test_env::lock();
        let root = unique_temp_dir("host-xdev-pool");
        let device_id = "dev_01J9Z000000000000000000001";
        let peer_id = "dev_01J9Z000000000000000000002";

        let edge_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let edge_addr = edge_listener.local_addr().unwrap();
        let devices_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let devices_calls_srv = Arc::clone(&devices_calls);
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            for stream in edge_listener.incoming().flatten() {
                let devices_calls_srv = Arc::clone(&devices_calls_srv);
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
                    let (status, body) = match (method.as_str(), path.as_str()) {
                        ("GET", "/devices") => {
                            devices_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            (
                                200,
                                json!({
                                    "ok": true,
                                    "devices": [{
                                        "device_id": peer_id,
                                        "name": "peer-box",
                                        "authorization": "active",
                                        "scheduling": "enabled",
                                        "connection": "online"
                                    }]
                                })
                                .to_string(),
                            )
                        }
                        ("POST", "/mcp") => {
                            let req: Value = serde_json::from_slice(&body_buf).unwrap();
                            let id = req.get("id").cloned().unwrap_or(Value::Null);
                            (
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
                            )
                        }
                        _ => (404, "{}".to_owned()),
                    };
                    let mut stream = stream;
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let edge_origin = format!("https://127.0.0.1:{}", edge_addr.port());
        let edge_ws = format!("wss://127.0.0.1:{}/ws", edge_addr.port());
        let (cfg_dir, _guard) =
            setup_isolated_host_env(&root, "xdevpool", device_id, "host-xdev-token");
        let _edge_env = ScopedEnv::apply(&[
            ("HERDR_EDGE_URL", Some(&edge_ws)),
            ("HERDR_WORKSTATION_ID", Some(device_id)),
            ("HERDR_LINK_TOKEN", Some("sec_host_pool_test")),
        ]);
        let config_path = cfg_dir.join("config.json");
        let mut cfg: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        cfg["edge"]["public_origin"] = json!(edge_origin);
        fs::write(&config_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
        rt_builder.worker_threads(2).enable_all();
        crate::test_env::configure_runtime_lock_inheritance(&mut rt_builder);
        let rt = rt_builder.build().unwrap();
        rt.block_on(async {
            let (bound_port_tx, bound_port_rx) = tokio::sync::oneshot::channel();
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let factory: LinkAttemptFactory = Box::new(|mut stop_rx, _status, _on_state| {
                Box::pin(async move {
                    wait_until_stopped(&mut stop_rx).await;
                    Ok(LinkExitKind::Stopped)
                })
            });
            let hooks = HostTestHooks {
                bound_port_tx: Some(bound_port_tx),
                status_tx: None,
                link_budget: None,
                link_attempt_factory: Some(factory),
                handover_probe: None,
                #[cfg(target_os = "macos")]
                precommit_action: None,
            };
            let host_handle = tokio::spawn(run_host_async_inner(
                0,
                crate::test_env::tui_backend_selection(),
                async move {
                    let _ = shutdown_rx.await;
                },
                Some(hooks),
            ));

            let port = match tokio::time::timeout(Duration::from_secs(10), bound_port_rx).await {
                Ok(Ok(port)) => port,
                other => {
                    let host_res = tokio::time::timeout(Duration::from_secs(5), host_handle).await;
                    panic!("bound_port_rx failed ({other:?}); host_handle={host_res:?}");
                }
            };

            // `start_lazy_link_task` populates `CrossDevicePoolSlot` from `link_config` + `edge.public_origin`.
            // Poll briefly via read-only `/capabilities` until `pool_ready == true`.
            let instance_label = crate::runtime_meta::runtime_instance_label();
            let mut pool_ready = false;
            for _ in 0..40 {
                let instance_label = instance_label.clone();
                let res = tokio::task::spawn_blocking(move || {
                    crate::cross_device_pool::DaemonCrossDeviceClient::probe_capabilities(
                        port,
                        "host-xdev-token",
                        &instance_label,
                        device_id,
                    )
                })
                .await
                .unwrap();
                if matches!(res, Ok(true)) {
                    pool_ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(pool_ready, "expected host CrossDevicePool to become ready");

            // Missing/wrong bearer token must be refused with 401 (mapped to Unavailable on probe).
            let instance_label_unauth = instance_label.clone();
            let unauth_res = tokio::task::spawn_blocking(move || {
                crate::cross_device_pool::DaemonCrossDeviceClient::probe_capabilities(
                    port,
                    "wrong-token",
                    &instance_label_unauth,
                    device_id,
                )
            })
            .await
            .unwrap();
            assert!(matches!(
                unauth_res,
                Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_))
            ));

            let instance_label_inv = instance_label.clone();
            let inv_res = tokio::task::spawn_blocking(move || {
                crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
                    port,
                    "host-xdev-token",
                    &instance_label_inv,
                    device_id,
                    false,
                )
            })
            .await
            .unwrap();
            match inv_res {
                Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => {
                    assert_ne!(err.code, "cross_device_pool_unavailable");
                }
                other => {
                    panic!("expected populated CrossDevicePool to attempt Edge call, got {other:?}")
                }
            }

            let instance_label_rpc = instance_label.clone();
            let rpc_res = tokio::task::spawn_blocking(move || {
                let req_id = json!("host-rpc-1");
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {
                        "name": "herdr_call",
                        "arguments": {
                            "device": peer_id,
                            "method": "herdr_mcp.terminal.send",
                            "client_request_id": "cr-host-1",
                            "params": { "target": "core:t1", "text": "hi" }
                        }
                    }
                });
                crate::cross_device_pool::DaemonCrossDeviceClient::dispatch_rpc(
                    port,
                    "host-xdev-token",
                    &instance_label_rpc,
                    device_id,
                    peer_id,
                    &req,
                    &req_id,
                    false,
                )
            })
            .await
            .unwrap();
            match rpc_res {
                Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => {
                    assert_ne!(err.code, "cross_device_pool_unavailable");
                }
                other => panic!(
                    "expected populated CrossDevicePool RPC to attempt Edge call, got {other:?}"
                ),
            }
            let _ = devices_calls.load(std::sync::atomic::Ordering::SeqCst);

            let _ = shutdown_tx.send(());
            let exit = tokio::time::timeout(Duration::from_secs(10), host_handle)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(exit, ExitCode::SUCCESS);
        });

        let _ = fs::remove_dir_all(&root);
    }
}
