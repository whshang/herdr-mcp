//! Single-host candidate mode (P1-1, isolated, no production cutover).
//!
//! Runs the four long-lived herdr-mcp subsystems inside one process:
//! 1. MCP HTTP candidate (`/health`, `/mcp`, loopback private tailnet routes,
//!    optional extension IPC) on a bounded Tokio runtime;
//! 2. Herdr dependency supervisor reconcile loop as a supervised task;
//! 3. Link daemon as a lazy supervised task (started only when Edge config
//!    exists; transient Link failures never restart MCP);
//! 4. In-process read-only TCC capability (`tcc_broker::dispatch_in_process_readonly`,
//!    reusing allowlist, path validation, and size caps; protected-root exec
//!    remains refused).
//!
//! Never mutates production LaunchAgents, `runtime/current`, TCC permissions,
//! or `~/.config/herdr-mcp`.

use crate::config::Config;
use crate::herdr_supervisor::{self, SupervisorTickSnapshot};
use crate::link::daemon::run_link_daemon_with_shutdown;
use crate::link::policy::LinkExitKind;
use crate::link::run::{load_link_config_for_host, probe_edge_contract_for_host};
use crate::link::telemetry as link_telemetry;
use crate::mcp_http::{self, PreparedCandidateServer};
use crate::paths::RuntimePaths;
use crate::runtime_adapter::{RuntimeBackend, RuntimeBackendSelection};
use crate::single_host::SubsystemHealthState;
use crate::tcc_broker::{self, InProcessTccGuard};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Bounded worker thread pool for the single-host candidate Tokio runtime
/// (P1-design §3 memory budget: avoid per-core default worker stacks).
const HOST_TOKIO_WORKER_THREADS: usize = 2;
const HOST_TOKIO_MAX_BLOCKING_THREADS: usize = 16;

/// Default bounded restart budget for supervised subsystem tasks.
pub(crate) const DEFAULT_TASK_RESTART_MAX: u32 = 5;
pub(crate) const DEFAULT_TASK_RESTART_WINDOW: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_TASK_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub(crate) const DEFAULT_TASK_BACKOFF_MAX: Duration = Duration::from_secs(30);

const LINK_SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);
const SUPERVISOR_SHUTDOWN_DRAIN: Duration = Duration::from_secs(3);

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
    /// Transient failure eligible for bounded task-level restart.
    Transient { reason: String },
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
    pub(crate) reason: Option<String>,
}

/// Live projection of all four single-host subsystems from one PID.
#[derive(Debug, Clone)]
pub(crate) struct HostRuntimeStatus {
    pub(crate) pid: u32,
    pub(crate) mcp: McpTaskStatus,
    pub(crate) link: LinkTaskStatus,
    pub(crate) supervisor: SupervisorTaskStatus,
}

impl HostRuntimeStatus {
    pub(crate) fn new(pid: u32) -> Self {
        Self {
            pid,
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
                reason: Some("supervisor_starting".to_owned()),
            },
        }
    }

    pub(crate) fn health_json(&self) -> Value {
        let (tcc_requests_total, tcc_requests_denied) = tcc_broker::in_process_tcc_stats();
        let tcc_active = tcc_broker::in_process_readonly_enabled();
        json!({
            "pid": self.pid,
            "mode": "single_host_candidate",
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
                    "reason": self.supervisor.reason,
                },
                "tcc": {
                    "state": SubsystemHealthState::Unknown,
                    "mode": "in_process_readonly",
                    "running": tcc_active,
                    "allowed_ops": tcc_broker::IN_PROCESS_READONLY_OPS,
                    "protected_exec_refused": true,
                    "requests_total": tcc_requests_total,
                    "requests_denied": tcc_requests_denied,
                    "reason": if tcc_active {
                        Some("in_process_readonly_active_tcc_unverified")
                    } else {
                        Some("in_process_readonly_inactive")
                    },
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

async fn run_host_async<F>(
    port: u16,
    runtime_backend: RuntimeBackendSelection,
    shutdown: F,
) -> Result<ExitCode, String>
where
    F: Future<Output = ()> + Send + 'static,
{
    let host_status = Arc::new(RwLock::new(HostRuntimeStatus::new(std::process::id())));
    let tcc_guard = InProcessTccGuard::activate();

    let prepared =
        mcp_http::prepare_candidate_server(port, runtime_backend, Some(host_status.clone()))
            .await?;

    let bound_address = prepared.bound_address;
    let bound_port = bound_address.port();
    let paths = prepared.paths.clone();
    let config = prepared.config.clone();
    let runtime_token = prepared.runtime_token.clone();
    let allow_spawn_herdr =
        should_allow_supervisor_spawn_herdr(&paths, prepared.runtime_backend.backend);

    update_status(&host_status, |status| {
        status.mcp.state = SubsystemHealthState::Ready;
        status.mcp.running = true;
        status.mcp.bound_port = Some(bound_port);
        status.mcp.reason = None;
    });

    let (supervisor_stop_tx, supervisor_stop_rx) = watch::channel(false);
    let supervisor_task = tokio::spawn(supervise_supervisor_task(
        paths.clone(),
        allow_spawn_herdr,
        host_status.clone(),
        supervisor_stop_rx,
    ));

    let (link_stop_tx, link_stop_rx) = watch::channel(false);
    let link_task = start_lazy_link_task(
        &paths,
        &config,
        bound_port,
        &runtime_token,
        host_status.clone(),
        link_stop_rx,
    );

    println!(
        "herdr-mcp host {} listening on http://{bound_address}/mcp (pid={})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );

    let mcp_result = serve_mcp_and_track(prepared, host_status.clone(), shutdown).await;

    // Ordered shutdown (P1-design §1): stop Link first, drop in-process TCC
    // guard, then stop Supervisor and wait bounded drain windows.
    let _ = link_stop_tx.send(true);
    if let Some(task) = link_task {
        await_bounded_task("link", task, LINK_SHUTDOWN_DRAIN).await;
    }

    drop(tcc_guard);

    let _ = supervisor_stop_tx.send(true);
    await_bounded_task("supervisor", supervisor_task, SUPERVISOR_SHUTDOWN_DRAIN).await;

    mcp_result?;
    Ok(ExitCode::SUCCESS)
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
    if backend == RuntimeBackend::HerdrCore {
        return false;
    }
    if paths.instance.is_named() {
        return std::env::var_os("HERDR_BIN").is_some();
    }
    true
}

fn start_lazy_link_task(
    paths: &RuntimePaths,
    config: &Config,
    bound_port: u16,
    runtime_token: &str,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: watch::Receiver<bool>,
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
            update_status(&host_status, |status| {
                status.link.configured = true;
                status.link.state = SubsystemHealthState::Degraded;
                status.link.running = true;
                status.link.transport_state = Some(link_telemetry::STATE_CONNECTING.to_owned());
                status.link.reason = Some("link_starting".to_owned());
            });
            Some(tokio::spawn(supervise_link_task(
                link_config,
                host_status,
                stop_rx,
            )))
        }
    }
}

async fn supervise_link_task(
    link_config: crate::link::daemon::LinkDaemonConfig,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: watch::Receiver<bool>,
) {
    let budget = RestartBudget::default_budget();
    let status_for_events = host_status.clone();
    run_supervised_task(
        "link",
        budget,
        stop_rx,
        move |attempt_stop_rx| {
            let cfg = link_config.clone();
            let status = host_status.clone();
            async move {
                let probe_cfg = cfg.clone();
                let probe_result =
                    tokio::task::spawn_blocking(move || probe_edge_contract_for_host(&probe_cfg))
                        .await;
                match probe_result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) if error.is_transport_unavailable() => {
                        return TaskAttemptOutcome::Transient {
                            reason: format!("edge_health_unreachable: {error}"),
                        };
                    }
                    Ok(Err(error)) => {
                        return TaskAttemptOutcome::Terminal {
                            reason: format!("edge_contract_rejected: {error}"),
                        };
                    }
                    Err(join_error) => {
                        return TaskAttemptOutcome::Transient {
                            reason: format!("edge_health_probe_panicked: {join_error}"),
                        };
                    }
                }

                let state_status = status.clone();
                let on_state: Arc<dyn Fn(&'static str) + Send + Sync> =
                    Arc::new(move |transport_state| {
                        update_status(&state_status, |host| {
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
                                    host.link.reason =
                                        Some("link_transport_reconnecting".to_owned());
                                }
                                _ => {
                                    host.link.state = SubsystemHealthState::Degraded;
                                    host.link.running = false;
                                    host.link.reason = Some("link_transport_offline".to_owned());
                                }
                            }
                        });
                    });

                let inner = tokio::spawn(run_link_daemon_with_shutdown(
                    cfg,
                    attempt_stop_rx,
                    Some(on_state),
                ));
                match inner.await {
                    Ok(Ok(LinkExitKind::Stopped)) => TaskAttemptOutcome::Stopped,
                    Ok(Ok(
                        kind @ (LinkExitKind::AuthRejected
                        | LinkExitKind::ContractRejected
                        | LinkExitKind::Superseded),
                    )) => TaskAttemptOutcome::Terminal {
                        reason: format!("link_exit_{}", kind.as_str()),
                    },
                    Ok(Ok(kind)) => TaskAttemptOutcome::Transient {
                        reason: format!("link_exit_{}", kind.as_str()),
                    },
                    Ok(Err(error)) => TaskAttemptOutcome::Transient { reason: error },
                    Err(join_error) => TaskAttemptOutcome::Transient {
                        reason: format!("link_task_panicked: {join_error}"),
                    },
                }
            }
        },
        move |event| {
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
                    host.link.state = SubsystemHealthState::Stopped;
                    host.link.running = false;
                    host.link.transport_state = Some(link_telemetry::STATE_OFFLINE.to_owned());
                    host.link.reason = Some(format!("restart_budget_exhausted: {reason}"));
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
        },
    )
    .await;
}

async fn supervise_supervisor_task(
    paths: RuntimePaths,
    allow_spawn_herdr: bool,
    host_status: Arc<RwLock<HostRuntimeStatus>>,
    stop_rx: watch::Receiver<bool>,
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
                    host.supervisor.state = SubsystemHealthState::Stopped;
                    host.supervisor.running = false;
                    host.supervisor.reason = Some(format!("restart_budget_exhausted: {reason}"));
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
    Terminal {
        reason: String,
    },
    Stopped,
}

/// Generic bounded-restart task supervisor loop.
///
/// Never propagates transient subsystem failures to sibling tasks or MCP.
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

#[cfg(test)]
mod tests {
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
            Command::Candidate { port: 19874 }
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
                "single_host_protected_root_exec_refused"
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
                "single_host_protected_root_exec_refused"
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
            TccAuthorizationState::Unknown
        );
        assert_eq!(state.subsystems.tcc.state, SubsystemHealthState::Unknown);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_host_failure_path_task_budget_and_readonly_tcc_refusal() {
        let _env_guard = crate::test_env::lock();

        // 1. CLI rejects invalid host subcommand / port 0.
        assert!(parse(["host", "stop"].into_iter().map(str::to_owned)).is_err());
        assert!(
            parse(
                ["host", "run", "--port", "0"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .is_err()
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
}
