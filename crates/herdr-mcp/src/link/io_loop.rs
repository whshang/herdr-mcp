//! Async composition loop for the staged Rust workstation Link.
//!
//! This layer owns only I/O orchestration: cancellable socket connection
//! attempts, timer delivery, action routing, and graceful stop/drain ordering.
//! Protocol, reconnect, close-code, heartbeat/silence, request settlement, and
//! generation-fencing policy remain in the lower staged kernels.
//!
//! CLI `herdr-mcp link run` and candidate daemon execute this loop via
//! [`super::daemon::run_link_daemon`].

use std::collections::VecDeque;
use std::future::{Future, pending};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::ladder::{
    DEFAULT_MAX_FAILURES_PER_ROUTE, TransportLadder, TransportRoute, TransportRouteKind,
};
use super::lifecycle::{ConnectionPhase, ReconnectSchedule};
use super::local_mcp::LinkRuntimeTransport;
use super::policy::LinkExitKind;
use super::proxy::ResolvedProxy;
use super::runner::{LinkRunnerCore, RunnerError};
use super::socket_driver::{
    ABNORMAL_CLOSE_CODE, LINK_SUBPROTOCOL, SocketAttemptHandle, SocketDriverConfig,
    SocketDriverError, WebSocketEvent, connect_socket_attempt_with_proxy, feed_socket_event,
};
use super::transport::{LinkTransportCore, SocketAttemptId, TransportAction, TransportError};
use crate::relay::protocol::RelayMessage;

pub(crate) const LINK_DEFAULT_DRAIN_MS: u64 = 5_000;
pub(crate) const LINK_DEFAULT_OFFLINE_RECYCLE_MS: u64 = 300_000;
const DIRECT_RECOVERY_PROBE_MS: u64 = 30_000;

#[derive(Clone)]
pub(crate) struct LinkIoConfig {
    pub edge_url: String,
    pub application_protocol: String,
    pub device_auth: crate::device_auth::DeviceAuthMaterial,
    pub device_name: Option<String>,
    pub socket: SocketDriverConfig,
    pub drain_ms: u64,
    pub offline_recycle_ms: u64,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub rng_sample: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub ladder: Option<TransportLadder>,
    /// 1.2 S0: where the daemon publishes transport telemetry. `None` in tests
    /// and any caller that does not own a config dir.
    pub telemetry_path: Option<std::path::PathBuf>,
    /// Optional in-process observer notified on every transport state transition
    /// (used by P1-1 single-host mode to project live Link health without
    /// polling disk).
    pub on_transport_state: Option<Arc<dyn Fn(&'static str) + Send + Sync>>,
    /// Ownership token held by this loop, every in-flight dial and every socket
    /// driver, so a Link owner lock is released only after the last transport of
    /// this loop is gone (`None` for an unmanaged `link run`).
    pub lifetime_guard: Option<Arc<dyn Send + Sync>>,
    /// Per-supervisor or process-wide semaphore bounding off-pool direct-recovery
    /// probes (`MAX_CONCURRENT_DIRECT_RECOVERY_PROBES`).
    pub direct_recovery_semaphore: Arc<tokio::sync::Semaphore>,
}

impl LinkIoConfig {
    pub(crate) fn new(edge_url: impl Into<String>, link_token: impl Into<String>) -> Self {
        #[cfg(test)]
        let direct_recovery_semaphore = new_direct_recovery_semaphore();
        #[cfg(not(test))]
        let direct_recovery_semaphore = global_direct_recovery_semaphore();
        Self {
            edge_url: edge_url.into(),
            application_protocol: LINK_SUBPROTOCOL.to_owned(),
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                link_token,
            ),
            device_name: None,
            socket: SocketDriverConfig::default(),
            drain_ms: LINK_DEFAULT_DRAIN_MS,
            offline_recycle_ms: LINK_DEFAULT_OFFLINE_RECYCLE_MS,
            now_ms: Arc::new(system_now_ms),
            rng_sample: Arc::new(system_rng_sample),
            ladder: None,
            telemetry_path: None,
            on_transport_state: None,
            lifetime_guard: None,
            direct_recovery_semaphore,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LinkIoError {
    Socket(SocketDriverError),
    Transport(TransportError),
    Runner(RunnerError),
    InternalEventChannelClosed,
    ProlongedOffline { threshold_ms: u64 },
}

impl From<SocketDriverError> for LinkIoError {
    fn from(value: SocketDriverError) -> Self {
        Self::Socket(value)
    }
}

impl From<TransportError> for LinkIoError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}

impl From<RunnerError> for LinkIoError {
    fn from(value: RunnerError) -> Self {
        Self::Runner(value)
    }
}

pub(crate) struct SocketConnectRequest {
    pub(crate) edge_url: String,
    pub(crate) application_protocol: String,
    pub(crate) device_auth: crate::device_auth::DeviceAuthMaterial,
    pub(crate) device_name: Option<String>,
    pub(crate) attempt_id: SocketAttemptId,
    pub(crate) config: SocketDriverConfig,
    pub(crate) proxy: Option<ResolvedProxy>,
    /// Ownership token that must outlive the socket this dial produces.
    pub(crate) lifetime_guard: Option<Arc<dyn Send + Sync>>,
}

pub(crate) trait LoopSocketHandle: Send + 'static {
    fn attempt_id(&self) -> SocketAttemptId;
    fn next_event(&mut self) -> impl Future<Output = Option<WebSocketEvent>> + Send;
    fn execute_action(
        &self,
        action: &TransportAction,
    ) -> impl Future<Output = Result<bool, SocketDriverError>> + Send;
    fn abort(&self);
}

impl LoopSocketHandle for SocketAttemptHandle {
    fn attempt_id(&self) -> SocketAttemptId {
        SocketAttemptHandle::attempt_id(self)
    }

    fn next_event(&mut self) -> impl Future<Output = Option<WebSocketEvent>> + Send {
        SocketAttemptHandle::next_event(self)
    }

    fn execute_action(
        &self,
        action: &TransportAction,
    ) -> impl Future<Output = Result<bool, SocketDriverError>> + Send {
        SocketAttemptHandle::execute_action(self, action)
    }

    fn abort(&self) {
        SocketAttemptHandle::abort(self);
    }
}

pub(crate) trait LoopSocketConnector: Send + Sync + 'static {
    type Handle: LoopSocketHandle;

    fn connect(
        &self,
        request: SocketConnectRequest,
    ) -> impl Future<Output = Result<Self::Handle, SocketDriverError>> + Send;
}

#[derive(Debug, Default)]
pub(crate) struct ProductionSocketConnector;

impl LoopSocketConnector for ProductionSocketConnector {
    type Handle = SocketAttemptHandle;

    async fn connect(
        &self,
        request: SocketConnectRequest,
    ) -> Result<Self::Handle, SocketDriverError> {
        connect_socket_attempt_with_proxy(
            &request.edge_url,
            &request.application_protocol,
            &request.device_auth,
            request.device_name.as_deref(),
            request.attempt_id,
            request.config,
            request.proxy.as_ref(),
            request.lifetime_guard.clone(),
        )
        .await
    }
}

/// Dial-time admission gate for an in-process host Link (P1-4C).
///
/// The gate is consulted on **every** socket dial, including the daemon's own
/// reconnects, so a reappearing legacy split Link owner is refused before any
/// Edge connection is opened. `None` keeps the ordinary production behavior.
#[derive(Clone)]
pub(crate) struct AdmissionGateConnector {
    admission: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
}

impl AdmissionGateConnector {
    pub(crate) fn new(admission: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>) -> Self {
        Self { admission }
    }
}

impl LoopSocketConnector for AdmissionGateConnector {
    type Handle = SocketAttemptHandle;

    async fn connect(
        &self,
        request: SocketConnectRequest,
    ) -> Result<Self::Handle, SocketDriverError> {
        if let Some(reason) = self.admission.as_ref().and_then(|admission| admission()) {
            return Err(SocketDriverError::AdmissionRefused(reason));
        }
        ProductionSocketConnector.connect(request).await
    }
}

enum LoopEvent<H> {
    ConnectCompleted {
        attempt_id: SocketAttemptId,
        result: Result<H, SocketDriverError>,
    },
    HandshakeTimeout {
        attempt_id: SocketAttemptId,
    },
    ReconnectElapsed {
        generation: u64,
        expected_attempt: u64,
    },
    OfflineRecycleElapsed {
        generation: u64,
    },
    DirectRecoveryCompleted {
        generation: u64,
        recovered: bool,
    },
    HeartbeatTick {
        generation: u64,
    },
    TransportPingTick {
        generation: u64,
    },
    SilenceTick {
        generation: u64,
    },
    DrainElapsed {
        generation: u64,
    },
}

enum SocketPoll {
    Event(WebSocketEvent),
    ChannelClosed(SocketAttemptId),
}

pub(crate) struct LinkIoLoop<T, C = ProductionSocketConnector>
where
    T: LinkRuntimeTransport,
    C: LoopSocketConnector,
{
    config: LinkIoConfig,
    core: LinkTransportCore,
    runner: LinkRunnerCore<T>,
    connector: Arc<C>,
    socket: Option<C::Handle>,
    connect_attempt: Option<SocketAttemptId>,
    connect_task: Option<JoinHandle<()>>,
    event_tx: mpsc::UnboundedSender<LoopEvent<C::Handle>>,
    event_rx: mpsc::UnboundedReceiver<LoopEvent<C::Handle>>,
    handshake_attempt: Option<SocketAttemptId>,
    handshake_timer: Option<JoinHandle<()>>,
    reconnect_generation: u64,
    reconnect_timer: Option<JoinHandle<()>>,
    offline_recycle_generation: u64,
    offline_recycle_timer: Option<JoinHandle<()>>,
    direct_recovery_generation: u64,
    direct_recovery_task: Option<JoinHandle<()>>,
    online_generation: u64,
    online_delays: Option<(Duration, Duration, Duration)>,
    heartbeat_timer: Option<JoinHandle<()>>,
    transport_ping_timer: Option<JoinHandle<()>>,
    silence_timer: Option<JoinHandle<()>>,
    drain_generation: u64,
    drain_timer: Option<JoinHandle<()>>,
    ladder: TransportLadder,
    attempt_pre_online: bool,
    // 1.2 S0: transport telemetry published for `link status` / `doctor`.
    telemetry: crate::link::telemetry::LinkTransportTelemetry,
    telemetry_path: Option<std::path::PathBuf>,
    stopping: bool,
    draining: bool,
}

impl<T> LinkIoLoop<T, ProductionSocketConnector>
where
    T: LinkRuntimeTransport,
{
    pub(crate) fn production(
        config: LinkIoConfig,
        core: LinkTransportCore,
        runner: LinkRunnerCore<T>,
    ) -> Self {
        Self::with_connector(config, core, runner, Arc::new(ProductionSocketConnector))
    }
}

impl<T, C> LinkIoLoop<T, C>
where
    T: LinkRuntimeTransport,
    C: LoopSocketConnector,
{
    pub(crate) fn with_connector(
        config: LinkIoConfig,
        core: LinkTransportCore,
        runner: LinkRunnerCore<T>,
        connector: Arc<C>,
    ) -> Self {
        let ladder = config.ladder.clone().unwrap_or_else(|| {
            let fallback_route = TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: config.edge_url.clone(),
                proxy: None,
                relay_id: None,
            };
            TransportLadder::new(vec![fallback_route], DEFAULT_MAX_FAILURES_PER_ROUTE)
                .expect("single route ladder is valid")
        });
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let telemetry_path = config.telemetry_path.clone();
        Self {
            config,
            core,
            runner,
            connector,
            telemetry: crate::link::telemetry::LinkTransportTelemetry::default(),
            telemetry_path,
            socket: None,
            connect_attempt: None,
            connect_task: None,
            event_tx,
            event_rx,
            handshake_attempt: None,
            handshake_timer: None,
            reconnect_generation: 0,
            reconnect_timer: None,
            offline_recycle_generation: 0,
            offline_recycle_timer: None,
            direct_recovery_generation: 0,
            direct_recovery_task: None,
            online_generation: 0,
            online_delays: None,
            heartbeat_timer: None,
            transport_ping_timer: None,
            silence_timer: None,
            drain_generation: 0,
            drain_timer: None,
            ladder,
            attempt_pre_online: true,
            stopping: false,
            draining: false,
        }
    }

    pub(crate) async fn run(
        mut self,
        mut stop_rx: watch::Receiver<bool>,
    ) -> Result<LinkExitKind, LinkIoError> {
        self.arm_offline_recycle();
        let start = self.core.start()?;
        if let Some(exit) = self.pump_actions(start).await? {
            return self.normalize_exit(exit);
        }

        loop {
            if self.draining
                && self.runner.active_requests() == 0
                && let Some(exit) = self.finish_stop().await?
            {
                return self.normalize_exit(exit);
            }

            if !self.stopping && *stop_rx.borrow() {
                if let Some(exit) = self.start_stop().await? {
                    return self.normalize_exit(exit);
                }
                continue;
            }

            let settlement_clock = Arc::clone(&self.config.now_ms);
            tokio::select! {
                changed = stop_rx.changed(), if !self.stopping => {
                    if (changed.is_err() || *stop_rx.borrow())
                        && let Some(exit) = self.start_stop().await?
                    {
                        return self.normalize_exit(exit);
                    }
                }
                socket_poll = next_socket_poll(&mut self.socket) => {
                    if let Some(exit) = self.handle_socket_poll(socket_poll).await? {
                        return self.normalize_exit(exit);
                    }
                }
                internal = self.event_rx.recv() => {
                    let internal = internal.ok_or(LinkIoError::InternalEventChannelClosed)?;
                    if let Some(exit) = self.handle_internal_event(internal).await? {
                        return self.normalize_exit(exit);
                    }
                }
                runtime = self.runner.next_runtime_actions_with_now(
                    &self.core,
                    move || settlement_clock(),
                ) => {
                    let actions = runtime?;
                    if let Some(exit) = self.pump_actions(actions).await? {
                        return self.normalize_exit(exit);
                    }
                }
            }
        }
    }

    fn now_ms(&self) -> i64 {
        (self.config.now_ms)()
    }

    /// 1.2 S0: publish the current transport counters. Publication is
    /// best-effort: a status-file write failure must never disturb the
    /// transport loop.
    fn publish_telemetry(&self) {
        if let Some(observer) = &self.config.on_transport_state {
            observer(self.telemetry.transport_state());
        }
        let Some(path) = self.telemetry_path.as_deref() else {
            return;
        };
        if let Err(error) = crate::link::telemetry::publish(path, &self.telemetry, self.now_ms()) {
            // Publication stays best-effort (it must never disturb the
            // transport loop), but it is never silent: a persistent failure
            // would freeze every counter. Only the config path and the OS
            // error are reported - no payload or credential content.
            eprintln!(
                "[herdr-link-daemon] warn transport-telemetry-publish-failed path={} error={error}",
                path.display()
            );
        }
    }

    fn rng_sample(&self) -> f64 {
        (self.config.rng_sample)()
    }

    async fn handle_socket_poll(
        &mut self,
        socket_poll: SocketPoll,
    ) -> Result<Option<LinkExitKind>, LinkIoError> {
        let (event, closed_attempt) = match socket_poll {
            SocketPoll::Event(event) => {
                let closed_attempt = match &event {
                    WebSocketEvent::Closed { attempt_id, .. } => Some(*attempt_id),
                    _ => None,
                };
                (event, closed_attempt)
            }
            SocketPoll::ChannelClosed(attempt_id) => (
                WebSocketEvent::Closed {
                    attempt_id,
                    code: ABNORMAL_CLOSE_CODE,
                    reason: "socket event channel closed".to_owned(),
                },
                Some(attempt_id),
            ),
        };

        if let Some(attempt_id) = closed_attempt
            && self.socket.as_ref().map(LoopSocketHandle::attempt_id) == Some(attempt_id)
        {
            self.socket.take();
        }

        let now_ms = self.now_ms();
        let hello = if matches!(event, WebSocketEvent::Opened { .. }) {
            // `hello_message` queries local `/mcp` (`server/discover` for dedupe
            // capabilities) with a bounded ~30s timeout; a permanently hung
            // local `/mcp` is recovered by the out-of-Tokio `herdr-mcp-watchdog`.
            match self.runner.hello_message(now_ms).await {
                RelayMessage::Hello(hello) => Some(hello),
                _ => unreachable!("hello_message always returns hello"),
            }
        } else {
            None
        };
        let rng_sample = self.rng_sample();
        let actions = feed_socket_event(&mut self.core, event, hello, now_ms, rng_sample)?;
        self.pump_actions(actions).await
    }

    async fn handle_internal_event(
        &mut self,
        event: LoopEvent<C::Handle>,
    ) -> Result<Option<LinkExitKind>, LinkIoError> {
        match event {
            LoopEvent::ConnectCompleted { attempt_id, result } => {
                if self.connect_attempt != Some(attempt_id) {
                    if let Ok(handle) = result {
                        handle.abort();
                    }
                    return Ok(None);
                }
                self.connect_task.take();
                self.connect_attempt = None;
                if self.core.active_attempt() != Some(attempt_id) {
                    if let Ok(handle) = result {
                        handle.abort();
                    }
                    return Ok(None);
                }
                match result {
                    Ok(handle) => {
                        self.socket = Some(handle);
                        Ok(None)
                    }
                    Err(_) => {
                        let actions = self.core.socket_connect_failed(
                            attempt_id,
                            self.now_ms(),
                            self.rng_sample(),
                        )?;
                        self.pump_actions(actions).await
                    }
                }
            }
            LoopEvent::HandshakeTimeout { attempt_id } => {
                if self.handshake_attempt != Some(attempt_id) {
                    return Ok(None);
                }
                self.handshake_attempt = None;
                self.handshake_timer.take();
                let actions =
                    self.core
                        .handshake_timed_out(attempt_id, self.now_ms(), self.rng_sample())?;
                self.pump_actions(actions).await
            }
            LoopEvent::ReconnectElapsed {
                generation,
                expected_attempt,
            } => {
                if generation != self.reconnect_generation {
                    return Ok(None);
                }
                self.reconnect_timer.take();
                let actions = self.core.reconnect_wait_elapsed(expected_attempt)?;
                self.pump_actions(actions).await
            }
            LoopEvent::OfflineRecycleElapsed { generation } => {
                if generation != self.offline_recycle_generation || self.stopping {
                    return Ok(None);
                }
                self.offline_recycle_timer.take();
                if self.core.phase() == ConnectionPhase::Online {
                    return Ok(None);
                }
                Err(LinkIoError::ProlongedOffline {
                    threshold_ms: self.config.offline_recycle_ms,
                })
            }
            LoopEvent::DirectRecoveryCompleted {
                generation,
                recovered,
            } => {
                if generation != self.direct_recovery_generation || self.stopping {
                    return Ok(None);
                }
                self.direct_recovery_task.take();
                if self.core.phase() != ConnectionPhase::Online {
                    if recovered {
                        self.ladder.arm_direct_workers_dev_recovery();
                    }
                    return Ok(None);
                }
                if self.ladder.current_route().kind != TransportRouteKind::SharedRelay {
                    return Ok(None);
                }
                if !recovered || self.runner.active_requests() > 0 {
                    self.arm_direct_recovery();
                    return Ok(None);
                }
                if !self.ladder.arm_direct_workers_dev_recovery() {
                    return Ok(None);
                }
                let Some(socket) = self.socket.take() else {
                    self.arm_direct_recovery();
                    return Ok(None);
                };
                let attempt_id = socket.attempt_id();
                socket.abort();
                let actions = self.core.socket_closed(
                    attempt_id,
                    ABNORMAL_CLOSE_CODE,
                    "direct workers.dev route recovered",
                    self.now_ms(),
                    self.rng_sample(),
                )?;
                self.pump_actions(actions).await
            }
            LoopEvent::HeartbeatTick { generation } => {
                if generation != self.online_generation || self.online_delays.is_none() {
                    return Ok(None);
                }
                self.heartbeat_timer.take();
                let actions = self.core.heartbeat_tick();
                let exit = self.pump_actions(actions).await?;
                if exit.is_none()
                    && self.telemetry.transport_state() == crate::link::telemetry::STATE_ONLINE
                {
                    self.publish_telemetry();
                }
                if exit.is_none()
                    && generation == self.online_generation
                    && let Some((_, heartbeat_delay, _)) = self.online_delays
                {
                    self.arm_heartbeat(generation, heartbeat_delay);
                }
                Ok(exit)
            }
            LoopEvent::TransportPingTick { generation } => {
                if generation != self.online_generation || self.online_delays.is_none() {
                    return Ok(None);
                }
                self.transport_ping_timer.take();
                let actions = self.core.transport_ping_tick();
                let exit = self.pump_actions(actions).await?;
                if exit.is_none()
                    && generation == self.online_generation
                    && let Some((transport_ping_delay, _, _)) = self.online_delays
                {
                    self.arm_transport_ping(generation, transport_ping_delay);
                }
                Ok(exit)
            }
            LoopEvent::SilenceTick { generation } => {
                if generation != self.online_generation || self.online_delays.is_none() {
                    return Ok(None);
                }
                self.silence_timer.take();
                let actions = self.core.silence_tick(self.now_ms());
                let exit = self.pump_actions(actions).await?;
                if exit.is_none()
                    && generation == self.online_generation
                    && let Some((_, _, silence_delay)) = self.online_delays
                {
                    self.arm_silence(generation, silence_delay);
                }
                Ok(exit)
            }
            LoopEvent::DrainElapsed { generation } => {
                if generation != self.drain_generation || !self.draining {
                    return Ok(None);
                }
                self.drain_timer.take();
                self.draining = false;
                self.finish_stop().await
            }
        }
    }

    async fn start_stop(&mut self) -> Result<Option<LinkExitKind>, LinkIoError> {
        if self.stopping {
            return Ok(None);
        }
        self.stopping = true;
        self.runner.mark_stopping();
        self.stop_online_timers();

        let can_drain = self.core.phase() == ConnectionPhase::Online
            && self.socket.is_some()
            && self.runner.active_requests() > 0
            && self.config.drain_ms > 0;
        if can_drain {
            self.draining = true;
            self.arm_drain(Duration::from_millis(self.config.drain_ms));
            return Ok(None);
        }
        self.finish_stop().await
    }

    async fn finish_stop(&mut self) -> Result<Option<LinkExitKind>, LinkIoError> {
        self.draining = false;
        self.cancel_drain();
        self.stop_online_timers();

        let now_ms = self.now_ms();
        let mut actions = self.core.request_close()?;
        // Match Node close ordering: initiate close first, then settle any
        // leftover request locally. Any resulting frame send is best-effort.
        let leftovers = self.runner.reject_pending(now_ms)?;
        for message in leftovers {
            actions.extend(self.core.send_outbound(message)?);
        }
        self.pump_actions(actions).await
    }

    fn normalize_exit(&mut self, exit: LinkExitKind) -> Result<LinkExitKind, LinkIoError> {
        if !self.stopping {
            return Ok(exit);
        }
        // Node suppresses a concurrent socket/fatal outcome once close() has
        // marked the link stopped. Ensure local request/fence state is also
        // released before returning that graceful outcome.
        let _ = self.runner.reject_pending(self.now_ms())?;
        Ok(LinkExitKind::Stopped)
    }

    async fn pump_actions(
        &mut self,
        actions: Vec<TransportAction>,
    ) -> Result<Option<LinkExitKind>, LinkIoError> {
        let routed = self
            .runner
            .route_transport_actions(&self.core, actions, self.now_ms())
            .await?;
        let mut queue = VecDeque::from(routed);
        let mut exit = None;

        while let Some(action) = queue.pop_front() {
            match action {
                TransportAction::OpenSocket { attempt_id } => {
                    self.spawn_connect(attempt_id);
                }
                action @ (TransportAction::SendFrame { .. }
                | TransportAction::CloseSocket { .. }
                | TransportAction::TerminateSocket { .. }) => {
                    let generated = self.execute_socket_action(&action).await?;
                    queue.extend(generated);
                }
                TransportAction::TransportPingDue { .. } => {
                    let generated = self.execute_socket_action(&action).await?;
                    queue.extend(generated);
                }
                TransportAction::ArmHandshakeTimeout {
                    attempt_id,
                    delay_ms,
                } => self.arm_handshake(attempt_id, duration_from_i64_ms(delay_ms)),
                TransportAction::CancelHandshakeTimeout { attempt_id } => {
                    self.cancel_handshake(attempt_id);
                }
                TransportAction::ScheduleReconnect(schedule) => {
                    if self.attempt_pre_online {
                        self.attempt_pre_online = false;
                        self.ladder.record_failure();
                    }
                    // 1.2 S0: a retry is pending; the counters stay monotonic.
                    self.telemetry.record_connecting();
                    self.publish_telemetry();
                    if !self.stopping {
                        self.arm_reconnect(schedule);
                    }
                }
                TransportAction::CancelReconnectWait => self.cancel_reconnect(),
                TransportAction::StartOnlineTimers {
                    transport_ping_ms,
                    heartbeat_ms,
                    silence_check_ms,
                } => self.start_online_timers(transport_ping_ms, heartbeat_ms, silence_check_ms),
                TransportAction::StopOnlineTimers => self.stop_online_timers(),
                TransportAction::OversizedInbound {
                    request_id: Some(request_id),
                    size_bytes,
                    max_bytes,
                    ..
                } => {
                    let message = self.runner.oversized_inbound_error(
                        request_id,
                        size_bytes,
                        max_bytes,
                        self.now_ms(),
                    );
                    queue.extend(self.core.send_outbound(message)?);
                }
                TransportAction::OversizedInbound {
                    request_id: None, ..
                }
                | TransportAction::InboundRejected { .. }
                | TransportAction::SocketErrorObserved { .. } => {}
                TransportAction::Online { .. } => {
                    self.attempt_pre_online = false;
                    self.cancel_offline_recycle();
                    self.ladder.record_success();
                    // 1.2 S0: count one reconnect per completed outage.
                    self.telemetry.record_online(self.now_ms());
                    self.publish_telemetry();
                    if self.ladder.current_route().kind == TransportRouteKind::SharedRelay {
                        self.arm_direct_recovery();
                    } else {
                        self.cancel_direct_recovery();
                    }
                }
                TransportAction::Disconnected { .. } => {
                    self.attempt_pre_online = false;
                    self.cancel_direct_recovery();
                    self.telemetry.record_disconnected(self.now_ms());
                    self.publish_telemetry();
                    self.arm_offline_recycle();
                }
                TransportAction::HeartbeatDue { .. } | TransportAction::Inbound { .. } => {
                    unreachable!("runner routes higher-layer transport actions before the I/O pump")
                }
                TransportAction::Exit(kind) => {
                    // 1.2 S0: the daemon is leaving; no retry is pending.
                    self.telemetry.record_offline();
                    self.publish_telemetry();
                    if exit.is_none() {
                        exit = Some(kind);
                    }
                }
            }
        }
        Ok(exit)
    }

    fn spawn_connect(&mut self, attempt_id: SocketAttemptId) {
        self.abort_connect();
        if let Some(socket) = self.socket.take() {
            socket.abort();
        }
        self.attempt_pre_online = true;
        let current_route = self.ladder.current_route().clone();
        let request = SocketConnectRequest {
            edge_url: current_route.endpoint_url,
            application_protocol: self.config.application_protocol.clone(),
            device_auth: self.config.device_auth.clone(),
            device_name: self.config.device_name.clone(),
            attempt_id,
            config: self.config.socket,
            proxy: current_route.proxy,
            lifetime_guard: self.config.lifetime_guard.clone(),
        };
        let connector = Arc::clone(&self.connector);
        let event_tx = self.event_tx.clone();
        self.connect_attempt = Some(attempt_id);
        // The dial itself holds the ownership token: an in-flight handshake must
        // keep the owner lock taken even if this loop is cancelled meanwhile.
        let dial_guard = self.config.lifetime_guard.clone();
        self.connect_task = Some(tokio::spawn(async move {
            let _dial_guard = dial_guard;
            let result = connector.connect(request).await;
            let _ = event_tx.send(LoopEvent::ConnectCompleted { attempt_id, result });
        }));
    }

    async fn execute_socket_action(
        &mut self,
        action: &TransportAction,
    ) -> Result<Vec<TransportAction>, LinkIoError> {
        let Some(attempt_id) = socket_action_attempt(action) else {
            return Ok(Vec::new());
        };

        if self.socket.as_ref().map(LoopSocketHandle::attempt_id) == Some(attempt_id) {
            let result = self
                .socket
                .as_ref()
                .expect("socket id checked")
                .execute_action(action)
                .await;
            match result {
                Ok(_) => return Ok(Vec::new()),
                Err(_) => {
                    if let Some(socket) = self.socket.take() {
                        socket.abort();
                    }
                    return Ok(self.core.socket_closed(
                        attempt_id,
                        ABNORMAL_CLOSE_CODE,
                        "socket command channel failed",
                        self.now_ms(),
                        self.rng_sample(),
                    )?);
                }
            }
        }

        if self.connect_attempt == Some(attempt_id)
            && matches!(
                action,
                TransportAction::CloseSocket { .. } | TransportAction::TerminateSocket { .. }
            )
        {
            self.abort_connect();
            return Ok(self.core.socket_closed(
                attempt_id,
                ABNORMAL_CLOSE_CODE,
                "connect attempt aborted",
                self.now_ms(),
                self.rng_sample(),
            )?);
        }
        Ok(Vec::new())
    }

    fn arm_handshake(&mut self, attempt_id: SocketAttemptId, delay: Duration) {
        abort_task(&mut self.handshake_timer);
        self.handshake_attempt = Some(attempt_id);
        let event_tx = self.event_tx.clone();
        self.handshake_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::HandshakeTimeout { attempt_id });
        }));
    }

    fn cancel_handshake(&mut self, attempt_id: SocketAttemptId) {
        if self.handshake_attempt == Some(attempt_id) {
            self.handshake_attempt = None;
            abort_task(&mut self.handshake_timer);
        }
    }

    fn arm_reconnect(&mut self, schedule: ReconnectSchedule) {
        self.cancel_reconnect();
        self.reconnect_generation = self.reconnect_generation.saturating_add(1);
        let generation = self.reconnect_generation;
        let expected_attempt = schedule.attempt;
        let event_tx = self.event_tx.clone();
        let delay = duration_from_f64_ms(schedule.delay_ms);
        self.reconnect_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::ReconnectElapsed {
                generation,
                expected_attempt,
            });
        }));
    }

    fn cancel_reconnect(&mut self) {
        self.reconnect_generation = self.reconnect_generation.saturating_add(1);
        abort_task(&mut self.reconnect_timer);
    }

    fn arm_offline_recycle(&mut self) {
        if self.config.offline_recycle_ms == 0 || self.offline_recycle_timer.is_some() {
            return;
        }
        self.offline_recycle_generation = self.offline_recycle_generation.saturating_add(1);
        let generation = self.offline_recycle_generation;
        let delay = Duration::from_millis(self.config.offline_recycle_ms);
        let event_tx = self.event_tx.clone();
        self.offline_recycle_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::OfflineRecycleElapsed { generation });
        }));
    }

    fn cancel_offline_recycle(&mut self) {
        self.offline_recycle_generation = self.offline_recycle_generation.saturating_add(1);
        abort_task(&mut self.offline_recycle_timer);
    }

    fn arm_direct_recovery(&mut self) {
        self.cancel_direct_recovery();
        let Some(endpoint) = self
            .ladder
            .routes()
            .iter()
            .find(|route| route.kind == TransportRouteKind::DirectWorkersDev)
            .map(|route| route.endpoint_url.clone())
        else {
            return;
        };
        self.direct_recovery_generation = self.direct_recovery_generation.saturating_add(1);
        let generation = self.direct_recovery_generation;
        let event_tx = self.event_tx.clone();
        let semaphore = Arc::clone(&self.config.direct_recovery_semaphore);
        self.direct_recovery_task = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(DIRECT_RECOVERY_PROBE_MS)).await;
            let recovered = run_direct_recovery_probe_off_pool(endpoint, semaphore).await;
            let _ = event_tx.send(LoopEvent::DirectRecoveryCompleted {
                generation,
                recovered,
            });
        }));
    }

    fn cancel_direct_recovery(&mut self) {
        self.direct_recovery_generation = self.direct_recovery_generation.saturating_add(1);
        abort_task(&mut self.direct_recovery_task);
    }

    fn start_online_timers(
        &mut self,
        transport_ping_ms: i64,
        heartbeat_ms: i64,
        silence_check_ms: f64,
    ) {
        self.stop_online_timers();
        self.online_generation = self.online_generation.saturating_add(1);
        let generation = self.online_generation;
        let transport_ping_delay = duration_from_i64_ms(transport_ping_ms);
        let heartbeat_delay = duration_from_i64_ms(heartbeat_ms);
        let silence_delay = duration_from_f64_ms(silence_check_ms);
        self.online_delays = Some((transport_ping_delay, heartbeat_delay, silence_delay));
        self.arm_transport_ping(generation, transport_ping_delay);
        self.arm_heartbeat(generation, heartbeat_delay);
        self.arm_silence(generation, silence_delay);
    }

    fn stop_online_timers(&mut self) {
        self.online_generation = self.online_generation.saturating_add(1);
        self.online_delays = None;
        abort_task(&mut self.heartbeat_timer);
        abort_task(&mut self.transport_ping_timer);
        abort_task(&mut self.silence_timer);
    }

    fn arm_transport_ping(&mut self, generation: u64, delay: Duration) {
        abort_task(&mut self.transport_ping_timer);
        let event_tx = self.event_tx.clone();
        self.transport_ping_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::TransportPingTick { generation });
        }));
    }

    fn arm_heartbeat(&mut self, generation: u64, delay: Duration) {
        abort_task(&mut self.heartbeat_timer);
        let event_tx = self.event_tx.clone();
        self.heartbeat_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::HeartbeatTick { generation });
        }));
    }

    fn arm_silence(&mut self, generation: u64, delay: Duration) {
        abort_task(&mut self.silence_timer);
        let event_tx = self.event_tx.clone();
        self.silence_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::SilenceTick { generation });
        }));
    }

    fn arm_drain(&mut self, delay: Duration) {
        self.cancel_drain();
        self.drain_generation = self.drain_generation.saturating_add(1);
        let generation = self.drain_generation;
        let event_tx = self.event_tx.clone();
        self.drain_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = event_tx.send(LoopEvent::DrainElapsed { generation });
        }));
    }

    fn cancel_drain(&mut self) {
        self.drain_generation = self.drain_generation.saturating_add(1);
        abort_task(&mut self.drain_timer);
    }

    fn abort_connect(&mut self) {
        self.connect_attempt = None;
        abort_task(&mut self.connect_task);
    }
}

impl<T, C> Drop for LinkIoLoop<T, C>
where
    T: LinkRuntimeTransport,
    C: LoopSocketConnector,
{
    fn drop(&mut self) {
        self.abort_connect();
        if let Some(socket) = self.socket.take() {
            socket.abort();
        }
        abort_task(&mut self.handshake_timer);
        abort_task(&mut self.reconnect_timer);
        abort_task(&mut self.offline_recycle_timer);
        abort_task(&mut self.direct_recovery_task);
        abort_task(&mut self.heartbeat_timer);
        abort_task(&mut self.transport_ping_timer);
        abort_task(&mut self.silence_timer);
        abort_task(&mut self.drain_timer);
    }
}

async fn next_socket_poll<H: LoopSocketHandle>(socket: &mut Option<H>) -> SocketPoll {
    let Some(socket) = socket.as_mut() else {
        return pending::<SocketPoll>().await;
    };
    let attempt_id = socket.attempt_id();
    match socket.next_event().await {
        Some(event) => SocketPoll::Event(event),
        None => SocketPoll::ChannelClosed(attempt_id),
    }
}

fn socket_action_attempt(action: &TransportAction) -> Option<SocketAttemptId> {
    match action {
        TransportAction::SendFrame { attempt_id, .. }
        | TransportAction::TransportPingDue { attempt_id }
        | TransportAction::CloseSocket { attempt_id, .. }
        | TransportAction::TerminateSocket { attempt_id } => Some(*attempt_id),
        _ => None,
    }
}

fn abort_task(task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

fn duration_from_i64_ms(value: i64) -> Duration {
    Duration::from_millis(value.max(0) as u64)
}

fn duration_from_f64_ms(value: f64) -> Duration {
    let value = if value.is_finite() && value > 0.0 {
        value.ceil()
    } else {
        0.0
    };
    Duration::from_millis(value.min(u64::MAX as f64) as u64)
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn system_rng_sample() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| f64::from(value.subsec_nanos()) / 1_000_000_000.0)
        .unwrap_or(0.5)
}

const MAX_CONCURRENT_DIRECT_RECOVERY_PROBES: usize = 1;

pub(crate) fn new_direct_recovery_semaphore() -> Arc<tokio::sync::Semaphore> {
    Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_DIRECT_RECOVERY_PROBES,
    ))
}

pub(crate) fn global_direct_recovery_semaphore() -> Arc<tokio::sync::Semaphore> {
    static GLOBAL: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(new_direct_recovery_semaphore))
}

async fn run_direct_recovery_probe_off_pool(
    endpoint: String,
    semaphore: Arc<tokio::sync::Semaphore>,
) -> bool {
    run_direct_recovery_probe_off_pool_with_probe(endpoint, semaphore, |endpoint| {
        crate::worker_bootstrap::probe_workers_dev_direct(endpoint).unwrap_or(false)
    })
    .await
}

async fn run_direct_recovery_probe_off_pool_with_probe<F>(
    endpoint: String,
    semaphore: Arc<tokio::sync::Semaphore>,
    probe_fn: F,
) -> bool
where
    F: FnOnce(&str) -> bool + Send + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return false;
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if std::thread::Builder::new()
        .name("herdr-link-direct-probe".to_owned())
        .spawn(move || {
            let _permit = permit;
            let ok = probe_fn(&endpoint);
            let _ = tx.send(ok);
        })
        .is_err()
    {
        return false;
    }
    rx.await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Map, Number, json};
    use tokio::sync::{Notify, Semaphore, mpsc, watch};
    use tokio::task::JoinHandle;

    use super::{
        DEFAULT_MAX_FAILURES_PER_ROUTE, LINK_DEFAULT_OFFLINE_RECYCLE_MS, LinkIoConfig, LinkIoError,
        LinkIoLoop, LoopSocketConnector, LoopSocketHandle, SocketConnectRequest, TransportLadder,
        TransportRoute, TransportRouteKind,
    };
    use crate::link::backoff::{BackoffOptions, ExponentialBackoff};
    use crate::link::local_mcp::{LinkRuntimeTransport, RuntimeHealth, RuntimeToolResult};
    use crate::link::policy::{LinkExitKind, WS_CLOSE_NORMAL, WS_CLOSE_SUPERSEDED};
    use crate::link::request_core::RuntimeRequest;
    use crate::link::runner::{LinkRunnerCore, RunnerConfig};
    use crate::link::socket_driver::{
        ABNORMAL_CLOSE_CODE, DEFAULT_CONNECT_TIMEOUT_MS, LINK_SUBPROTOCOL, SocketDriverConfig,
        SocketDriverError, WebSocketCommand, WebSocketEvent, command_for_action,
    };
    use crate::link::transport::{
        LINK_DEFAULT_TRANSPORT_PING_MS, LinkTransportCore, SocketAttemptId, TransportAction,
        TransportConfig,
    };
    use crate::relay::protocol::{
        DeliveryState, HelloAckMessage, HelloAckOutcome, RelayEnvelope, RelayMessage,
        RuntimeContractInfo, StatusFields, StatusMessage, ToolRequestMessage,
    };
    use crate::relay::wire::{decode_relay_frame, encode_relay_message};

    #[derive(Clone, Copy)]
    enum ConnectPlan {
        Success(Duration),
        Fail(Duration),
    }

    struct FakeSocketControl {
        attempt_id: SocketAttemptId,
        event_tx: mpsc::UnboundedSender<WebSocketEvent>,
        command_rx: mpsc::UnboundedReceiver<WebSocketCommand>,
        aborted: Arc<AtomicBool>,
    }

    struct FakeSocketHandle {
        attempt_id: SocketAttemptId,
        event_rx: mpsc::UnboundedReceiver<WebSocketEvent>,
        command_tx: mpsc::UnboundedSender<WebSocketCommand>,
        aborted: Arc<AtomicBool>,
        refuse_commands: Arc<AtomicBool>,
    }

    impl LoopSocketHandle for FakeSocketHandle {
        fn attempt_id(&self) -> SocketAttemptId {
            self.attempt_id
        }

        async fn next_event(&mut self) -> Option<WebSocketEvent> {
            self.event_rx.recv().await
        }

        async fn execute_action(
            &self,
            action: &TransportAction,
        ) -> Result<bool, SocketDriverError> {
            let Some(command) = command_for_action(action) else {
                return Ok(false);
            };
            if command.attempt_id() != self.attempt_id {
                return Ok(false);
            }
            if self.refuse_commands.load(Ordering::Acquire) {
                return Err(SocketDriverError::CommandChannelFull);
            }
            self.command_tx
                .send(command)
                .map_err(|_| SocketDriverError::CommandChannelClosed)?;
            Ok(true)
        }

        fn abort(&self) {
            self.aborted.store(true, Ordering::Release);
        }
    }

    struct FakeConnector {
        plans: Mutex<VecDeque<ConnectPlan>>,
        attempts: Mutex<Vec<SocketAttemptId>>,
        requested_urls: Mutex<Vec<String>>,
        control_tx: mpsc::UnboundedSender<FakeSocketControl>,
        refuse_commands: Arc<AtomicBool>,
    }

    impl FakeConnector {
        fn new(
            plans: impl IntoIterator<Item = ConnectPlan>,
        ) -> (Arc<Self>, mpsc::UnboundedReceiver<FakeSocketControl>) {
            let (control_tx, control_rx) = mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    plans: Mutex::new(plans.into_iter().collect()),
                    attempts: Mutex::new(Vec::new()),
                    requested_urls: Mutex::new(Vec::new()),
                    control_tx,
                    refuse_commands: Arc::new(AtomicBool::new(false)),
                }),
                control_rx,
            )
        }

        fn refuse_further_commands(&self) {
            self.refuse_commands.store(true, Ordering::Release);
        }

        fn allow_commands(&self) {
            self.refuse_commands.store(false, Ordering::Release);
        }

        fn attempts(&self) -> Vec<SocketAttemptId> {
            self.attempts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn requested_urls(&self) -> Vec<String> {
            self.requested_urls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl LoopSocketConnector for FakeConnector {
        type Handle = FakeSocketHandle;

        fn connect(
            &self,
            request: SocketConnectRequest,
        ) -> impl std::future::Future<Output = Result<Self::Handle, SocketDriverError>> + Send
        {
            self.attempts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.attempt_id);
            self.requested_urls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.edge_url.clone());
            let plan = self
                .plans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or(ConnectPlan::Success(Duration::ZERO));
            let control_tx = self.control_tx.clone();
            let refuse_commands = Arc::clone(&self.refuse_commands);
            async move {
                let delay = match plan {
                    ConnectPlan::Success(delay) | ConnectPlan::Fail(delay) => delay,
                };
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if matches!(plan, ConnectPlan::Fail(_)) {
                    return Err(SocketDriverError::ConnectFailed);
                }
                let (event_tx, event_rx) = mpsc::unbounded_channel();
                let (command_tx, command_rx) = mpsc::unbounded_channel();
                let aborted = Arc::new(AtomicBool::new(false));
                control_tx
                    .send(FakeSocketControl {
                        attempt_id: request.attempt_id,
                        event_tx,
                        command_rx,
                        aborted: Arc::clone(&aborted),
                    })
                    .map_err(|_| SocketDriverError::CommandChannelClosed)?;
                Ok(FakeSocketHandle {
                    attempt_id: request.attempt_id,
                    event_rx,
                    command_tx,
                    aborted,
                    refuse_commands,
                })
            }
        }
    }

    struct MockRuntime {
        result: RuntimeToolResult,
        gate: Option<Arc<Notify>>,
        started: Option<Arc<Semaphore>>,
        health_gate: Option<Arc<Notify>>,
        health_started: Option<Arc<Notify>>,
    }

    impl MockRuntime {
        fn immediate(result: RuntimeToolResult) -> Self {
            Self {
                result,
                gate: None,
                started: None,
                health_gate: None,
                health_started: None,
            }
        }

        fn blocked(result: RuntimeToolResult, gate: Arc<Notify>, started: Arc<Semaphore>) -> Self {
            Self {
                result,
                gate: Some(gate),
                started: Some(started),
                health_gate: None,
                health_started: None,
            }
        }

        fn blocked_health(health_gate: Arc<Notify>, health_started: Arc<Notify>) -> Self {
            Self {
                result: RuntimeToolResult::Success { result: None },
                gate: None,
                started: None,
                health_gate: Some(health_gate),
                health_started: Some(health_started),
            }
        }
    }

    impl LinkRuntimeTransport for MockRuntime {
        fn name(&self) -> &str {
            "mock-runtime"
        }

        fn runtime_info(&self) -> RuntimeContractInfo {
            RuntimeContractInfo {
                runtime_version: "test".to_owned(),
                runtime_commit: None,
                runtime_generation: Some("gen-a".to_owned()),
                contract_epoch: Number::from(2),
                contract_hash: Some(format!("sha256:{}", "a".repeat(64))),
                herdr_version: None,
                herdr_protocol: None,
            }
        }

        async fn dispatch_request(&self, _request: RuntimeRequest) -> RuntimeToolResult {
            if let Some(started) = &self.started {
                started.add_permits(1);
            }
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            self.result.clone()
        }

        async fn cancel_request(&self, _request_id: &str, _reason: &str) {}

        async fn get_health(&self) -> RuntimeHealth {
            if let Some(started) = &self.health_started {
                started.notify_waiters();
            }
            if let Some(gate) = &self.health_gate {
                gate.notified().await;
            }
            RuntimeHealth {
                healthy: true,
                details: None,
            }
        }
    }

    fn make_core(
        heartbeat_ms: i64,
        handshake_timeout_ms: i64,
        max_silence_ms: i64,
        max_frame_bytes: usize,
        max_reconnect_attempts: Option<u64>,
    ) -> LinkTransportCore {
        let backoff = ExponentialBackoff::new(BackoffOptions {
            base_ms: Some(5.0),
            max_ms: Some(5.0),
            factor: Some(1.0),
            jitter: Some(0.0),
        });
        LinkTransportCore::new(
            "ws1",
            max_reconnect_attempts,
            backoff,
            TransportConfig {
                transport_ping_ms: LINK_DEFAULT_TRANSPORT_PING_MS,
                heartbeat_ms,
                handshake_timeout_ms,
                max_frame_bytes,
                max_silence_ms,
            },
        )
    }

    fn make_runner(runtime: Arc<MockRuntime>) -> LinkRunnerCore<MockRuntime> {
        let mut config = RunnerConfig::new("ws1", "boot1", 0);
        config.request_timeout_ms = 5_000;
        config.max_pending = 8;
        LinkRunnerCore::new(config, runtime)
    }

    fn io_config(drain_ms: u64) -> LinkIoConfig {
        let started = Instant::now();
        LinkIoConfig {
            edge_url: "wss://edge.test/link".to_owned(),
            application_protocol: LINK_SUBPROTOCOL.to_owned(),
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "test-link-token",
            ),
            device_name: None,
            socket: Default::default(),
            drain_ms,
            offline_recycle_ms: LINK_DEFAULT_OFFLINE_RECYCLE_MS,
            now_ms: Arc::new(move || {
                10_000_i64.saturating_add(started.elapsed().as_millis() as i64)
            }),
            rng_sample: Arc::new(|| 0.0),
            ladder: None,
            telemetry_path: None,
            on_transport_state: None,
            lifetime_guard: None,
            direct_recovery_semaphore: super::new_direct_recovery_semaphore(),
        }
    }

    /// Bounded wait for the daemon-published telemetry document. The loop
    /// publishes synchronously inside its action handler, so this only bridges
    /// the scheduler hand-off; it never depends on a fixed long sleep.
    async fn wait_for_telemetry(
        path: &std::path::Path,
        predicate: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        for _ in 0..400 {
            if let Some(document) = crate::link::telemetry::read(path)
                && predicate(&document)
            {
                return document;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "telemetry never satisfied the predicate: {:?}",
            crate::link::telemetry::read(path)
        );
    }

    async fn next_control(
        controls: &mut mpsc::UnboundedReceiver<FakeSocketControl>,
    ) -> FakeSocketControl {
        tokio::time::timeout(Duration::from_secs(1), controls.recv())
            .await
            .expect("connector control timeout")
            .expect("connector control closed")
    }

    async fn next_command(control: &mut FakeSocketControl) -> WebSocketCommand {
        tokio::time::timeout(Duration::from_secs(1), control.command_rx.recv())
            .await
            .expect("socket command timeout")
            .expect("socket command channel closed")
    }

    fn send_open(control: &FakeSocketControl) {
        control
            .event_tx
            .send(WebSocketEvent::Opened {
                attempt_id: control.attempt_id,
                selected_protocol: LINK_SUBPROTOCOL.to_owned(),
            })
            .expect("opened event accepted");
    }

    fn hello_ack_success() -> String {
        encode_relay_message(
            &RelayMessage::HelloAck(HelloAckMessage {
                envelope: RelayEnvelope::new("ws1"),
                outcome: HelloAckOutcome::Success {
                    server_version: Some("edge-test".to_owned()),
                    edge_deployment_id: None,
                    capabilities: None,
                    reconnect: None,
                    resume: None,
                    completed: None,
                },
            }),
            None,
        )
        .expect("hello_ack encodes")
    }

    fn hello_ack_failure(code: &str, message: &str) -> String {
        encode_relay_message(
            &RelayMessage::HelloAck(HelloAckMessage {
                envelope: RelayEnvelope::new("ws1"),
                outcome: HelloAckOutcome::Failure {
                    code: code.to_owned(),
                    message: message.to_owned(),
                },
            }),
            None,
        )
        .expect("hello_ack failure encodes")
    }

    fn tool_request_frame(request_id: &str) -> String {
        encode_relay_message(
            &RelayMessage::ToolRequest(ToolRequestMessage {
                envelope: RelayEnvelope::new("ws1"),
                request_id: request_id.to_owned(),
                operation: "herdr_inspect".to_owned(),
                arguments: Some(Map::new()),
                timeout_ms: Some(Number::from(5_000)),
                contract_epoch: Some(Number::from(2)),
                contract_hash: Some(format!("sha256:{}", "a".repeat(64))),
                idempotency_key: None,
                trace: None,
            }),
            None,
        )
        .expect("tool request encodes")
    }

    fn status_query_frame() -> String {
        encode_relay_message(
            &RelayMessage::Status(StatusMessage {
                envelope: RelayEnvelope::new("ws1"),
                fields: StatusFields {
                    query: Some(true),
                    ..StatusFields::default()
                },
            }),
            None,
        )
        .expect("status query encodes")
    }

    fn decode_send(command: WebSocketCommand) -> RelayMessage {
        match command {
            WebSocketCommand::SendText { frame, .. } => {
                decode_relay_frame(&frame, None).expect("sent frame decodes")
            }
            other => panic!("expected SendText, got {other:?}"),
        }
    }

    async fn bring_online(control: &mut FakeSocketControl) {
        send_open(control);
        assert!(matches!(
            decode_send(next_command(control).await),
            RelayMessage::Hello(_)
        ));
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: hello_ack_success(),
            })
            .expect("hello_ack accepted");
    }

    fn send_closed(control: &FakeSocketControl, code: u16, reason: &str) {
        control
            .event_tx
            .send(WebSocketEvent::Closed {
                attempt_id: control.attempt_id,
                code,
                reason: reason.to_owned(),
            })
            .expect("closed event accepted");
    }

    #[tokio::test]
    async fn start_online_heartbeat_then_graceful_stop() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: Some(json!({"ok": true})),
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(40, 100, 2_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(15), control.command_rx.recv())
                .await
                .is_err(),
            "online entry must not emit an immediate heartbeat"
        );
        assert!(matches!(
            decode_send(next_command(&mut control).await),
            RelayMessage::Heartbeat(_)
        ));

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn handshake_timeout_reconnects_with_new_attempt_and_aborts_old_handle() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 20, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        let mut first = next_control(&mut controls).await;
        send_open(&first);
        assert!(matches!(
            decode_send(next_command(&mut first).await),
            RelayMessage::Hello(_)
        ));
        assert!(matches!(
            next_command(&mut first).await,
            WebSocketCommand::Terminate { .. }
        ));

        let mut second = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, second.attempt_id);
        assert!(first.aborted.load(Ordering::Acquire));
        bring_online(&mut second).await;
        assert_eq!(
            connector.attempts(),
            vec![first.attempt_id, second.attempt_id]
        );

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut second).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&second, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    /// P1 regression (#952 review): a real reconnect window must publish
    /// `reconnecting`, never `connecting`. This drives the production action
    /// order (Online → Disconnected → ScheduleReconnect → next attempt) instead
    /// of calling the telemetry state machine directly.
    #[tokio::test]
    async fn telemetry_reports_reconnecting_across_a_real_reconnect_window() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let telemetry_path = std::env::temp_dir().join(format!(
            "herdr-link-telemetry-io-{}-{unique}.json",
            std::process::id()
        ));
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let mut config = io_config(100);
        config.telemetry_path = Some(telemetry_path.clone());
        let io = LinkIoLoop::with_connector(
            config,
            make_core(1_000, 20, 3_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        let mut first = next_control(&mut controls).await;
        bring_online(&mut first).await;
        let online = wait_for_telemetry(&telemetry_path, |document| {
            document["transport_state"] == json!("online")
        })
        .await;
        assert_eq!(online["reconnect_count"], json!(0), "{online}");

        // The close produces `Disconnected` (reconnecting) and, before the next
        // socket attempt exists, `ScheduleReconnect` must keep that label.
        send_closed(&first, 1006, "network");
        let mut second = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, second.attempt_id);
        let reconnecting = crate::link::telemetry::read(&telemetry_path).expect("published");
        assert_eq!(
            reconnecting["transport_state"],
            json!("reconnecting"),
            "{reconnecting}"
        );
        assert_eq!(
            reconnecting["connected_since_ms"],
            serde_json::Value::Null,
            "{reconnecting}"
        );
        assert_eq!(reconnecting["reconnect_count"], json!(0), "{reconnecting}");

        bring_online(&mut second).await;
        let recovered = wait_for_telemetry(&telemetry_path, |document| {
            document["reconnect_count"] == json!(1)
        })
        .await;
        assert_eq!(recovered["transport_state"], json!("online"), "{recovered}");
        assert!(
            recovered["last_reconnect_duration_ms"].is_u64(),
            "{recovered}"
        );
        assert!(recovered["connected_since_ms"].is_i64(), "{recovered}");

        stop_tx.send(true).unwrap();
        let _ = next_command(&mut second).await;
        send_closed(&second, WS_CLOSE_NORMAL, "done");
        let _ = task.await;
        let _ = std::fs::remove_file(&telemetry_path);
    }

    #[tokio::test]
    async fn superseded_close_exits_without_reconnect() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (_stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        send_closed(&control, WS_CLOSE_SUPERSEDED, "newer link");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Superseded);
        assert_eq!(connector.attempts().len(), 1);
    }

    #[tokio::test]
    async fn tool_request_round_trips_through_runner_and_runtime() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: Some(json!({"answer": 42})),
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: tool_request_frame("r1"),
            })
            .unwrap();
        assert!(matches!(
            decode_send(next_command(&mut control).await),
            RelayMessage::ToolResult(result)
                if result.request_id == "r1" && result.result == Some(json!({"answer": 42}))
        ));

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close { .. }
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn oversized_inbound_sends_correlated_payload_too_large() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 1_024, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        let oversized = json!({
            "protocol_version": 1,
            "kind": "tool_request",
            "workstation_id": "ws1",
            "request_id": "too-big",
            "operation": "herdr_inspect",
            "arguments": {"pad": "x".repeat(2_000)}
        })
        .to_string();
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: oversized,
            })
            .unwrap();
        assert!(matches!(
            decode_send(next_command(&mut control).await),
            RelayMessage::ToolError(error)
                if error.request_id == "too-big"
                    && error.code == "payload_too_large"
                    && error.delivery_state == Some(DeliveryState::NotDelivered)
        ));

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close { .. }
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn graceful_stop_drains_existing_request_before_close() {
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Semaphore::new(0));
        let runtime = Arc::new(MockRuntime::blocked(
            RuntimeToolResult::Success {
                result: Some(json!({"drained": true})),
            },
            Arc::clone(&gate),
            Arc::clone(&started),
        ));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(250),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: tool_request_frame("drain"),
            })
            .unwrap();
        started.acquire().await.unwrap().forget();

        stop_tx.send(true).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), control.command_rx.recv())
                .await
                .is_err(),
            "stop must not close while an in-flight request can still drain"
        );
        gate.notify_waiters();
        assert!(matches!(
            decode_send(next_command(&mut control).await),
            RelayMessage::ToolResult(result) if result.request_id == "drain"
        ));
        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn drain_deadline_closes_then_rejects_leftover_locally() {
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Semaphore::new(0));
        let runtime = Arc::new(MockRuntime::blocked(
            RuntimeToolResult::Success { result: None },
            gate,
            Arc::clone(&started),
        ));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(30),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: tool_request_frame("leftover"),
            })
            .unwrap();
        started.acquire().await.unwrap().forget();
        stop_tx.send(true).unwrap();

        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        assert!(matches!(
            decode_send(next_command(&mut control).await),
            RelayMessage::ToolError(error)
                if error.request_id == "leftover"
                    && error.code == "link_stopping"
                    && error.delivery_state == Some(DeliveryState::NotDelivered)
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn max_reconnect_and_stop_during_connect_are_bounded() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (failing_connector, _controls) = FakeConnector::new([
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Fail(Duration::ZERO),
        ]);
        let failing_io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, Some(1)),
            make_runner(Arc::clone(&runtime)),
            Arc::clone(&failing_connector),
        );
        let (_stop_tx, stop_rx) = watch::channel(false);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), failing_io.run(stop_rx))
                .await
                .unwrap()
                .unwrap(),
            LinkExitKind::MaxReconnect
        );
        assert_eq!(failing_connector.attempts().len(), 2);

        let (slow_connector, mut slow_controls) =
            FakeConnector::new([ConnectPlan::Success(Duration::from_millis(250))]);
        let slow_io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            slow_connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(slow_io.run(stop_rx));
        tokio::task::yield_now().await;
        stop_tx.send(true).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            LinkExitKind::Stopped
        );
        let stale_control =
            tokio::time::timeout(Duration::from_millis(300), slow_controls.recv()).await;
        assert!(
            !matches!(stale_control, Ok(Some(_))),
            "aborted connect must not materialize a stale socket handle"
        );
    }

    #[tokio::test]
    async fn prolonged_offline_recycles_the_link_process_without_disabling_reconnect() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, _controls) =
            FakeConnector::new(std::iter::repeat_n(ConnectPlan::Fail(Duration::ZERO), 32));
        let mut config = io_config(100);
        config.offline_recycle_ms = 40;
        let io = LinkIoLoop::with_connector(
            config,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (_stop_tx, stop_rx) = watch::channel(false);
        let error = tokio::time::timeout(Duration::from_secs(1), io.run(stop_rx))
            .await
            .expect("offline recycle must stay bounded")
            .expect_err("continuous offline state must request process recycle");
        assert_eq!(error, LinkIoError::ProlongedOffline { threshold_ms: 40 });
        assert!(
            connector.attempts().len() >= 2,
            "normal reconnect attempts must run before the process recycle guard fires"
        );
    }

    #[tokio::test]
    async fn slow_status_health_does_not_block_stop() {
        let health_gate = Arc::new(Notify::new());
        let health_started = Arc::new(Notify::new());
        let runtime = Arc::new(MockRuntime::blocked_health(
            Arc::clone(&health_gate),
            Arc::clone(&health_started),
        ));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            connector,
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;

        let health_begun = health_started.notified();
        control
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: control.attempt_id,
                text: status_query_frame(),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), health_begun)
            .await
            .expect("status probe must start without occupying the I/O loop");

        let started = Instant::now();
        stop_tx.send(true).unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(400), control.command_rx.recv())
                .await
                .expect("stop must close while health is still in flight")
                .expect("close command"),
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "stop must not wait for a slow get_health"
        );
        health_gate.notify_waiters();
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn full_command_channel_recycles_socket_without_blocking_the_loop() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let (connector, mut controls) = FakeConnector::new([]);
        let io = LinkIoLoop::with_connector(
            io_config(100),
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));
        let mut first = next_control(&mut controls).await;
        bring_online(&mut first).await;
        connector.refuse_further_commands();

        let started = Instant::now();
        first
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: first.attempt_id,
                text: status_query_frame(),
            })
            .unwrap();
        let mut second =
            tokio::time::timeout(Duration::from_millis(500), next_control(&mut controls))
                .await
                .expect("full command queue must recycle the socket instead of parking the loop");
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "command backpressure must fail closed immediately"
        );
        assert_ne!(first.attempt_id, second.attempt_id);
        assert!(first.aborted.load(Ordering::Acquire));

        connector.allow_commands();
        bring_online(&mut second).await;
        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut second).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&second, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn no_mutation_replay_across_transport_switch() {
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Semaphore::new(0));
        let runtime = Arc::new(MockRuntime::blocked(
            RuntimeToolResult::Success {
                result: Some(json!({"mutation": "applied_once"})),
            },
            Arc::clone(&gate),
            Arc::clone(&started),
        ));

        // Plan: Attempt 1 succeeds, Attempt 2 fails (triggering ladder failover to route 1), Attempt 3 succeeds
        let plans = [
            ConnectPlan::Success(Duration::ZERO),
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Success(Duration::ZERO),
        ];
        let (connector, mut controls) = FakeConnector::new(plans);
        let mut cfg = io_config(500);
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
        ];
        cfg.ladder = Some(TransportLadder::new(routes, 1).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        // 1. First socket attempt on route 0 goes online
        let mut first = next_control(&mut controls).await;
        bring_online(&mut first).await;

        // 2. Dispatch a tool request (mutation)
        first
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: first.attempt_id,
                text: tool_request_frame("mut-1"),
            })
            .unwrap();

        // 3. Wait for runtime execution to start
        let permit = tokio::time::timeout(Duration::from_millis(500), started.acquire())
            .await
            .expect("timeout waiting for mutation dispatch")
            .expect("semaphore acquire failed");
        permit.forget();
        assert_eq!(started.available_permits(), 0);

        // 4. Simulate socket drop while mutation is in-flight locally
        send_closed(&first, ABNORMAL_CLOSE_CODE, "socket drop");

        // 5. Reconnect attempt 2 on route 0 fails per plan, advancing ladder to route 1
        // Attempt 3 on route 1 succeeds and goes online
        let mut third = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, third.attempt_id);
        bring_online(&mut third).await;

        // 6. Complete the in-flight mutation
        gate.notify_waiters();

        // 7. Result is delivered on the new socket attempt
        assert!(matches!(
            decode_send(next_command(&mut third).await),
            RelayMessage::ToolResult(result)
                if result.request_id == "mut-1"
                    && result.result == Some(json!({"mutation": "applied_once"}))
        ));

        // 8. Verify the runtime dispatch was executed exactly once (no duplicate execution)
        assert_eq!(
            started.available_permits(),
            0,
            "mutation must not be re-dispatched across transport switch"
        );
        let urls = connector.requested_urls();
        assert_eq!(
            urls,
            vec![
                "wss://custom.test/ws/ws1",
                "wss://custom.test/ws/ws1",
                "wss://worker.workers.dev/ws/ws1"
            ],
            "transport switch must advance to route 1 across attempts"
        );

        // Graceful stop
        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut third).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&third, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn bounded_failover_advances_across_ladder_routes() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::SharedRelay,
                endpoint_url: "wss://relay.test/v1/worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: Some("relay-1".to_owned()),
            },
        ];

        // First 4 attempts fail (2 on route 0, 2 on route 1), 5th on route 2 succeeds
        let plans = [
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Fail(Duration::ZERO),
            ConnectPlan::Success(Duration::ZERO),
        ];
        let (connector, mut controls) = FakeConnector::new(plans);

        let mut cfg = io_config(100);
        cfg.ladder = Some(TransportLadder::new(routes, 2).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        let mut control = next_control(&mut controls).await;
        bring_online(&mut control).await;

        let urls = connector.requested_urls();
        assert_eq!(urls.len(), 5);
        assert_eq!(urls[0], "wss://custom.test/ws/ws1");
        assert_eq!(urls[1], "wss://custom.test/ws/ws1"); // Bounded retry on route 0
        assert_eq!(urls[2], "wss://worker.workers.dev/ws/ws1"); // Failover to route 1
        assert_eq!(urls[3], "wss://worker.workers.dev/ws/ws1"); // Bounded retry on route 1
        assert_eq!(urls[4], "wss://relay.test/v1/worker.workers.dev/ws/ws1"); // Failover to route 2

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut control).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&control, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn successful_route_is_sticky_across_ordinary_socket_drop() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
        ];

        let (connector, mut controls) = FakeConnector::new([]);
        let mut cfg = io_config(100);
        cfg.ladder = Some(TransportLadder::new(routes, 2).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        // Attempt 1 connects and goes online on route 0
        let mut first = next_control(&mut controls).await;
        bring_online(&mut first).await;

        // Normal socket drop
        send_closed(&first, ABNORMAL_CLOSE_CODE, "connection dropped");

        // Reconnect attempt 2 must preserve sticky route 0
        let mut second = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, second.attempt_id);
        bring_online(&mut second).await;

        let urls = connector.requested_urls();
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "wss://custom.test/ws/ws1");
        assert_eq!(
            urls[1], "wss://custom.test/ws/ws1",
            "first reconnect attempt must stay sticky on the previously successful route"
        );

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut second).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&second, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn retryable_hello_ack_refusal_advances_ladder_failure_accounting() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
        ];

        let (connector, mut controls) = FakeConnector::new([]);
        let mut cfg = io_config(100);
        cfg.ladder = Some(TransportLadder::new(routes, 1).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        // Attempt 1 opens on route 0
        let mut first = next_control(&mut controls).await;
        send_open(&first);
        assert!(matches!(
            decode_send(next_command(&mut first).await),
            RelayMessage::Hello(_)
        ));

        // Edge returns retryable hello_ack failure
        first
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: first.attempt_id,
                text: hello_ack_failure("internal_error", "server temporarily unavailable"),
            })
            .unwrap();

        // Socket 1 terminates on refusal
        assert!(matches!(
            next_command(&mut first).await,
            WebSocketCommand::Terminate { .. }
        ));

        // Ladder failure budget advances to route 1 for attempt 2
        let mut second = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, second.attempt_id);
        bring_online(&mut second).await;

        let urls = connector.requested_urls();
        assert_eq!(
            urls,
            vec![
                "wss://custom.test/ws/ws1",
                "wss://worker.workers.dev/ws/ws1"
            ],
            "retryable hello_ack refusal must advance ladder accounting to next route"
        );

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut second).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&second, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    #[tokio::test]
    async fn fatal_hello_ack_refusal_exits_without_route_failover() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
        ];

        let (connector, mut controls) = FakeConnector::new([]);
        let mut cfg = io_config(100);
        cfg.ladder = Some(TransportLadder::new(routes, 1).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (_stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        // Attempt 1 opens on route 0
        let mut first = next_control(&mut controls).await;
        send_open(&first);
        assert!(matches!(
            decode_send(next_command(&mut first).await),
            RelayMessage::Hello(_)
        ));

        // Edge returns fatal auth_rejected refusal
        first
            .event_tx
            .send(WebSocketEvent::Text {
                attempt_id: first.attempt_id,
                text: hello_ack_failure("auth_rejected", "credential revoked"),
            })
            .unwrap();

        // Must exit immediately with AuthRejected without route failover
        let exit = task.await.unwrap().unwrap();
        assert_eq!(exit, LinkExitKind::AuthRejected);

        let urls = connector.requested_urls();
        assert_eq!(
            urls,
            vec!["wss://custom.test/ws/ws1"],
            "fatal hello_ack refusal must not trigger ladder failover"
        );
    }

    #[tokio::test]
    async fn single_handshake_drop_consumes_single_budget_unit() {
        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: "wss://custom.test/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::DirectWorkersDev,
                endpoint_url: "wss://worker.workers.dev/ws/ws1".to_owned(),
                proxy: None,
                relay_id: None,
            },
        ];

        let (connector, mut controls) = FakeConnector::new([]);
        let mut cfg = io_config(100);
        // max_failures_per_route = 2: a single handshake drop must NOT advance route
        cfg.ladder = Some(TransportLadder::new(routes, 2).unwrap());

        let io = LinkIoLoop::with_connector(
            cfg,
            make_core(1_000, 100, 3_000, 262_144, None),
            make_runner(runtime),
            Arc::clone(&connector),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(io.run(stop_rx));

        // Attempt 1 opens on route 0
        let mut first = next_control(&mut controls).await;
        send_open(&first);
        assert!(matches!(
            decode_send(next_command(&mut first).await),
            RelayMessage::Hello(_)
        ));

        // Handshake drops (socket closed before hello_ack)
        send_closed(&first, ABNORMAL_CLOSE_CODE, "handshake network drop");

        // Attempt 2 reconnects on route 0 (first failure counted exactly once, budget remaining = 1)
        let mut second = next_control(&mut controls).await;
        assert_ne!(first.attempt_id, second.attempt_id);

        let urls_after_first_drop = connector.requested_urls();
        assert_eq!(
            urls_after_first_drop,
            vec!["wss://custom.test/ws/ws1", "wss://custom.test/ws/ws1"],
            "single handshake drop must consume exactly 1 failure unit and stay on route 0"
        );

        // Attempt 2 opens and drops during handshake as well (second failure)
        send_open(&second);
        assert!(matches!(
            decode_send(next_command(&mut second).await),
            RelayMessage::Hello(_)
        ));
        send_closed(&second, ABNORMAL_CLOSE_CODE, "second handshake drop");

        // Attempt 3 reconnects on route 1 (second failure triggers failover after threshold 2)
        let mut third = next_control(&mut controls).await;
        assert_ne!(second.attempt_id, third.attempt_id);
        bring_online(&mut third).await;

        let urls_after_second_drop = connector.requested_urls();
        assert_eq!(
            urls_after_second_drop,
            vec![
                "wss://custom.test/ws/ws1",
                "wss://custom.test/ws/ws1",
                "wss://worker.workers.dev/ws/ws1"
            ],
            "second failed attempt must advance ladder to route 1"
        );

        stop_tx.send(true).unwrap();
        assert!(matches!(
            next_command(&mut third).await,
            WebSocketCommand::Close {
                code: WS_CLOSE_NORMAL,
                ..
            }
        ));
        send_closed(&third, WS_CLOSE_NORMAL, "done");
        assert_eq!(task.await.unwrap().unwrap(), LinkExitKind::Stopped);
    }

    async fn spawn_silent_tcp_listener() -> (std::net::SocketAddr, Arc<AtomicUsize>, JoinHandle<()>)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind silent tcp listener");
        let addr = listener.local_addr().expect("silent listener addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                hits_task.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });
        (addr, hits, task)
    }

    #[allow(clippy::result_large_err)]
    async fn spawn_working_ws_edge(
        workstation_id: &'static str,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::protocol::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind working ws listener");
        let addr = listener.local_addr().expect("working ws addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            hits_task.fetch_add(1, Ordering::SeqCst);
            let callback = |_req: &Request, response: Response| {
                let (parts, body) = response.into_parts();
                let mut response = Response::from_parts(parts, body);
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    LINK_SUBPROTOCOL.parse().expect("header value"),
                );
                Ok(response)
            };
            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                return;
            };
            while let Some(frame) = ws.next().await {
                if matches!(frame, Ok(Message::Text(_))) {
                    break;
                }
            }
            let ack = encode_relay_message(
                &RelayMessage::HelloAck(HelloAckMessage {
                    envelope: RelayEnvelope::new(workstation_id),
                    outcome: HelloAckOutcome::Success {
                        server_version: Some("edge-test".to_owned()),
                        edge_deployment_id: None,
                        capabilities: None,
                        reconnect: None,
                        resume: None,
                        completed: None,
                    },
                }),
                None,
            )
            .expect("hello_ack encodes");
            let _ = ws.send(Message::Text(ack.into())).await;
            while let Some(Ok(frame)) = ws.next().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }
        });
        (addr, hits, task)
    }

    #[tokio::test]
    async fn silent_drop_route_times_out_and_fails_over_to_next_route() {
        let (silent_addr, silent_hits, silent_task) = spawn_silent_tcp_listener().await;
        let (working_addr, working_hits, working_task) = spawn_working_ws_edge("ws1").await;

        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: format!("ws://{silent_addr}/ws/ws1"),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::SharedRelay,
                endpoint_url: format!("ws://{working_addr}/ws/ws1"),
                proxy: None,
                relay_id: Some("relay-1".to_owned()),
            },
        ];

        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let online = Arc::new(Notify::new());
        let online_observer = Arc::clone(&online);

        let mut cfg = io_config(100);
        assert_eq!(
            SocketDriverConfig::default().connect_timeout_ms,
            DEFAULT_CONNECT_TIMEOUT_MS
        );
        cfg.socket.connect_timeout_ms = 80;
        cfg.edge_url = format!("ws://{silent_addr}/ws/ws1");
        cfg.ladder = Some(TransportLadder::new(routes, DEFAULT_MAX_FAILURES_PER_ROUTE).unwrap());
        cfg.on_transport_state = Some(Arc::new(move |state| {
            if state == "online" {
                online_observer.notify_waiters();
            }
        }));

        let io = LinkIoLoop::production(
            cfg,
            make_core(1_000, 1_000, 3_000, 262_144, None),
            make_runner(runtime),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let loop_task = tokio::spawn(io.run(stop_rx));

        tokio::time::timeout(Duration::from_secs(3), online.notified())
            .await
            .expect("silent-drop route 0 must time out and fail over to route 1");

        assert_eq!(silent_hits.load(Ordering::SeqCst), 2);
        assert_eq!(working_hits.load(Ordering::SeqCst), 1);

        stop_tx.send(true).unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(2), loop_task)
            .await
            .expect("stop completes promptly")
            .unwrap()
            .unwrap();
        assert_eq!(exit, LinkExitKind::Stopped);
        silent_task.abort();
        working_task.abort();
    }

    #[tokio::test]
    async fn all_silent_routes_time_out_and_exhaust_in_bounded_time() {
        let (route0_addr, route0_hits, route0_task) = spawn_silent_tcp_listener().await;
        let (route1_addr, route1_hits, route1_task) = spawn_silent_tcp_listener().await;

        let routes = vec![
            TransportRoute {
                kind: TransportRouteKind::DirectCustomDomain,
                endpoint_url: format!("ws://{route0_addr}/ws/ws1"),
                proxy: None,
                relay_id: None,
            },
            TransportRoute {
                kind: TransportRouteKind::SharedRelay,
                endpoint_url: format!("ws://{route1_addr}/ws/ws1"),
                proxy: None,
                relay_id: Some("relay-1".to_owned()),
            },
        ];

        let runtime = Arc::new(MockRuntime::immediate(RuntimeToolResult::Success {
            result: None,
        }));
        let mut cfg = io_config(100);
        cfg.socket.connect_timeout_ms = 50;
        cfg.edge_url = format!("ws://{route0_addr}/ws/ws1");
        cfg.ladder = Some(TransportLadder::new(routes, DEFAULT_MAX_FAILURES_PER_ROUTE).unwrap());

        let io = LinkIoLoop::production(
            cfg,
            make_core(1_000, 1_000, 3_000, 262_144, Some(3)),
            make_runner(runtime),
        );
        let (_stop_tx, stop_rx) = watch::channel(false);

        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(3), io.run(stop_rx))
            .await
            .expect("all silent routes must time out within bounded time");
        let elapsed = started.elapsed();

        assert_eq!(result, Ok(LinkExitKind::MaxReconnect));
        assert_eq!(route0_hits.load(Ordering::SeqCst), 2);
        assert_eq!(route1_hits.load(Ordering::SeqCst), 2);
        assert!(
            elapsed >= Duration::from_millis(180) && elapsed < Duration::from_secs(3),
            "expected bounded total duration across 4x50ms silent attempts, got {elapsed:?}"
        );
        route0_task.abort();
        route1_task.abort();
    }

    /// P1-4C: the in-process host Link consults the split→single admission gate
    /// on every dial, including daemon reconnects, and never attempts a socket
    /// while the handover is unproven.
    #[tokio::test]
    async fn admission_gate_refuses_every_dial_while_handover_is_blocked() {
        let blocked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let blocked_for_gate = std::sync::Arc::clone(&blocked);
        let admission: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync> =
            std::sync::Arc::new(move || {
                blocked_for_gate
                    .load(std::sync::atomic::Ordering::SeqCst)
                    .then(|| {
                        "stale_external_link_owner:dev.herdr-mcp.link-prod:launchd_loaded"
                            .to_owned()
                    })
            });
        let connector = super::AdmissionGateConnector::new(Some(admission));
        let request = || SocketConnectRequest {
            edge_url: "ws://127.0.0.1:9/ws/w1".to_owned(),
            application_protocol: LINK_SUBPROTOCOL.to_owned(),
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "p14c-link-token",
            ),
            device_name: None,
            attempt_id: SocketAttemptId(1),
            config: SocketDriverConfig::default(),
            proxy: None,
            lifetime_guard: None,
        };

        let error = match connector.connect(request()).await {
            Ok(_) => panic!("a blocked handover must refuse the dial"),
            Err(error) => error,
        };
        match error {
            SocketDriverError::AdmissionRefused(reason) => assert!(
                reason.contains("stale_external_link_owner"),
                "refusal must name the blocked handover: {reason}"
            ),
            other => panic!("expected AdmissionRefused, got {other:?}"),
        }

        // Clearing the gate lets the same connector delegate a real dial attempt
        // (which then fails on transport, not on admission).
        blocked.store(false, std::sync::atomic::Ordering::SeqCst);
        let error = match connector.connect(request()).await {
            Ok(_) => panic!("no Edge listens on the test port"),
            Err(error) => error,
        };
        assert!(
            !matches!(error, SocketDriverError::AdmissionRefused(_)),
            "cleared gate must not refuse admission: {error:?}"
        );
    }

    #[test]
    fn direct_recovery_probe_fails_fast_when_permit_saturated() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("direct-recovery-cap-test".to_owned())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        let test_direct_sem = Arc::new(Semaphore::new(1));
                        let held = Arc::clone(&test_direct_sem).try_acquire_owned().unwrap();
                        let started = std::time::Instant::now();
                        let recovered = super::run_direct_recovery_probe_off_pool_with_probe(
                            "https://direct.invalid/".to_owned(),
                            Arc::clone(&test_direct_sem),
                            |_| true,
                        )
                        .await;
                        assert!(!recovered);
                        assert!(started.elapsed() < std::time::Duration::from_millis(50));
                        drop(held);
                    });
                }));
                let _ = done_tx.send(outcome);
            })
            .expect("spawn direct recovery cap test thread");
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                let _ = handle.join();
            }
            Ok(Err(payload)) => {
                let _ = handle.join();
                std::panic::resume_unwind(payload);
            }
            Err(err) => {
                drop(handle);
                panic!("direct_recovery_probe_fails_fast_when_permit_saturated timed out: {err}");
            }
        }
    }
}
