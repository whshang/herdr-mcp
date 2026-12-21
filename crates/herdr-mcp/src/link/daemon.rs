//! Staged candidate-only workstation Link daemon assembly.
//!
//! This layer mirrors Node `src/link/daemon.ts`: env config, runtime-generation
//! manager, runtime-control loop, and the staged I/O loop. CLI `link run` loads
//! credentials via `link::run` and calls `run_link_daemon`. An in-process host
//! Link (P1-4C) skips the runtime-control loop and pins its generation to the
//! running host executable, because generation hot-switching only exists for a
//! separate `link run` owner. This module still does not own launchd,
//! `runtime/current`, or production cutover. Production Link remains on the
//! Node path until later cutover gates are complete.

use std::collections::HashMap;
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use super::backoff::{BackoffOptions, ExponentialBackoff};
use super::io_loop::{LinkIoConfig, LinkIoError, LinkIoLoop};
#[cfg(test)]
use super::local_mcp::LOCAL_MCP_DEFAULT_ENDPOINT;
use super::local_mcp::{
    LOCAL_MCP_CONTRACT_EPOCH, LinkRuntimeTransport, default_endpoint_for_instance,
    endpoint_targets_port,
};
use super::policy::LinkExitKind;
use super::runner::{LinkRunnerCore, RunnerConfig};
use super::runtime_control::{RuntimeControlLoop, RuntimeControlLoopOptions};
use super::runtime_generation::{
    RUNTIME_GENERATION_DEFAULT_TIMEOUT_MS, RuntimeGenerationManager,
    RuntimeGenerationManagerOptions, RuntimeGenerationSpec,
};
use super::socket_driver::{LINK_SUBPROTOCOL, build_edge_url};
use super::transport::{
    LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS, LINK_DEFAULT_MAX_FRAME_BYTES, LinkTransportCore,
    TransportConfig,
};

/// Current runtime execution contract epoch 7, shaped from the frozen epoch-2
/// catalog by the `contracts/runtime-exec-v7.json` descriptor (epoch-6 content
/// plus `herdr_inspect` filters/view, `herdr_exec` `max_output_bytes`, and
/// `herdr_fs_read` `reads[]`).
pub const PUBLIC_CONTRACT_EPOCH: u64 = 7;
pub const PUBLIC_CONTRACT_HASH: &str =
    "sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1";
/// Immediately previous runtime execution contract (epoch 6, `herdr_call`
/// params union). The current Rust binary never *runs* it —
/// rollback activates the old binary — but Edge/Relay must keep accepting an
/// epoch-6 workstation hello during the rollout window, and a new Link may
/// still probe an Edge that has not yet been redeployed.
pub const PREVIOUS_PUBLIC_CONTRACT_EPOCH: u64 = 6;
pub const PREVIOUS_PUBLIC_CONTRACT_HASH: &str =
    "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e";
/// Frozen epoch-2 catalog identity, the second rollback baseline that Edge and
/// Relay keep accepting while an epoch-7 rollout is in flight.
pub const LEGACY_EPOCH2_CONTRACT_HASH: &str =
    "sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8";
pub const LEGACY_EPOCH1_CONTRACT_HASH: &str =
    "sha256:3f23083ae31b977dad21b1ec9d6919c49e1067a27f7b7eea7bdd021b54770c0d";

/// Edge/Relay acceptance window for a workstation hello: the current runtime
/// execution contract or an immediately previous rollback baseline. Purely an
/// interoperability window; it never makes the current binary run an older
/// contract locally.
pub fn is_runtime_rollback_compatible(epoch: u64, hash: &str) -> bool {
    (epoch == PUBLIC_CONTRACT_EPOCH && hash == PUBLIC_CONTRACT_HASH)
        || (epoch == PREVIOUS_PUBLIC_CONTRACT_EPOCH && hash == PREVIOUS_PUBLIC_CONTRACT_HASH)
        || (epoch == 2 && hash == LEGACY_EPOCH2_CONTRACT_HASH)
}

const DAEMON_TRANSPORT_PING_MS: i64 = 30_000;
// Application heartbeat cadence. RFC WebSocket ping/pong is not available on
// Cloudflare Workers WebSockets, so only application traffic refreshes
// `last_edge_seen_ms`; the heartbeat must therefore stay well inside
// DAEMON_MAX_SILENCE_MS or the watchdog recycles an otherwise-healthy socket
// every silence window. Edge replies with a hello_ack-style status frame on
// heartbeat (EDGE_STATUS_REPLY_INTERVAL_MS = 30s), so a 30s heartbeat both
// feeds the watchdog and keeps the reply traffic at exactly one frame per
// heartbeat. Parity with the Node default (LINK_DEFAULT_HEARTBEAT_MS = 30s).
const DAEMON_HEARTBEAT_MS: i64 = 30_000;
const DAEMON_MAX_SILENCE_MS: i64 = 90_000;
const DAEMON_REQUEST_TIMEOUT_MS: u64 = 60_000;
const DAEMON_DRAIN_MS: u64 = 5_000;

#[derive(Clone, PartialEq, Eq)]
pub struct LinkDaemonConfig {
    pub edge_url: String,
    pub workstation_id: String,
    pub device_name: Option<String>,
    pub device_auth: crate::device_auth::DeviceAuthMaterial,
    pub runtime_token: String,
    pub runtime_endpoint: String,
    pub runtime_generation: String,
    pub runtime_version: Option<String>,
    pub contract_epoch: u64,
    pub contract_hash: String,
    pub runtime_control_path: PathBuf,
    pub runtime_status_path: PathBuf,
    pub runtime_control_poll_ms: u64,
    pub public_origin: Option<String>,
    pub link_upstream_origin: Option<String>,
    pub preferred_route_kind: Option<super::ladder::TransportRouteKind>,
    pub ladder: Option<super::ladder::TransportLadder>,
}

impl std::fmt::Debug for LinkDaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkDaemonConfig")
            .field("edge_url", &self.edge_url)
            .field("workstation_id", &self.workstation_id)
            .field("device_name", &self.device_name)
            .field("device_auth", &self.device_auth)
            .field("runtime_token", &"[REDACTED]")
            .field("runtime_endpoint", &self.runtime_endpoint)
            .field("runtime_generation", &self.runtime_generation)
            .field("runtime_version", &self.runtime_version)
            .field("contract_epoch", &self.contract_epoch)
            .field("contract_hash", &self.contract_hash)
            .field("runtime_control_path", &self.runtime_control_path)
            .field("runtime_status_path", &self.runtime_status_path)
            .field("runtime_control_poll_ms", &self.runtime_control_poll_ms)
            .field("public_origin", &self.public_origin)
            .field("link_upstream_origin", &self.link_upstream_origin)
            .field("preferred_route_kind", &self.preferred_route_kind)
            .field("ladder", &self.ladder)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonConfigError {
    Missing(String),
    Message(String),
}

impl std::fmt::Display for DaemonConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "herdr-link daemon: {name} is required"),
            Self::Message(message) => write!(f, "herdr-link daemon: {message}"),
        }
    }
}

impl std::error::Error for DaemonConfigError {}

/// Read daemon config from an env map. Keys match Node `readLinkDaemonConfig`.
pub fn read_link_daemon_config(
    env_map: &HashMap<String, String>,
) -> Result<LinkDaemonConfig, DaemonConfigError> {
    read_link_daemon_config_with_auth(env_map, None)
}

/// Read daemon config from an env map, accepting preloaded `DeviceAuthMaterial`
/// (including pure Ed25519 keys) without placing private key material into
/// environment variables. Explicit `HERDR_LINK_TOKEN` still takes precedence.
pub(crate) fn read_link_daemon_config_with_auth(
    env_map: &HashMap<String, String>,
    preloaded_auth: Option<crate::device_auth::DeviceAuthMaterial>,
) -> Result<LinkDaemonConfig, DaemonConfigError> {
    let instance = super::run::resolve_link_instance(env_map)?;
    let edge_url = required(env_map, "HERDR_EDGE_URL")?;
    let workstation_id = required(env_map, "HERDR_WORKSTATION_ID")?;
    let device_name = optional_trimmed(env_map, "HERDR_DEVICE_NAME")
        .and_then(|value| crate::device_name::normalize_device_display_name(&value));
    let device_auth = if let Some(link_token) = optional_trimmed(env_map, "HERDR_LINK_TOKEN") {
        crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(link_token)
    } else if let Some(auth) = preloaded_auth {
        auth
    } else {
        return Err(DaemonConfigError::Missing("HERDR_LINK_TOKEN".to_owned()));
    };
    let runtime_token = required(env_map, "HERDR_MCP_TOKEN")?;
    let runtime_endpoint = optional_trimmed(env_map, "HERDR_MCP_ENDPOINT")
        .unwrap_or_else(|| default_endpoint_for_instance(&instance));
    if let Some(instance_name) = instance.name()
        && endpoint_targets_port(&runtime_endpoint, crate::instance::DEFAULT_RUNTIME_PORT)
    {
        return Err(DaemonConfigError::Message(format!(
            "refusing to point named instance '{instance_name}' Link at production runtime port {} ({runtime_endpoint})",
            crate::instance::DEFAULT_RUNTIME_PORT
        )));
    }
    let runtime_generation = optional_trimmed(env_map, "HERDR_RUNTIME_GENERATION")
        .unwrap_or_else(|| DEFAULT_RUNTIME_GENERATION.to_owned());
    let runtime_version = optional_trimmed(env_map, "HERDR_RUNTIME_VERSION");
    let contract_hash = optional_trimmed(env_map, "HERDR_CONTRACT_HASH")
        .unwrap_or_else(|| PUBLIC_CONTRACT_HASH.to_owned());
    let contract_epoch = match optional_trimmed(env_map, "HERDR_CONTRACT_EPOCH") {
        Some(raw) => raw.parse::<u64>().map_err(|_| {
            DaemonConfigError::Message("HERDR_CONTRACT_EPOCH must be an integer".to_owned())
        })?,
        None if contract_hash == LEGACY_EPOCH1_CONTRACT_HASH => 1,
        None => PUBLIC_CONTRACT_EPOCH,
    };

    let runtime_control_dir = optional_trimmed(env_map, "HERDR_RUNTIME_CONTROL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_runtime_control_dir_for_instance(env_map, &instance));
    let runtime_control_path = optional_trimmed(env_map, "HERDR_RUNTIME_CONTROL_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| runtime_control_dir.join("runtime-control.json"));
    let runtime_status_path = optional_trimmed(env_map, "HERDR_RUNTIME_STATUS_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            runtime_control_path
                .parent()
                .map(|parent| parent.join("runtime-status.json"))
                .unwrap_or_else(|| runtime_control_dir.join("runtime-status.json"))
        });
    if let Some(instance_name) = instance.name()
        && let Some(prod_dir) = default_prod_config_dir(env_map)
        && (runtime_control_path.starts_with(&prod_dir)
            || runtime_status_path.starts_with(&prod_dir))
    {
        return Err(DaemonConfigError::Message(format!(
            "refusing to use production runtime-control/status directory {} for named instance '{instance_name}'",
            prod_dir.display()
        )));
    }
    let poll_raw = optional_trimmed(env_map, "HERDR_RUNTIME_CONTROL_POLL_MS")
        .and_then(|raw| raw.parse::<u64>().ok());
    let runtime_control_poll_ms = match poll_raw {
        Some(value) if (100..=65_000).contains(&value) => value,
        _ => 1_000,
    };

    let edge = url::Url::parse(&edge_url).map_err(|_| {
        DaemonConfigError::Message("HERDR_EDGE_URL must use wss:// or ws://".to_owned())
    })?;
    if edge.scheme() != "wss" && edge.scheme() != "ws" {
        return Err(DaemonConfigError::Message(
            "HERDR_EDGE_URL must use wss:// or ws://".to_owned(),
        ));
    }
    if !valid_id(&workstation_id) {
        return Err(DaemonConfigError::Message(
            "HERDR_WORKSTATION_ID is invalid".to_owned(),
        ));
    }
    if !valid_id(&runtime_generation) {
        return Err(DaemonConfigError::Message(
            "HERDR_RUNTIME_GENERATION is invalid".to_owned(),
        ));
    }
    let valid_contract = (contract_epoch == PUBLIC_CONTRACT_EPOCH
        && contract_hash == PUBLIC_CONTRACT_HASH)
        || (contract_epoch == 1 && contract_hash == LEGACY_EPOCH1_CONTRACT_HASH);
    if !valid_contract {
        return Err(DaemonConfigError::Message(
            "contract epoch/hash pair is not a supported public or rollback contract".to_owned(),
        ));
    }

    let public_origin = optional_trimmed(env_map, "HERDR_PUBLIC_ORIGIN");
    let link_upstream_origin = optional_trimmed(env_map, "HERDR_LINK_UPSTREAM_ORIGIN");
    let preferred_route_kind = match optional_trimmed(env_map, "HERDR_LINK_ROUTE") {
        None => None,
        Some(value) if value == "auto" => None,
        Some(value) if value == "relay" => Some(super::ladder::TransportRouteKind::SharedRelay),
        Some(_) => {
            return Err(DaemonConfigError::Message(
                "HERDR_LINK_ROUTE must be auto or relay".to_owned(),
            ));
        }
    };

    Ok(LinkDaemonConfig {
        edge_url,
        workstation_id,
        device_name,
        device_auth,
        runtime_token,
        runtime_endpoint,
        runtime_generation,
        runtime_version,
        contract_epoch,
        contract_hash,
        runtime_control_path,
        runtime_status_path,
        runtime_control_poll_ms,
        public_origin,
        link_upstream_origin,
        preferred_route_kind,
        ladder: None,
    })
}

/// In-process single-host Link mode (P1-4C).
///
/// Present only when the Link runs inside `herdr-mcp host run`. It disables the
/// external runtime-control generation plane, pins the reported identity to the
/// running host binary, and consults `dial_admission` on every Edge dial so a
/// reappearing legacy split Link owner is refused before any connection opens.
pub(crate) struct HostLinkMode {
    /// Immutable generation of the running host binary, captured and validated
    /// once at host startup. The in-process Link reports this, never a value it
    /// re-derives from `runtime/current` or `runtime-control`.
    pub(crate) generation: String,
    pub(crate) dial_admission: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// Single-owner lock shared with every socket this Link opens: the lock is
    /// released only after the last in-flight dial or socket driver is gone.
    pub(crate) owner_lock: Arc<super::ownership::LinkOwnerLock>,
    /// Direct-recovery probe semaphore for this Link instance.
    pub(crate) direct_recovery_semaphore: Arc<tokio::sync::Semaphore>,
}

/// Process exit status mirroring Node daemon deliberate-stop handling.
pub fn exit_status_for_kind(kind: LinkExitKind) -> i32 {
    match kind {
        LinkExitKind::Stopped
        | LinkExitKind::Superseded
        | LinkExitKind::AuthRejected
        | LinkExitKind::ContractRejected => 0,
        LinkExitKind::MaxReconnect | LinkExitKind::FatalError => 1,
    }
}

/// The env-default placeholder generation. A fresh first-owner install leaves
/// `runtime-control.json` seeded at this id unless it is reconciled to the exact
/// managed `runtime/current` generation. The strict dispatch fence compares the
/// reserved generation against `runtime/current`, so a placeholder that diverges
/// from `rust-*` makes the first remote request fail with
/// `runtime_generation_superseded_before_dispatch` before any reconcile runs.
pub const DEFAULT_RUNTIME_GENERATION: &str = "local-mcp-active";

/// Assemble and run the staged candidate-only Link daemon.
///
/// Requires the current local MCP contract epoch because the staged Rust
/// `RuntimeGenerationManager` only accepts `LOCAL_MCP_CONTRACT_EPOCH`. Epoch-1
/// (and any older) config remains readable for Node parity, but this Rust run
/// path fails closed instead of cutting over.
pub async fn run_link_daemon(config: LinkDaemonConfig) -> Result<i32, String> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let signal_stop_tx = stop_tx.clone();
    let signal_task = tokio::spawn(async move {
        wait_for_stop_signal().await;
        let _ = signal_stop_tx.send(true);
    });
    let result = run_link_daemon_with_shutdown(config, stop_rx, None, None).await;
    signal_task.abort();
    result.map(exit_status_for_kind)
}

/// Assemble and run the Link daemon cooperatively inside a parent runtime (e.g.
/// P1-1 single-host candidate mode). Ownership of OS signals stays with the
/// caller, which signals graceful shutdown via `stop_rx`.
pub(crate) async fn run_link_daemon_with_shutdown(
    config: LinkDaemonConfig,
    stop_rx: watch::Receiver<bool>,
    on_transport_state: Option<Arc<dyn Fn(&'static str) + Send + Sync>>,
    host_mode: Option<HostLinkMode>,
) -> Result<LinkExitKind, String> {
    run_link_daemon_with_options(
        config,
        stop_rx,
        on_transport_state,
        crate::tailnet_sync::TAILNET_FINAL_REVOCATION_SYNC_TIMEOUT,
        host_mode,
    )
    .await
}

async fn run_link_daemon_with_options(
    config: LinkDaemonConfig,
    stop_rx: watch::Receiver<bool>,
    on_transport_state: Option<Arc<dyn Fn(&'static str) + Send + Sync>>,
    final_revocation_sync_timeout: std::time::Duration,
    host_mode: Option<HostLinkMode>,
) -> Result<LinkExitKind, String> {
    if config.contract_epoch != LOCAL_MCP_CONTRACT_EPOCH {
        return Err(format!(
            "herdr-link daemon: staged Rust assembly requires contract epoch {LOCAL_MCP_CONTRACT_EPOCH}"
        ));
    }

    // Close the fresh first-owner gap at the lifecycle/reconcile boundary. When
    // the configured generation is the env-default placeholder `local-mcp-active`
    // (a fresh setup that has not been pointed at an exact generation yet) and a
    // managed `runtime/current` generation exists, seed the base generation from
    // the exact managed id. This keeps the initial `runtime-control.json` aligned
    // with the exact generation the strict dispatch fence compares against,
    // instead of leaving the placeholder active and tripping
    // `runtime_generation_superseded_before_dispatch` on the first remote request.
    // An explicit `HERDR_RUNTIME_GENERATION` is preserved verbatim.
    //
    // An in-process host Link is different (P1-4C): it must describe the binary
    // that is actually running, never a generation switched underneath it by
    // `runtime/current` or `runtime-control`. Its identity is the immutable
    // generation directory the host executable lives in.
    let generation = match host_mode.as_ref() {
        Some(mode) => mode.generation.clone(),
        None => resolve_daemon_base_generation(&config)?,
    };
    // Ownership token shared with the transport layer (P1-4C): a cancelled Link
    // can never release the owner lock while one of its sockets still exists.
    let lifetime_guard: Option<Arc<dyn Send + Sync>> = host_mode
        .as_ref()
        .map(|mode| Arc::clone(&mode.owner_lock) as Arc<dyn Send + Sync>);

    let base = RuntimeGenerationSpec {
        generation,
        endpoint: config.runtime_endpoint.clone(),
        expected_runtime_version: if host_mode.is_some() {
            Some(env!("CARGO_PKG_VERSION").to_owned())
        } else {
            config.runtime_version.clone()
        },
        runtime_commit: None,
    };
    let mut manager_options = RuntimeGenerationManagerOptions::new(
        base.clone(),
        config.runtime_token.clone(),
        config.contract_hash.clone(),
    );
    manager_options.contract_epoch = config.contract_epoch;
    manager_options.default_timeout_ms = RUNTIME_GENERATION_DEFAULT_TIMEOUT_MS;
    manager_options.max_timeout_ms = 60_000;
    manager_options.observation_checks = 3;
    manager_options.observation_interval_ms = 500;
    manager_options.managed_current_link = config
        .runtime_control_path
        .parent()
        .map(|config_dir| config_dir.join("runtime/current"));

    let manager = Arc::new(
        RuntimeGenerationManager::new(manager_options)
            .map_err(|error| format!("herdr-link daemon: manager config: {error:?}"))?,
    );
    let runtime_control = if host_mode.is_some() {
        // Single-host control-plane decision (P1-4C): the in-process Link owns
        // no external `runtime-control*.json` plane. Generation hot-switching
        // exists for the separate `link run` owner and would let a control file
        // make the host Link claim a generation the running host binary is not;
        // the host `/health` projection is this Link's status instead.
        None
    } else {
        let control = RuntimeControlLoop::new(RuntimeControlLoopOptions {
            manager: Arc::clone(&manager),
            base: base.clone(),
            control_path: config.runtime_control_path.clone(),
            status_path: config.runtime_status_path.clone(),
            poll_interval_ms: Some(config.runtime_control_poll_ms),
            now_ms: None,
        });
        control
            .initialize()
            .await
            .map_err(|error| format!("herdr-link daemon: runtime-control initialize: {error}"))?;
        control.start();
        Some(control)
    };

    // Startup health probe (`server/discover` over local `/mcp`) traverses the
    // shared blocking pool with a bounded ~30s timeout (~60s total with hello
    // capability discovery); accepted as bounded because a permanently hung
    // local `/mcp` is recovered by the out-of-Tokio `herdr-mcp-watchdog`.
    let initial_health = manager.get_health().await;
    if !initial_health.healthy {
        let _ = writeln!(
            io::stderr(),
            "[herdr-link-daemon] warn local runtime health probe failed at startup"
        );
    }

    let boot_id = new_boot_id();
    let started_at_ms = system_now_ms();
    let mut runner_config =
        RunnerConfig::new(config.workstation_id.clone(), boot_id, started_at_ms);
    runner_config.request_timeout_ms = DAEMON_REQUEST_TIMEOUT_MS;
    let runner = LinkRunnerCore::new(runner_config, Arc::clone(&manager));
    let transport = LinkTransportCore::new(
        config.workstation_id.clone(),
        None,
        ExponentialBackoff::new(BackoffOptions::default()),
        TransportConfig {
            transport_ping_ms: DAEMON_TRANSPORT_PING_MS,
            heartbeat_ms: DAEMON_HEARTBEAT_MS,
            handshake_timeout_ms: LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS,
            max_frame_bytes: LINK_DEFAULT_MAX_FRAME_BYTES,
            max_silence_ms: DAEMON_MAX_SILENCE_MS,
        },
    );
    // Node-parity: Edge routes by `/ws/{workstation_id}`. Bare `/ws` never stays online.
    let edge_url = build_edge_url(&config.edge_url, &config.workstation_id).map_err(|error| {
        format!("herdr-link daemon: cannot build edge url with workstation id: {error:?}")
    })?;
    let mut ladder = match config.ladder {
        Some(ladder) => ladder,
        None => {
            let loopback_edge = edge_url_is_loopback(&config.edge_url);
            let proxy = if loopback_edge {
                None
            } else {
                match super::proxy::resolve_link_proxy_detailed() {
                    super::proxy::LinkProxyResolution::Proxy(p) => Some(p),
                    _ => None,
                }
            };
            // Startup reads only the already validated last-known-good cache.
            // Remote fetching is deliberately a separate bounded primitive: there
            // is no safe asynchronous reload owner in this daemon yet.
            let relays = if loopback_edge {
                Vec::new()
            } else {
                let paths = crate::paths::RuntimePaths::discover()
                    .map_err(|error| format!("herdr-link daemon: runtime paths: {error}"))?;
                super::relay_manifest::load_cached_pool(&paths, system_now_ms() / 1000).relays
            };
            super::ladder::TransportLadder::from_config(
                &config.edge_url,
                config.public_origin.as_deref(),
                config.link_upstream_origin.as_deref(),
                &config.workstation_id,
                proxy,
                &relays,
                super::ladder::DEFAULT_MAX_FAILURES_PER_ROUTE,
            )
            .map_err(|error| format!("herdr-link daemon: transport ladder error: {error}"))?
        }
    };
    if let Some(kind) = config.preferred_route_kind
        && !ladder.select_initial_route_kind(kind)
    {
        return Err(format!(
            "herdr-link daemon: requested initial transport {} is unavailable",
            kind.as_str()
        ));
    }
    // 1.2 S0: publish transport telemetry next to runtime-control.json.
    let telemetry_path = config
        .runtime_control_path
        .parent()
        .map(|dir| dir.join(super::telemetry::TELEMETRY_FILE));
    let (dial_admission, direct_recovery_semaphore) = match host_mode {
        Some(mode) => (mode.dial_admission, mode.direct_recovery_semaphore),
        None => (None, super::io_loop::global_direct_recovery_semaphore()),
    };
    let io_config = LinkIoConfig {
        edge_url,
        application_protocol: LINK_SUBPROTOCOL.to_owned(),
        device_auth: config.device_auth.clone(),
        device_name: config.device_name.clone(),
        socket: Default::default(),
        drain_ms: DAEMON_DRAIN_MS,
        offline_recycle_ms: super::io_loop::LINK_DEFAULT_OFFLINE_RECYCLE_MS,
        now_ms: Arc::new(system_now_ms),
        rng_sample: Arc::new(system_rng_sample),
        ladder: Some(ladder),
        telemetry_path,
        on_transport_state,
        lifetime_guard,
        direct_recovery_semaphore,
    };
    let io = LinkIoLoop::with_connector(
        io_config,
        transport,
        runner,
        Arc::new(super::io_loop::AdmissionGateConnector::new(dial_admission)),
    );

    let (sync_stop_tx, sync_stop_rx) = watch::channel(*stop_rx.borrow());
    let mut forward_rx = stop_rx.clone();
    let forward_tx = sync_stop_tx.clone();
    let stop_forward_task = tokio::spawn(async move {
        if *forward_rx.borrow() {
            let _ = forward_tx.send(true);
            return;
        }
        while forward_rx.changed().await.is_ok() {
            if *forward_rx.borrow() {
                let _ = forward_tx.send(true);
                break;
            }
        }
    });
    // Independent of the Relay WSS connection: pulls Edge revocation snapshots
    // every 60s (±5s jitter) and publishes/withdraws tailnet endpoint bindings
    // from the local runtime's loopback-verified state (1.5 P1 / A5c1, DG-1 B).
    let tailnet_sync_task = spawn_tailnet_sync_task(
        &config.workstation_id,
        &config.edge_url,
        config.link_upstream_origin.as_deref(),
        &config.runtime_endpoint,
        &config.device_auth,
        &config.runtime_token,
        Arc::clone(&manager),
        sync_stop_rx,
    );

    // RAII unwind/abort cleanup guard: if `io.run` panics or is cancelled inside
    // single-host mode, abort sibling tasks and break `RuntimeControlLoop`'s
    // internal polling task so repeated restarts never leak tasks or FDs.
    struct LinkDaemonCleanupGuard {
        runtime_control: Option<RuntimeControlLoop>,
        stop_tx: watch::Sender<bool>,
        stop_forward_task: Option<tokio::task::JoinHandle<()>>,
        tailnet_sync_task: Option<TailnetSyncHandle>,
    }

    impl Drop for LinkDaemonCleanupGuard {
        fn drop(&mut self) {
            let _ = self.stop_tx.send(true);
            if let Some(handle) = self.stop_forward_task.take() {
                handle.abort();
            }
            if let Some(handle) = self.tailnet_sync_task.take() {
                handle.task.abort();
            }
            if let Some(control) = self.runtime_control.take() {
                control.close();
            }
        }
    }

    let mut cleanup = LinkDaemonCleanupGuard {
        runtime_control,
        stop_tx: sync_stop_tx,
        stop_forward_task: Some(stop_forward_task),
        tailnet_sync_task,
    };

    let io_result = io.run(stop_rx).await;
    let tailnet_sync_task = cleanup.tailnet_sync_task.take();
    let stop_forward_task = cleanup.stop_forward_task.take();
    let runtime_control = cleanup.runtime_control.take();

    let exit = match io_result {
        Ok(kind) => kind,
        Err(LinkIoError::Runner(error)) => {
            shutdown_tailnet_sync_task(
                &cleanup.stop_tx,
                tailnet_sync_task,
                false,
                final_revocation_sync_timeout,
            )
            .await;
            if let Some(task) = stop_forward_task {
                task.abort();
            }
            if let Some(control) = runtime_control {
                control.close();
            }
            return Err(format!("herdr-link daemon: runner error: {error:?}"));
        }
        Err(error) => {
            shutdown_tailnet_sync_task(
                &cleanup.stop_tx,
                tailnet_sync_task,
                false,
                final_revocation_sync_timeout,
            )
            .await;
            if let Some(task) = stop_forward_task {
                task.abort();
            }
            if let Some(control) = runtime_control {
                control.close();
            }
            return Err(format!("herdr-link daemon: io error: {error:?}"));
        }
    };

    let _ = writeln!(
        io::stderr(),
        "[herdr-link-daemon] info exit kind={}",
        exit.as_str()
    );
    let run_final_revocation_sync = exit == LinkExitKind::AuthRejected;
    shutdown_tailnet_sync_task(
        &cleanup.stop_tx,
        tailnet_sync_task,
        run_final_revocation_sync,
        final_revocation_sync_timeout,
    )
    .await;
    if let Some(task) = stop_forward_task {
        task.abort();
    }
    if let Some(control) = runtime_control {
        control.close();
    }
    Ok(exit)
}

struct TailnetSyncHandle {
    worker: Arc<crate::tailnet_sync::TailnetSyncWorker>,
    task: tokio::task::JoinHandle<()>,
}

#[allow(clippy::too_many_arguments)]
fn spawn_tailnet_sync_task(
    workstation_id: &str,
    edge_url: &str,
    link_upstream_origin: Option<&str>,
    runtime_endpoint: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    runtime_token: &str,
    manager: Arc<RuntimeGenerationManager>,
    stop_rx: watch::Receiver<bool>,
) -> Option<TailnetSyncHandle> {
    if crate::config::normalize_device_id(workstation_id).is_err() {
        return None;
    }
    let edge_origin =
        match crate::tailnet_sync::derive_edge_http_origin(edge_url, link_upstream_origin) {
            Ok(origin) => origin,
            Err(error) => {
                let _ = writeln!(io::stderr(), "[herdr-link-tailnet-sync] warn {error}");
                return None;
            }
        };
    let default_endpoint = runtime_endpoint.to_owned();
    let resolver: crate::tailnet_sync::RuntimeEndpointResolver = Arc::new(move || {
        let active_id = manager.active_generation_id();
        let endpoint = manager
            .get_generation_spec(&active_id)
            .map(|spec| spec.endpoint)
            .unwrap_or_else(|| default_endpoint.clone());
        let fallback_gen = if active_id == DEFAULT_RUNTIME_GENERATION {
            None
        } else {
            Some(active_id)
        };
        (endpoint, fallback_gen)
    });
    let worker =
        match crate::tailnet_sync::TailnetSyncWorker::new(crate::tailnet_sync::TailnetSyncConfig {
            edge_origin,
            workstation_id: workstation_id.to_owned(),
            device_auth: device_auth.clone(),
            runtime_token: runtime_token.to_owned(),
            runtime_endpoint_resolver: resolver,
            clock: Arc::new(crate::tailnet_auth::SystemTailnetClock::new()),
            timer: Arc::new(crate::tailnet_sync::TokioSyncTimer),
            rng_sample: Arc::new(system_rng_sample),
            edge_timeout: crate::tailnet_sync::TAILNET_EDGE_HTTP_TIMEOUT,
            runtime_timeout: crate::tailnet_sync::TAILNET_RUNTIME_HTTP_TIMEOUT,
            binding_ttl_seconds: crate::tailnet_sync::TAILNET_BINDING_TTL_SECONDS,
        }) {
            Ok(worker) => Arc::new(worker),
            Err(error) => {
                let _ = writeln!(io::stderr(), "[herdr-link-tailnet-sync] warn {error}");
                return None;
            }
        };
    let task = tokio::spawn(Arc::clone(&worker).run(stop_rx));
    Some(TailnetSyncHandle { worker, task })
}

async fn shutdown_tailnet_sync_task(
    stop_tx: &watch::Sender<bool>,
    handle: Option<TailnetSyncHandle>,
    run_final_revocation_sync: bool,
    final_sync_timeout: std::time::Duration,
) {
    let _ = stop_tx.send(true);
    let Some(mut handle) = handle else {
        return;
    };
    if run_final_revocation_sync {
        // Cancel the periodic sync loop immediately (including any parked sleep
        // or stale/slow in-flight tick) so one bounded final revocation sync can
        // pull Edge's signed denial snapshot right away without exceeding the
        // shutdown bound.
        handle.task.abort();
        let _ = handle.task.await;
        match handle
            .worker
            .final_revocation_sync(final_sync_timeout)
            .await
        {
            crate::tailnet_sync::SyncStepOutcome::Completed {
                snapshot_synced, ..
            } => {
                let _ = writeln!(
                    io::stderr(),
                    "[herdr-link-daemon] info final-revocation-sync completed snapshot_synced={snapshot_synced}"
                );
            }
            crate::tailnet_sync::SyncStepOutcome::TailnetDisabled => {}
            crate::tailnet_sync::SyncStepOutcome::SkippedInFlight => {
                let _ = writeln!(
                    io::stderr(),
                    "[herdr-link-daemon] warn final-revocation-sync skipped_in_flight"
                );
            }
            crate::tailnet_sync::SyncStepOutcome::Error(err) => {
                let _ = writeln!(
                    io::stderr(),
                    "[herdr-link-daemon] warn final-revocation-sync failed error={err}"
                );
            }
        }
        return;
    }
    tokio::select! {
        _ = &mut handle.task => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {
            handle.task.abort();
            let _ = handle.task.await;
        }
    }
}

fn required(env_map: &HashMap<String, String>, name: &str) -> Result<String, DaemonConfigError> {
    match env_map.get(name) {
        Some(value) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        _ => Err(DaemonConfigError::Missing(name.to_owned())),
    }
}

fn optional_trimmed(env_map: &HashMap<String, String>, name: &str) -> Option<String> {
    env_map
        .get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn edge_url_is_loopback(edge_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(edge_url) else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn default_runtime_control_dir_for_instance(
    env_map: &HashMap<String, String>,
    instance: &crate::instance::InstanceId,
) -> PathBuf {
    if let Some(dir) = super::run::instance_config_dir(env_map, instance) {
        return dir;
    }
    if let Ok(path) = env::var("HERDR_MCP_CONFIG_DIR")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path.trim());
    }
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join(instance.config_leaf());
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join(instance.config_leaf())
}

fn default_prod_config_dir(env_map: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(xdg) = optional_trimmed(env_map, "XDG_CONFIG_HOME").or_else(|| {
        env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
    }) {
        return Some(PathBuf::from(xdg).join(crate::instance::DEFAULT_CONFIG_LEAF));
    }
    let home = optional_trimmed(env_map, "HOME")
        .or_else(|| optional_trimmed(env_map, "USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .map(PathBuf::from)
        })?;
    Some(
        home.join(".config")
            .join(crate::instance::DEFAULT_CONFIG_LEAF),
    )
}

fn new_boot_id() -> String {
    format!("boot-{}-{}", std::process::id(), system_now_ms())
}

/// Generation identity of the binary the host runs, validated once at startup.
///
/// Managed generations are immutable directories at
/// `runtime/generations/rust-<content-id>/` holding the installed `herdr-mcp`
/// image. A path is accepted only when the resolved executable really is that
/// directory's regular `herdr-mcp` file and the directory name and parent match
/// the managed layout (the invoked path itself may be the managed
/// `runtime/current/herdr-mcp` link). Anything else — development or test
/// build — keeps the `local-mcp-active` placeholder identity so an unmanaged
/// binary never claims a release generation.
pub(crate) fn managed_host_generation(executable: &Path) -> String {
    // `current_exe()` reports the *invoked* path, and every managed service/Link
    // starts through the `runtime/current/herdr-mcp` symlink, which is not itself
    // inside a generation directory. Resolve links first so what gets validated
    // is the real installed image.
    let Ok(executable) = std::fs::canonicalize(executable) else {
        return DEFAULT_RUNTIME_GENERATION.to_owned();
    };
    let executable = executable.as_path();
    let Some(generation_dir) = executable.parent() else {
        return DEFAULT_RUNTIME_GENERATION.to_owned();
    };
    let managed_generation = generation_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.starts_with("rust-") && *name != "rust-");
    let managed_root = generation_dir
        .parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|name| name == "generations");
    let installed_image = executable
        .file_name()
        .is_some_and(|name| name == "herdr-mcp" || name == "herdr-mcp.exe")
        && std::fs::symlink_metadata(generation_dir).is_ok_and(|metadata| metadata.is_dir())
        && std::fs::symlink_metadata(executable).is_ok_and(|metadata| metadata.is_file());
    match managed_generation {
        Some(generation) if managed_root && installed_image => generation.to_owned(),
        _ => DEFAULT_RUNTIME_GENERATION.to_owned(),
    }
}

const MAX_APP_LAYOUT_MARKER_BYTES: u64 = 64 * 1024;

#[derive(serde::Deserialize)]
struct SingleHostAppLayoutMarker {
    schema_version: u32,
    layout: String,
    stable_app_path: String,
    generation_id: String,
}

fn is_valid_managed_generation_id(generation_id: &str) -> bool {
    if !generation_id.starts_with("rust-") || generation_id == "rust-" {
        return false;
    }
    let mut components = Path::new(generation_id).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

fn managed_single_host_app_generation(
    executable: &Path,
    config_dir: &Path,
    env_generation: Option<&str>,
) -> Option<String> {
    let canonical_exe = std::fs::canonicalize(executable).ok()?;
    let exe_is_herdr = canonical_exe
        .file_name()
        .is_some_and(|name| name == "herdr-mcp")
        && std::fs::symlink_metadata(&canonical_exe).is_ok_and(|metadata| metadata.is_file());
    if !exe_is_herdr {
        return None;
    }

    let marker_path = config_dir.join("runtime").join("app-layout.json");
    let marker_meta = std::fs::metadata(&marker_path).ok()?;
    if !marker_meta.is_file() || marker_meta.len() > MAX_APP_LAYOUT_MARKER_BYTES {
        return None;
    }
    let marker_bytes = std::fs::read(&marker_path).ok()?;
    let marker: SingleHostAppLayoutMarker = serde_json::from_slice(&marker_bytes).ok()?;
    if marker.schema_version != 1
        || marker.layout != crate::service_manager::ServiceLayout::SingleHostAppV1.as_str()
        || marker.stable_app_path.trim().is_empty()
        || !is_valid_managed_generation_id(&marker.generation_id)
    {
        return None;
    }

    if let Some(env_gen) = env_generation
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && env_gen != marker.generation_id
    {
        return None;
    }

    let expected_app_exe = Path::new(&marker.stable_app_path)
        .join("Contents")
        .join("MacOS")
        .join("herdr-mcp");
    let canonical_expected = std::fs::canonicalize(&expected_app_exe).ok()?;
    if canonical_expected != canonical_exe {
        return None;
    }

    let generation_dir = config_dir
        .join("runtime")
        .join("generations")
        .join(&marker.generation_id);
    let generation_exe = generation_dir.join("herdr-mcp");
    let Ok(canonical_generation_dir) = std::fs::canonicalize(&generation_dir) else {
        return None;
    };
    let Ok(canonical_generation_exe) = std::fs::canonicalize(&generation_exe) else {
        return None;
    };
    let generation_present = std::fs::symlink_metadata(&generation_dir)
        .is_ok_and(|metadata| metadata.is_dir())
        && canonical_generation_exe.starts_with(&canonical_generation_dir)
        && canonical_generation_exe
            .file_name()
            .is_some_and(|name| name == "herdr-mcp")
        && std::fs::symlink_metadata(&canonical_generation_exe)
            .is_ok_and(|metadata| metadata.is_file());
    if !generation_present {
        return None;
    }

    Some(marker.generation_id)
}

/// Generation identity of the running host binary, supporting both the classic
/// `runtime/generations/rust-*/herdr-mcp` layout and the macOS
/// `single_host_app_v1` stable `Herdr MCP.app` bundle layout verified against
/// `<config_dir>/runtime/app-layout.json`.
pub(crate) fn managed_host_generation_for_config(
    executable: &Path,
    config_dir: &Path,
    env_generation: Option<&str>,
) -> String {
    let direct = managed_host_generation(executable);
    if direct != DEFAULT_RUNTIME_GENERATION {
        return direct;
    }
    managed_single_host_app_generation(executable, config_dir, env_generation)
        .unwrap_or_else(|| DEFAULT_RUNTIME_GENERATION.to_owned())
}

/// Resolve the base runtime generation for a fresh daemon start.
///
/// The env-default placeholder (`local-mcp-active`) must follow the exact
/// managed `runtime/current` generation whenever one exists; otherwise a fresh
/// first-owner setup leaves the control/active generation at the placeholder
/// while `runtime/current` is `rust-*`, and the strict dispatch fence refuses
/// every request with `runtime_generation_superseded_before_dispatch`. An
/// explicit configured generation is returned unchanged.
///
/// The link is read from exactly the path the dispatch fence compares against
/// (`<runtime-control dir>/runtime/current`), so this stays a managed-loopback
/// reconciliation and never invents a generation from an unrelated location.
fn resolve_daemon_base_generation(config: &LinkDaemonConfig) -> Result<String, String> {
    if config.runtime_generation != DEFAULT_RUNTIME_GENERATION {
        return Ok(config.runtime_generation.clone());
    }
    let managed_current_link = config
        .runtime_control_path
        .parent()
        .map(|dir| dir.join("runtime").join("current"));
    match managed_current_link
        .as_deref()
        .and_then(managed_generation_from_link)
    {
        Some(generation) => Ok(generation),
        // No managed runtime/current yet (pre-install or non-macos host): keep
        // the placeholder so the candidate still runs against its loopback MCP.
        None => Ok(DEFAULT_RUNTIME_GENERATION.to_owned()),
    }
}

/// Read `runtime/current` -> `rust-*` generation name, if present. Returns `None`
/// when the link is missing, unreadable, or does not point at a `rust-*`
/// generation, so a placeholder or foreign target is never adopted.
fn managed_generation_from_link(link: &Path) -> Option<String> {
    #[cfg(target_os = "windows")]
    if link.is_dir() {
        return std::fs::read_to_string(link.join("generation"))
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| value.starts_with("rust-"));
    }
    let target = std::fs::read_link(link).ok()?;
    let name = target.file_name()?.to_str()?.trim();
    name.starts_with("rust-").then(|| name.to_owned())
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn system_rng_sample() -> f64 {
    // Non-crypto sample for reconnect jitter only. Node uses Math.random().
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    (f64::from(nanos % 10_000) / 10_000.0).clamp(0.0, 1.0)
}

async fn wait_for_stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailnet_auth::TailnetClock;

    fn env(overrides: &[(&str, &str)]) -> HashMap<String, String> {
        let mut map = HashMap::from([
            (
                "HERDR_EDGE_URL".to_owned(),
                "wss://herdr-edge-dev.example/ws".to_owned(),
            ),
            ("HERDR_WORKSTATION_ID".to_owned(), "dev-w1".to_owned()),
            ("HERDR_LINK_TOKEN".to_owned(), "link-secret".to_owned()),
            ("HERDR_MCP_TOKEN".to_owned(), "runtime-secret".to_owned()),
        ]);
        for (key, value) in overrides {
            map.insert((*key).to_owned(), (*value).to_owned());
        }
        map
    }

    #[test]
    fn daemon_connect_edge_url_appends_workstation_id() {
        let cfg = read_link_daemon_config(&env(&[])).expect("config");
        let built = build_edge_url(&cfg.edge_url, &cfg.workstation_id).unwrap();
        assert_eq!(built, "wss://herdr-edge-dev.example/ws/dev-w1");
        // Bare /ws must not be used for production connect (Node parity).
        assert_ne!(built, cfg.edge_url);
    }

    /// 1.2/S6 follow-up: the daemon and the transport defaults must not drift
    /// apart — `daemon.rs` overrides `TransportConfig` with its own pair, so
    /// the same `heartbeat < silence` (design: `heartbeat <= silence/3`)
    /// invariant is pinned here too, plus equality with the transport pair.
    #[test]
    fn daemon_heartbeat_stays_within_the_silence_budget() {
        // Read the values the live `LinkTransportCore` would be built with
        // (`daemon.rs:348-354`) rather than asserting on constants directly.
        let heartbeat_ms = DAEMON_HEARTBEAT_MS;
        let max_silence_ms = DAEMON_MAX_SILENCE_MS;
        assert!(
            heartbeat_ms < max_silence_ms,
            "daemon heartbeat {heartbeat_ms}ms must be < silence {max_silence_ms}ms"
        );
        assert!(
            heartbeat_ms * 3 <= max_silence_ms,
            "design remedy is heartbeat <= silence/3: {heartbeat_ms}*3 must be <= {max_silence_ms}"
        );
        assert_eq!(
            heartbeat_ms,
            crate::link::transport::LINK_DEFAULT_HEARTBEAT_MS,
            "daemon and transport heartbeat defaults must not drift"
        );
        assert_eq!(
            max_silence_ms,
            crate::link::transport::LINK_DEFAULT_MAX_SILENCE_MS,
            "daemon and transport silence defaults must not drift"
        );
    }

    #[test]
    fn daemon_config_carries_runtime_version_into_base_identity() {
        let cfg = read_link_daemon_config(&env(&[("HERDR_RUNTIME_VERSION", "0.4.3-dev")]))
            .expect("config");
        assert_eq!(cfg.runtime_version.as_deref(), Some("0.4.3-dev"));
    }

    #[test]
    fn daemon_config_carries_a_bounded_device_display_name() {
        let cfg = read_link_daemon_config(&env(&[("HERDR_DEVICE_NAME", "  青闲的 MacBook Air  ")]))
            .expect("config");
        assert_eq!(cfg.device_name.as_deref(), Some("青闲的 MacBook Air"));

        let cfg = read_link_daemon_config(&env(&[("HERDR_DEVICE_NAME", &"😀".repeat(65))]))
            .expect("config");
        assert_eq!(cfg.device_name, None);
    }

    #[test]
    fn daemon_config_uses_current_runtime_identity_and_loopback_mcp_default() {
        let cfg = read_link_daemon_config(&env(&[])).expect("config");
        assert_eq!(cfg.contract_epoch, PUBLIC_CONTRACT_EPOCH);
        assert_eq!(cfg.contract_hash, PUBLIC_CONTRACT_HASH);
        assert_eq!(cfg.runtime_endpoint, LOCAL_MCP_DEFAULT_ENDPOINT);
        assert_eq!(cfg.runtime_version, None);
        assert_eq!(cfg.edge_url, "wss://herdr-edge-dev.example/ws");
        assert_eq!(cfg.workstation_id, "dev-w1");
        assert_eq!(cfg.preferred_route_kind, None);
    }

    #[test]
    fn daemon_config_rejects_the_previous_runtime_contract() {
        // Rollback activates the previous binary; the current binary must not
        // run a mixed/previous runtime contract from config.
        let error = read_link_daemon_config(&env(&[
            ("HERDR_CONTRACT_EPOCH", "2"),
            ("HERDR_CONTRACT_HASH", PREVIOUS_PUBLIC_CONTRACT_HASH),
        ]))
        .expect_err("previous runtime contract");
        assert!(
            error
                .to_string()
                .contains("not a supported public or rollback contract")
        );
    }

    #[test]
    fn daemon_config_accepts_only_bounded_initial_route_preferences() {
        let relay = read_link_daemon_config(&env(&[("HERDR_LINK_ROUTE", "relay")]))
            .expect("relay preference");
        assert_eq!(
            relay.preferred_route_kind,
            Some(super::super::ladder::TransportRouteKind::SharedRelay)
        );

        let auto = read_link_daemon_config(&env(&[("HERDR_LINK_ROUTE", "auto")]))
            .expect("auto preference");
        assert_eq!(auto.preferred_route_kind, None);

        let error = read_link_daemon_config(&env(&[("HERDR_LINK_ROUTE", "direct")]))
            .expect_err("unsupported preference");
        assert!(error.to_string().contains("must be auto or relay"));
    }

    #[test]
    fn daemon_config_fails_closed_on_missing_credentials() {
        for key in ["HERDR_LINK_TOKEN", "HERDR_MCP_TOKEN"] {
            let mut input = env(&[]);
            input.remove(key);
            let error = read_link_daemon_config(&input).expect_err("missing");
            assert!(error.to_string().contains(&format!("{key} is required")));
        }
    }

    #[test]
    fn daemon_config_rejects_non_websocket_edge_and_invalid_contract_pairs() {
        let https = read_link_daemon_config(&env(&[("HERDR_EDGE_URL", "https://example.com/ws")]))
            .expect_err("https");
        assert!(https.to_string().contains("wss:// or ws://"));

        let bad_hash = read_link_daemon_config(&env(&[(
            "HERDR_CONTRACT_HASH",
            &format!("sha256:{}", "0".repeat(64)),
        )]))
        .expect_err("bad hash");
        assert!(
            bad_hash
                .to_string()
                .contains("not a supported public or rollback contract")
        );

        let mismatched = read_link_daemon_config(&env(&[
            ("HERDR_CONTRACT_EPOCH", "1"),
            ("HERDR_CONTRACT_HASH", PUBLIC_CONTRACT_HASH),
        ]))
        .expect_err("mismatched");
        assert!(
            mismatched
                .to_string()
                .contains("not a supported public or rollback contract")
        );
    }

    #[test]
    fn daemon_config_accepts_frozen_epoch1_pair_for_supervised_rollback() {
        let cfg = read_link_daemon_config(&env(&[
            ("HERDR_CONTRACT_EPOCH", "1"),
            ("HERDR_CONTRACT_HASH", LEGACY_EPOCH1_CONTRACT_HASH),
        ]))
        .expect("epoch1");
        assert_eq!(cfg.contract_epoch, 1);
        assert_eq!(cfg.contract_hash, LEGACY_EPOCH1_CONTRACT_HASH);
    }

    #[test]
    fn daemon_config_validates_workstation_id() {
        let error = read_link_daemon_config(&env(&[("HERDR_WORKSTATION_ID", "bad/id")]))
            .expect_err("bad id");
        assert!(error.to_string().contains("WORKSTATION_ID is invalid"));
    }

    #[test]
    fn exit_status_maps_deliberate_stops_to_zero() {
        assert_eq!(exit_status_for_kind(LinkExitKind::Stopped), 0);
        assert_eq!(exit_status_for_kind(LinkExitKind::Superseded), 0);
        assert_eq!(exit_status_for_kind(LinkExitKind::AuthRejected), 0);
        assert_eq!(exit_status_for_kind(LinkExitKind::ContractRejected), 0);
        assert_eq!(exit_status_for_kind(LinkExitKind::MaxReconnect), 1);
        assert_eq!(exit_status_for_kind(LinkExitKind::FatalError), 1);
    }

    #[test]
    fn link_boundary_epoch_constants_agree_with_the_contract_owner() {
        let current = crate::contract::identity().expect("current contract identity");
        assert_eq!(PUBLIC_CONTRACT_EPOCH, u64::from(current.epoch));
        assert_eq!(PUBLIC_CONTRACT_HASH, current.hash);

        let previous = crate::contract::previous_identity().expect("previous contract identity");
        assert_eq!(PREVIOUS_PUBLIC_CONTRACT_EPOCH, u64::from(previous.epoch));
        assert_eq!(PREVIOUS_PUBLIC_CONTRACT_HASH, previous.hash);
        assert_ne!(PUBLIC_CONTRACT_HASH, PREVIOUS_PUBLIC_CONTRACT_HASH);
    }

    #[test]
    fn rollback_window_accepts_current_previous_and_frozen_epoch2_only() {
        assert!(is_runtime_rollback_compatible(
            PUBLIC_CONTRACT_EPOCH,
            PUBLIC_CONTRACT_HASH
        ));
        assert!(is_runtime_rollback_compatible(
            PREVIOUS_PUBLIC_CONTRACT_EPOCH,
            PREVIOUS_PUBLIC_CONTRACT_HASH
        ));
        assert!(is_runtime_rollback_compatible(
            2,
            LEGACY_EPOCH2_CONTRACT_HASH
        ));
        assert!(!is_runtime_rollback_compatible(
            PUBLIC_CONTRACT_EPOCH,
            PREVIOUS_PUBLIC_CONTRACT_HASH
        ));
        assert!(!is_runtime_rollback_compatible(
            PREVIOUS_PUBLIC_CONTRACT_EPOCH,
            LEGACY_EPOCH2_CONTRACT_HASH
        ));
    }

    #[test]
    fn staged_run_rejects_epoch1_without_cutting_production_link() {
        let cfg = read_link_daemon_config(&env(&[
            ("HERDR_CONTRACT_EPOCH", "1"),
            ("HERDR_CONTRACT_HASH", LEGACY_EPOCH1_CONTRACT_HASH),
        ]))
        .expect("epoch1 config");
        let error = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_link_daemon(cfg))
            .unwrap_err();
        assert!(error.contains("requires contract epoch 7"));
    }

    #[tokio::test]
    async fn candidate_assembly_wires_manager_control_and_runner_without_cli() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-link-daemon-assemble-{}-{}",
            std::process::id(),
            system_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let control_path = dir.join("runtime-control.json");
        let status_path = dir.join("runtime-status.json");
        let cfg = LinkDaemonConfig {
            edge_url: "wss://herdr-edge-dev.example/ws".to_owned(),
            workstation_id: "dev-w1".to_owned(),
            device_name: Some("Test Mac".to_owned()),
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "link-secret",
            ),
            runtime_token: "runtime-secret".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: DEFAULT_RUNTIME_GENERATION.to_owned(),
            runtime_version: Some("0.4.3-dev".to_owned()),
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: control_path.clone(),
            runtime_status_path: status_path.clone(),
            runtime_control_poll_ms: 1_000,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };

        let base = RuntimeGenerationSpec {
            generation: cfg.runtime_generation.clone(),
            endpoint: cfg.runtime_endpoint.clone(),
            expected_runtime_version: cfg.runtime_version.clone(),
            runtime_commit: None,
        };
        let manager = Arc::new(
            RuntimeGenerationManager::new(RuntimeGenerationManagerOptions::new(
                base.clone(),
                cfg.runtime_token.clone(),
                cfg.contract_hash.clone(),
            ))
            .expect("manager"),
        );
        assert_eq!(manager.name(), "runtime-generation-manager");
        assert_eq!(manager.active_generation_id(), "local-mcp-active");

        let control = RuntimeControlLoop::new(RuntimeControlLoopOptions {
            manager: Arc::clone(&manager),
            base: base.clone(),
            control_path: control_path.clone(),
            status_path: status_path.clone(),
            poll_interval_ms: Some(cfg.runtime_control_poll_ms),
            now_ms: None,
        });
        control.initialize().await.expect("initialize");
        assert!(control_path.is_file());
        assert!(status_path.is_file());

        let runner = LinkRunnerCore::new(
            RunnerConfig::new("dev-w1", "boot-test", 1),
            Arc::clone(&manager),
        );
        let transport = LinkTransportCore::new(
            "dev-w1",
            Some(0),
            ExponentialBackoff::new(BackoffOptions {
                base_ms: Some(5.0),
                max_ms: Some(5.0),
                factor: Some(1.0),
                jitter: Some(0.0),
            }),
            TransportConfig {
                transport_ping_ms: DAEMON_TRANSPORT_PING_MS,
                heartbeat_ms: DAEMON_HEARTBEAT_MS,
                handshake_timeout_ms: LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS,
                max_frame_bytes: LINK_DEFAULT_MAX_FRAME_BYTES,
                max_silence_ms: DAEMON_MAX_SILENCE_MS,
            },
        );
        let io = LinkIoLoop::production(
            LinkIoConfig {
                edge_url: cfg.edge_url,
                application_protocol: LINK_SUBPROTOCOL.to_owned(),
                device_auth: cfg.device_auth,
                device_name: cfg.device_name,
                socket: Default::default(),
                drain_ms: DAEMON_DRAIN_MS,
                offline_recycle_ms: crate::link::io_loop::LINK_DEFAULT_OFFLINE_RECYCLE_MS,
                now_ms: Arc::new(|| 0),
                rng_sample: Arc::new(|| 0.0),
                ladder: None,
                telemetry_path: None,
                on_transport_state: None,
                lifetime_guard: None,
                direct_recovery_semaphore: crate::link::io_loop::new_direct_recovery_semaphore(),
            },
            transport,
            runner,
        );
        // Construction succeeds; do not open a live edge socket in this unit.
        drop(io);
        control.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression for v0.4.6 #306: a fresh first-owner install seeds the default
    // runtime-control at the placeholder `local-mcp-active` while service install
    // has already switched `runtime/current` to an exact `rust-*` generation. The
    // strict dispatch fence then refuses the first remote request with
    // `runtime_generation_superseded_before_dispatch`. The daemon must derive the
    // base generation from the exact managed `runtime/current` when the env
    // default placeholder is in effect, so a fresh daemon starts aligned with the
    // exact generation the fence compares against.
    #[test]
    fn default_placeholder_generation_follows_exact_managed_runtime_current() {
        let home = std::env::temp_dir().join(format!(
            "herdr-daemon-gen-resolve-{}-{}",
            std::process::id(),
            system_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&home);
        // The fence reads the link at `<runtime-control dir>/runtime/current`, so
        // the scratch HOME must mirror the real config layout the daemon uses.
        let config_dir = home.join(".config/herdr-mcp");
        let runtime = config_dir.join("runtime");
        let generations = runtime.join("generations");
        let generation = generations.join("rust-9b9b9b9b9b9b9b9b");
        std::fs::create_dir_all(&generation).unwrap();
        std::fs::write(generation.join("herdr-mcp"), b"fake-binary").unwrap();
        let current = runtime.join("current");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("generations/rust-9b9b9b9b9b9b9b9b", &current).unwrap();
        }
        #[cfg(windows)]
        {
            std::fs::create_dir_all(&current).unwrap();
            std::fs::write(current.join("generation"), "rust-9b9b9b9b9b9b9b9b").unwrap();
        }

        // A fresh default daemon config (placeholder generation, managed loopback
        // endpoint) must resolve to the exact managed generation.
        let mut cfg = LinkDaemonConfig {
            edge_url: "wss://herdr-edge-dev.example/ws".to_owned(),
            workstation_id: "dev-w1".to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "link-secret",
            ),
            runtime_token: "runtime-secret".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: DEFAULT_RUNTIME_GENERATION.to_owned(),
            runtime_version: Some("0.4.3-dev".to_owned()),
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: config_dir.join("runtime-control.json"),
            runtime_status_path: config_dir.join("runtime-status.json"),
            runtime_control_poll_ms: 1_000,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };

        let resolved = resolve_daemon_base_generation(&cfg).expect("resolve");
        assert_eq!(resolved, "rust-9b9b9b9b9b9b9b9b");

        // An explicit configured generation is never rewritten.
        cfg.runtime_generation = "rust-explicit01".to_owned();
        assert_eq!(
            resolve_daemon_base_generation(&cfg).expect("explicit"),
            "rust-explicit01"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    // A fresh daemon with no managed runtime/current yet (pre-install or a
    // non-macos host) keeps the placeholder generation so the candidate still
    // runs against its loopback MCP instead of failing closed. A non-rust target
    // (e.g. a Node-era placeholder) is likewise never adopted.
    #[test]
    fn placeholder_generation_kept_when_managed_runtime_current_absent() {
        let home = std::env::temp_dir().join(format!(
            "herdr-daemon-gen-absent-{}-{}",
            std::process::id(),
            system_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let config_dir = home.join(".config/herdr-mcp");
        let runtime = config_dir.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("generations/stable-node-era", runtime.join("current")).unwrap();
        }
        #[cfg(windows)]
        {
            let current = runtime.join("current");
            std::fs::create_dir_all(&current).unwrap();
            std::fs::write(current.join("generation"), "stable-node-era").unwrap();
        }

        let cfg = LinkDaemonConfig {
            edge_url: "wss://herdr-edge-dev.example/ws".to_owned(),
            workstation_id: "dev-w1".to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "link-secret",
            ),
            runtime_token: "runtime-secret".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: DEFAULT_RUNTIME_GENERATION.to_owned(),
            runtime_version: None,
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: config_dir.join("runtime-control.json"),
            runtime_status_path: config_dir.join("runtime-status.json"),
            runtime_control_poll_ms: 1_000,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };

        assert_eq!(
            resolve_daemon_base_generation(&cfg).expect("resolve"),
            DEFAULT_RUNTIME_GENERATION
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    struct RevocationTestLocalApi {
        self_ip: std::net::Ipv4Addr,
        caller_ip: std::net::Ipv4Addr,
    }

    impl crate::tailnet_localapi::TailscaleLocalApi for RevocationTestLocalApi {
        fn status(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::tailnet_localapi::TailnetStatus,
                            crate::tailnet_localapi::LocalApiError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            let ip = self.self_ip;
            Box::pin(async move {
                Ok(crate::tailnet_localapi::TailnetStatus {
                    backend_state: "Running".to_owned(),
                    self_node_stable_id: "nSELF001CNTRL".to_owned(),
                    self_user_id: "987654321".to_owned(),
                    tailscale_ipv4s: vec![ip],
                })
            })
        }

        fn whois(
            &self,
            _peer_addr: std::net::SocketAddr,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::tailnet_localapi::TailnetWhoIs,
                            crate::tailnet_localapi::LocalApiError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            let caller_ip = self.caller_ip;
            Box::pin(async move {
                Ok(crate::tailnet_localapi::TailnetWhoIs {
                    node_stable_id: "nCALLER2CNTRL".to_owned(),
                    node_key: "nodekey:0123456789abcdef".to_owned(),
                    addresses: vec![std::net::IpAddr::V4(caller_ip)],
                    user_id: "987654321".to_owned(),
                    tags: vec![],
                    expired: false,
                    has_sharer: false,
                })
            })
        }
    }

    #[derive(Clone)]
    struct RevocationFakeEdgeHttp {
        clock: Arc<crate::tailnet_auth::test_support::FakeTailnetClock>,
        keys: Arc<crate::tailnet_auth::test_support::TestEd25519Keypair>,
        device_id: String,
        link_token: String,
        target_device_active: Arc<std::sync::atomic::AtomicBool>,
        revocation_seq: Arc<std::sync::atomic::AtomicU64>,
        sync_gate: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Notify>>>>,
        sync_started: Arc<tokio::sync::Notify>,
    }

    async fn revocation_fake_edge_sync(
        axum::extract::State(state): axum::extract::State<RevocationFakeEdgeHttp>,
        headers: axum::http::HeaderMap,
    ) -> impl axum::response::IntoResponse {
        use axum::http::{StatusCode, header::AUTHORIZATION};
        use serde_json::json;
        use std::sync::atomic::Ordering;

        let dev = headers
            .get(crate::tailnet_sync::WORKSTATION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim);
        let auth = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if dev != Some(state.device_id.as_str()) || auth != Some(state.link_token.as_str()) {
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
        let active = state.target_device_active.load(Ordering::SeqCst);
        let snapshot = crate::tailnet_auth::DirectRevocationSnapshot {
            v: 1,
            kid: state.keys.kid.clone(),
            iss: "https://edge.example.test".to_owned(),
            target_device_id: state.device_id.clone(),
            target_device_active: active,
            revocation_seq: seq,
            issued_at_ms: wall_now,
            valid_until_ms: wall_now + crate::tailnet_auth::DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
            deny_all: false,
            revoked_token_digests: vec![],
            revoked_caller_device_ids: vec![],
        };
        let envelope = state.keys.sign_revocation_snapshot(&snapshot);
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

    async fn revocation_fake_edge_binding(
        axum::extract::State(state): axum::extract::State<RevocationFakeEdgeHttp>,
    ) -> impl axum::response::IntoResponse {
        use axum::http::StatusCode;
        use serde_json::json;
        use std::sync::atomic::Ordering;

        if !state.target_device_active.load(Ordering::SeqCst) {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "ok": false, "code": "device_revoked" })),
            );
        }
        (
            StatusCode::OK,
            axum::Json(json!({
                "ok": true,
                "device_id": state.device_id,
                "unbound": false,
                "binding": null,
            })),
        )
    }

    #[allow(clippy::result_large_err)]
    async fn spawn_revocation_fake_ws_edge(
        device_id: String,
        revoke_trigger: Arc<tokio::sync::Notify>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

        let listener = tokio::net::TcpListener::bind(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            0,
        ))
        .await
        .unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            #[allow(clippy::result_large_err)]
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
            // Wait for Link's initial hello frame, then acknowledge it.
            while let Some(frame) = ws.next().await {
                if matches!(frame, Ok(Message::Text(_))) {
                    break;
                }
            }
            let ack = crate::relay::wire::encode_relay_message(
                &crate::relay::protocol::RelayMessage::HelloAck(
                    crate::relay::protocol::HelloAckMessage {
                        envelope: crate::relay::protocol::RelayEnvelope::new(device_id),
                        outcome: crate::relay::protocol::HelloAckOutcome::Success {
                            server_version: Some("edge-test".to_owned()),
                            edge_deployment_id: None,
                            capabilities: None,
                            reconnect: None,
                            resume: None,
                            completed: None,
                        },
                    },
                ),
                None,
            )
            .expect("hello_ack encodes");
            let _ = ws.send(Message::Text(ack.into())).await;
            revoke_trigger.notified().await;
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::from(4401),
                    reason: "device revoked".into(),
                }))
                .await;
            let _ = ws.flush().await;
        });
        (addr, handle)
    }

    async fn post_tailnet_discover_for_daemon_test(
        runtime: &crate::mcp_http::IsolatedTailnetRuntimeForSyncTest,
        token: &str,
    ) -> (u16, serde_json::Value) {
        use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
        use serde_json::json;

        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let client = CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap()
        });
        let resp = client
            .post(format!("http://{}/mcp", runtime.tailnet_addr))
            .header(HOST, &runtime.expected_tailnet_host)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .body(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": "disc-revoke",
                    "method": "server/discover",
                    "params": {}
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.unwrap();
        (status, body)
    }

    fn make_revocation_test_direct_token(
        keys: &crate::tailnet_auth::test_support::TestEd25519Keypair,
        target_device_id: &str,
        wall_now: u64,
        jti_suffix: &str,
    ) -> String {
        let claims = crate::tailnet_auth::DirectTokenClaims {
            v: 1,
            kid: keys.kid.clone(),
            jti: format!("dtok_{jti_suffix:0<32}"),
            iss: "https://edge.example.test".to_owned(),
            caller_device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW".to_owned(),
            caller_tailnet_node_id: "nCALLER2CNTRL".to_owned(),
            caller_tailnet_user_id: "987654321".to_owned(),
            target_device_id: target_device_id.to_owned(),
            iat_ms: wall_now,
            exp_ms: wall_now + 900_000,
            min_revocation_seq: 0,
        };
        keys.sign_direct_token(&claims)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn revocation_exit_pushes_device_revoked_to_local_runtime_immediately() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let target_dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let link_token = "r-revoke-test-link-secret";
        let root = crate::test_env::short_socket_base().join(format!(
            "herdr-link-final-revocation-main-{}-{}",
            std::process::id(),
            system_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let clock = Arc::new(crate::tailnet_auth::test_support::FakeTailnetClock::new(
            1_796_352_000_000,
            0,
        ));
        let keys = Arc::new(
            crate::tailnet_auth::test_support::TestEd25519Keypair::from_seed(
                "dtk-2026-12",
                [0x55; 32],
            ),
        );
        let local_api: Arc<dyn crate::tailnet_localapi::TailscaleLocalApi> =
            Arc::new(RevocationTestLocalApi {
                self_ip: Ipv4Addr::new(100, 64, 20, 10),
                caller_ip: Ipv4Addr::new(100, 64, 20, 11),
            });

        let runtime = crate::mcp_http::IsolatedTailnetRuntimeForSyncTest::spawn(
            &root,
            target_dev,
            "nSELF001CNTRL",
            "987654321",
            Ipv4Addr::new(100, 64, 20, 10),
            8773,
            Ipv4Addr::new(100, 64, 20, 11),
            "rust-rrevoke-gen",
            "default",
            clock.clone(),
            local_api,
        )
        .await;

        let edge_http_state = RevocationFakeEdgeHttp {
            clock: clock.clone(),
            keys: keys.clone(),
            device_id: target_dev.to_owned(),
            link_token: link_token.to_owned(),
            target_device_active: Arc::new(AtomicBool::new(true)),
            revocation_seq: Arc::new(AtomicU64::new(0)),
            sync_gate: Arc::new(tokio::sync::Mutex::new(None)),
            sync_started: Arc::new(tokio::sync::Notify::new()),
        };
        let http_listener =
            tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_app = axum::Router::new()
            .route(
                crate::tailnet_sync::EDGE_DIRECT_TOKENS_SYNC_PATH,
                axum::routing::get(revocation_fake_edge_sync),
            )
            .route(
                crate::tailnet_sync::EDGE_TAILNET_BINDING_PATH,
                axum::routing::post(revocation_fake_edge_binding),
            )
            .with_state(edge_http_state.clone());
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, http_app).await;
        });

        let revoke_trigger = Arc::new(tokio::sync::Notify::new());
        let (ws_addr, ws_task) =
            spawn_revocation_fake_ws_edge(target_dev.to_owned(), Arc::clone(&revoke_trigger)).await;

        let ws_base_url = format!("ws://{ws_addr}/ws");
        let ladder = super::super::ladder::TransportLadder::from_config(
            &ws_base_url,
            None,
            None,
            target_dev,
            None,
            &[],
            1,
        )
        .unwrap();
        let cfg = LinkDaemonConfig {
            edge_url: ws_base_url,
            workstation_id: target_dev.to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                link_token.to_owned(),
            ),
            runtime_token: runtime.runtime_token.clone(),
            runtime_endpoint: format!("http://{}/mcp", runtime.loopback_addr),
            runtime_generation: "rust-rrevoke-gen".to_owned(),
            runtime_version: None,
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: root.join("runtime-control.json"),
            runtime_status_path: root.join("runtime-status.json"),
            runtime_control_poll_ms: 1_000,
            public_origin: None,
            link_upstream_origin: Some(format!("http://{http_addr}")),
            preferred_route_kind: None,
            ladder: Some(ladder),
        };

        let (online_tx, mut online_rx) = watch::channel(false);
        let on_state: Arc<dyn Fn(&'static str) + Send + Sync> = Arc::new(move |state| {
            if state == super::super::telemetry::STATE_ONLINE {
                let _ = online_tx.send(true);
            }
        });
        let (_stop_tx, stop_rx) = watch::channel(false);
        let daemon_task = tokio::spawn(run_link_daemon_with_options(
            cfg,
            stop_rx,
            Some(on_state),
            crate::tailnet_sync::TAILNET_FINAL_REVOCATION_SYNC_TIMEOUT,
            None,
        ));

        // Wait for Link WSS to reach Online and initial tick 0 snapshot to arrive.
        // Allow 20s for multi-client TLS/root-store init and loopback health probes
        // under heavy Windows CI runner contention.
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            online_rx.wait_for(|&online| online),
        )
        .await
        .expect("Link should reach Online")
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !runtime.admission.summary().initialized {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("initial revocation snapshot should be delivered");

        // Pre-revoke direct-token call succeeds with HTTP 200.
        let token = make_revocation_test_direct_token(&keys, target_dev, clock.wall_ms(), "a1");
        let (status_before, body_before) =
            post_tailnet_discover_for_daemon_test(&runtime, &token).await;
        assert_eq!(
            status_before, 200,
            "pre-revoke call should succeed: {body_before}"
        );

        // Simulate Edge revocation: registry commits target_device_active=false,
        // then WorkstationDO closes WSS with 4401 ("device revoked").
        clock.advance_ms(1_000);
        edge_http_state
            .target_device_active
            .store(false, Ordering::SeqCst);
        revoke_trigger.notify_one();

        let exit = tokio::time::timeout(std::time::Duration::from_secs(5), daemon_task)
            .await
            .expect("daemon should exit after revocation")
            .unwrap()
            .expect("daemon should return Ok(AuthRejected)");
        assert_eq!(exit, LinkExitKind::AuthRejected);

        // Local runtime must IMMEDIATELY report device_revoked and reject the
        // pre-revoke direct token with HTTP 403 device_revoked.
        let summary = runtime.admission.summary();
        assert!(runtime.admission.is_target_device_revoked());
        assert_eq!(summary.target_device_active, Some(false));
        assert_eq!(summary.revocation_seq, Some(2));

        let (status_after, body_after) =
            post_tailnet_discover_for_daemon_test(&runtime, &token).await;
        assert_eq!(
            status_after, 403,
            "post-revocation call must immediately return 403: {body_after}"
        );
        assert_eq!(body_after["error"]["data"]["code"], "device_revoked");
        assert_eq!(
            body_after["error"]["data"]["delivery_state"],
            "not_delivered"
        );

        ws_task.abort();
        http_task.abort();
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn revocation_exit_final_sync_timeout_still_fails_closed_without_blocking_shutdown() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let target_dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let link_token = "r-revoke-timeout-link-secret";
        let root = crate::test_env::short_socket_base().join(format!(
            "herdr-link-final-revocation-timeout-{}-{}",
            std::process::id(),
            system_now_ms()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let clock = Arc::new(crate::tailnet_auth::test_support::FakeTailnetClock::new(
            1_796_352_000_000,
            0,
        ));
        let keys = Arc::new(
            crate::tailnet_auth::test_support::TestEd25519Keypair::from_seed(
                "dtk-2026-12",
                [0x66; 32],
            ),
        );
        let local_api: Arc<dyn crate::tailnet_localapi::TailscaleLocalApi> =
            Arc::new(RevocationTestLocalApi {
                self_ip: Ipv4Addr::new(100, 64, 20, 10),
                caller_ip: Ipv4Addr::new(100, 64, 20, 11),
            });

        let runtime = crate::mcp_http::IsolatedTailnetRuntimeForSyncTest::spawn(
            &root,
            target_dev,
            "nSELF001CNTRL",
            "987654321",
            Ipv4Addr::new(100, 64, 20, 10),
            8773,
            Ipv4Addr::new(100, 64, 20, 11),
            "rust-rrevoke-gen",
            "default",
            clock.clone(),
            local_api,
        )
        .await;

        let edge_http_state = RevocationFakeEdgeHttp {
            clock: clock.clone(),
            keys: keys.clone(),
            device_id: target_dev.to_owned(),
            link_token: link_token.to_owned(),
            target_device_active: Arc::new(AtomicBool::new(true)),
            revocation_seq: Arc::new(AtomicU64::new(0)),
            sync_gate: Arc::new(tokio::sync::Mutex::new(None)),
            sync_started: Arc::new(tokio::sync::Notify::new()),
        };
        let http_listener =
            tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_app = axum::Router::new()
            .route(
                crate::tailnet_sync::EDGE_DIRECT_TOKENS_SYNC_PATH,
                axum::routing::get(revocation_fake_edge_sync),
            )
            .route(
                crate::tailnet_sync::EDGE_TAILNET_BINDING_PATH,
                axum::routing::post(revocation_fake_edge_binding),
            )
            .with_state(edge_http_state.clone());
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, http_app).await;
        });

        let revoke_trigger = Arc::new(tokio::sync::Notify::new());
        let (ws_addr, ws_task) =
            spawn_revocation_fake_ws_edge(target_dev.to_owned(), Arc::clone(&revoke_trigger)).await;

        let ws_base_url = format!("ws://{ws_addr}/ws");
        let ladder = super::super::ladder::TransportLadder::from_config(
            &ws_base_url,
            None,
            None,
            target_dev,
            None,
            &[],
            1,
        )
        .unwrap();
        let cfg = LinkDaemonConfig {
            edge_url: ws_base_url,
            workstation_id: target_dev.to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                link_token.to_owned(),
            ),
            runtime_token: runtime.runtime_token.clone(),
            runtime_endpoint: format!("http://{}/mcp", runtime.loopback_addr),
            runtime_generation: "rust-rrevoke-gen".to_owned(),
            runtime_version: None,
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: root.join("runtime-control.json"),
            runtime_status_path: root.join("runtime-status.json"),
            runtime_control_poll_ms: 1_000,
            public_origin: None,
            link_upstream_origin: Some(format!("http://{http_addr}")),
            preferred_route_kind: None,
            ladder: Some(ladder),
        };

        let (online_tx, mut online_rx) = watch::channel(false);
        let on_state: Arc<dyn Fn(&'static str) + Send + Sync> = Arc::new(move |state| {
            if state == super::super::telemetry::STATE_ONLINE {
                let _ = online_tx.send(true);
            }
        });
        let (_stop_tx, stop_rx) = watch::channel(false);
        let final_sync_bound = std::time::Duration::from_millis(250);
        let daemon_task = tokio::spawn(run_link_daemon_with_options(
            cfg,
            stop_rx,
            Some(on_state),
            final_sync_bound,
            None,
        ));

        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            online_rx.wait_for(|&online| online),
        )
        .await
        .expect("Link should reach Online")
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !runtime.admission.summary().initialized {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("initial revocation snapshot should be delivered");

        let token = make_revocation_test_direct_token(&keys, target_dev, clock.wall_ms(), "b1");
        let (status_before, body_before) =
            post_tailnet_discover_for_daemon_test(&runtime, &token).await;
        assert_eq!(
            status_before, 200,
            "pre-revoke call should succeed: {body_before}"
        );
        assert_eq!(runtime.admission.summary().revocation_seq, Some(1));

        // Block Edge /sync indefinitely so the final sync hits the hard timeout bound.
        let hang_gate = Arc::new(tokio::sync::Notify::new());
        *edge_http_state.sync_gate.lock().await = Some(Arc::clone(&hang_gate));
        edge_http_state
            .target_device_active
            .store(false, Ordering::SeqCst);

        let started = std::time::Instant::now();
        revoke_trigger.notify_one();

        let exit = tokio::time::timeout(std::time::Duration::from_secs(3), daemon_task)
            .await
            .expect("shutdown must not hang past the final-sync bound")
            .unwrap()
            .expect("daemon should return Ok(AuthRejected)");
        let elapsed = started.elapsed();
        assert_eq!(exit, LinkExitKind::AuthRejected);
        assert!(
            elapsed >= final_sync_bound && elapsed < std::time::Duration::from_secs(2),
            "shutdown must stay tightly bounded by final_sync_bound (got {elapsed:?})"
        );

        // Failed/timed-out final sync must never extend admission freshness; once
        // the original 5-minute snapshot window expires, tailnet fails closed (503).
        assert_eq!(runtime.admission.summary().revocation_seq, Some(1));
        clock.advance_ms(crate::tailnet_auth::REVOCATION_SYNC_MAX_AGE_MS + 1_000);
        let (status_expired, body_expired) =
            post_tailnet_discover_for_daemon_test(&runtime, &token).await;
        assert_eq!(
            status_expired, 503,
            "expired snapshot must fail closed with 503: {body_expired}"
        );
        assert_eq!(
            body_expired["error"]["data"]["code"],
            "tailnet_revocation_sync_unavailable"
        );
        assert_eq!(
            body_expired["error"]["data"]["delivery_state"],
            "not_delivered"
        );

        hang_gate.notify_waiters();
        ws_task.abort();
        http_task.abort();
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1-4C: an in-process host Link must describe the generation of the binary
    /// it runs inside. `runtime-control.json` belongs to the separate `link run`
    /// owner and must never relabel the host's Edge hello or create a status
    /// plane the host does not own.
    #[tokio::test]
    async fn host_mode_link_reports_its_own_generation_and_ignores_runtime_control() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-link-host-pin-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        // The host-mode Link shares the single-owner lock with its sockets.
        let owner_lock = match crate::link::ownership::LinkOwnerLock::try_acquire(
            &root,
            "single_host",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            None,
        )
        .expect("lock probe must not error")
        {
            crate::link::ownership::LinkOwnerLockStatus::Acquired(lock) => Arc::new(lock),
            other => panic!("test must own the Link lock, got {other:?}"),
        };
        let control_path = root.join("runtime-control.json");
        let status_path = root.join("runtime-status.json");

        // A healthy, contract-compatible local runtime: if host mode regressed
        // and ingested runtime-control, registering and activating the alternate
        // generation below would actually succeed and change the Edge hello.
        let catalog = vec![serde_json::json!({
            "name": "herdr_inspect",
            "description": "isolated p14c runtime",
            "inputSchema": { "type": "object", "properties": {} },
        })];
        let contract_hash = crate::relay::contract::compute_contract_hash(&catalog).unwrap();
        let runtime_endpoint = {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let catalog = catalog.clone();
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
                        let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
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

        std::fs::write(
            &control_path,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "revision": 9,
                "desired_active": "rust-hijacked",
                "generations": [
                    { "generation": DEFAULT_RUNTIME_GENERATION, "endpoint": runtime_endpoint },
                    { "generation": "rust-hijacked", "endpoint": runtime_endpoint },
                ],
            }))
            .unwrap(),
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge_addr = listener.local_addr().unwrap();
        let hello_generation: Arc<tokio::sync::Mutex<Option<String>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let hello_for_server = Arc::clone(&hello_generation);
        let edge_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            #[allow(clippy::result_large_err)]
            let callback = |_req: &Request, response: Response| {
                let (parts, body) = response.into_parts();
                let mut response = Response::from_parts(parts, body);
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    super::super::socket_driver::LINK_SUBPROTOCOL
                        .parse()
                        .expect("header value"),
                );
                Ok(response)
            };
            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                return;
            };
            while let Some(Ok(frame)) = ws.next().await {
                let Message::Text(text) = frame else { continue };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                *hello_for_server.lock().await = value
                    .get("runtime")
                    .and_then(|runtime| runtime.get("runtime_generation"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                break;
            }
            let _ = ws.close(None).await;
        });

        let cfg = LinkDaemonConfig {
            edge_url: format!("ws://{edge_addr}/ws"),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "p14c-link-token",
            ),
            runtime_token: "p14c-runtime-token".to_owned(),
            runtime_endpoint,
            runtime_generation: DEFAULT_RUNTIME_GENERATION.to_owned(),
            runtime_version: None,
            contract_epoch: PUBLIC_CONTRACT_EPOCH,
            contract_hash,
            runtime_control_path: control_path.clone(),
            runtime_status_path: status_path.clone(),
            runtime_control_poll_ms: 100,
            public_origin: None,
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let daemon_task = tokio::spawn(run_link_daemon_with_options(
            cfg,
            stop_rx,
            None,
            crate::tailnet_sync::TAILNET_FINAL_REVOCATION_SYNC_TIMEOUT,
            Some(HostLinkMode {
                generation: DEFAULT_RUNTIME_GENERATION.to_owned(),
                dial_admission: None,
                owner_lock: Arc::clone(&owner_lock),
                direct_recovery_semaphore: crate::link::io_loop::new_direct_recovery_semaphore(),
            }),
        ));

        let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(generation) = hello_generation.lock().await.clone() {
                    break generation;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("host-mode Link must reach the fake Edge hello");
        assert_eq!(
            observed, DEFAULT_RUNTIME_GENERATION,
            "the in-process Link must report the running host generation, not the control document's desired generation"
        );

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), daemon_task).await;
        assert!(
            !status_path.exists(),
            "the in-process host Link must not own the external runtime-control status plane"
        );
        edge_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1-4C: the host's reported generation is captured from the running image
    /// and only accepted when that image really is a managed generation file.
    #[test]
    fn managed_host_generation_requires_the_installed_image_inside_a_generation() {
        let root = std::env::temp_dir().join(format!(
            "herdr-managed-generation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let generation_dir = root.join("runtime").join("generations").join("rust-abc123");
        std::fs::create_dir_all(&generation_dir).unwrap();
        let installed = generation_dir.join("herdr-mcp");
        std::fs::write(&installed, b"image").unwrap();

        assert_eq!(managed_host_generation(&installed), "rust-abc123");

        // Production start path: the service/Link executes the
        // `runtime/current/herdr-mcp` symlink, so `current_exe()` is not itself
        // inside a generation directory. The resolved image still is.
        #[cfg(unix)]
        {
            let current_link = root.join("runtime").join("current");
            std::os::unix::fs::symlink(&generation_dir, &current_link).unwrap();
            assert_eq!(
                managed_host_generation(&current_link.join("herdr-mcp")),
                "rust-abc123"
            );
            std::fs::remove_file(&current_link).unwrap();
        }

        // An unmanaged or misnamed image never claims a release generation.
        let elsewhere = root.join("elsewhere").join("herdr-mcp");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, b"image").unwrap();
        assert_eq!(
            managed_host_generation(&elsewhere),
            DEFAULT_RUNTIME_GENERATION
        );

        let wrong_name = generation_dir.join("other-binary");
        std::fs::write(&wrong_name, b"image").unwrap();
        assert_eq!(
            managed_host_generation(&wrong_name),
            DEFAULT_RUNTIME_GENERATION
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1-4C D2: `runtime/current/herdr-mcp` is the only production start path.
    /// Launch a real process through such a link and assert the generation that
    /// process captures for itself.
    #[cfg(unix)]
    #[test]
    fn managed_host_generation_is_captured_when_launched_through_runtime_current() {
        let exe = std::env::current_exe().expect("test binary path");
        let root = std::env::temp_dir().join(format!(
            "herdr-generation-launch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let generation_dir = root.join("runtime").join("generations").join("rust-launch");
        std::fs::create_dir_all(&generation_dir).unwrap();
        // A real copy: the managed layout check validates the resolved image, so
        // an image that only links back out of the generation directory must not
        // claim the generation.
        std::fs::copy(&exe, generation_dir.join("herdr-mcp")).unwrap();
        let current_link = root.join("runtime").join("current");
        std::os::unix::fs::symlink(&generation_dir, &current_link).unwrap();

        let output = std::process::Command::new(current_link.join("herdr-mcp"))
            .args([
                "--exact",
                "link::daemon::tests::managed_host_generation_child_probe",
                "--nocapture",
            ])
            .env("HERDR_EXPECT_GENERATION", "rust-launch")
            .output()
            .expect("launch the runtime/current symlink");
        assert!(
            output.status.success(),
            "the launched probe must pass; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the launched probe must actually run; stdout={}",
            String::from_utf8_lossy(&output.stdout)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Child half of the symbolic-launch test: runs inside a process that was
    /// started through `runtime/current/herdr-mcp`.
    #[test]
    fn managed_host_generation_child_probe() {
        let Ok(expected) = std::env::var("HERDR_EXPECT_GENERATION") else {
            return; // Not launched by the parent test.
        };
        let captured =
            managed_host_generation(&std::env::current_exe().expect("child executable path"));
        assert_eq!(
            captured, expected,
            "a launch through runtime/current must capture the real generation"
        );
    }

    #[test]
    fn managed_host_generation_accepts_verified_single_host_app_v1_bundle() {
        let root = std::env::temp_dir().join(format!(
            "herdr-managed-app-generation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let config_dir = root.join("config");
        let generation_dir = config_dir
            .join("runtime")
            .join("generations")
            .join("rust-a9d3ab064684f89a");
        std::fs::create_dir_all(&generation_dir).unwrap();
        std::fs::write(generation_dir.join("herdr-mcp"), b"image").unwrap();

        let app_bundle = root.join("Applications").join("Herdr MCP.app");
        let app_macos = app_bundle.join("Contents").join("MacOS");
        std::fs::create_dir_all(&app_macos).unwrap();
        let app_exe = app_macos.join("herdr-mcp");
        std::fs::write(&app_exe, b"image").unwrap();

        let marker = serde_json::json!({
            "schema_version": 1,
            "layout": "single_host_app_v1",
            "stable_app_path": app_bundle.to_string_lossy(),
            "generation_id": "rust-a9d3ab064684f89a",
            "manifest_sha256": "deadbeef",
            "executable_sha256": "cafebabe",
            "cdhash": "1234",
            "certificate_fingerprint": "ABCD",
            "designated_requirement": "identifier \"dev.herdr.mcp\""
        });
        std::fs::write(
            config_dir.join("runtime").join("app-layout.json"),
            serde_json::to_vec_pretty(&marker).unwrap(),
        )
        .unwrap();

        // Real single_host_app_v1 launch with matching env generation.
        assert_eq!(
            managed_host_generation_for_config(
                &app_exe,
                &config_dir,
                Some("rust-a9d3ab064684f89a"),
            ),
            "rust-a9d3ab064684f89a"
        );

        // Also works when env generation is omitted for the verified app bundle.
        assert_eq!(
            managed_host_generation_for_config(&app_exe, &config_dir, None),
            "rust-a9d3ab064684f89a"
        );

        // Mismatched env generation is rejected.
        assert_eq!(
            managed_host_generation_for_config(&app_exe, &config_dir, Some("rust-other0000000000"),),
            DEFAULT_RUNTIME_GENERATION
        );

        // Unmanaged dev/test binary on the same machine must never claim the app generation.
        let elsewhere = root.join("elsewhere").join("herdr-mcp");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, b"image").unwrap();
        assert_eq!(
            managed_host_generation_for_config(
                &elsewhere,
                &config_dir,
                Some("rust-a9d3ab064684f89a"),
            ),
            DEFAULT_RUNTIME_GENERATION
        );

        // Missing generation image in runtime/generations/<id> is rejected.
        std::fs::remove_file(generation_dir.join("herdr-mcp")).unwrap();
        assert_eq!(
            managed_host_generation_for_config(
                &app_exe,
                &config_dir,
                Some("rust-a9d3ab064684f89a"),
            ),
            DEFAULT_RUNTIME_GENERATION
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn managed_host_generation_accepts_single_host_app_v1_generation_symlink() {
        let root = std::env::temp_dir().join(format!(
            "herdr-managed-app-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let config_dir = root.join("config");
        let generation_dir = config_dir
            .join("runtime")
            .join("generations")
            .join("rust-6840e323b62c5bf7");
        let archived_macos = generation_dir
            .join("Herdr MCP.app")
            .join("Contents")
            .join("MacOS");
        std::fs::create_dir_all(&archived_macos).unwrap();
        std::fs::write(archived_macos.join("herdr-mcp"), b"image").unwrap();
        std::os::unix::fs::symlink(
            "Herdr MCP.app/Contents/MacOS/herdr-mcp",
            generation_dir.join("herdr-mcp"),
        )
        .unwrap();

        let app_bundle = root.join("Applications").join("Herdr MCP.app");
        let app_macos = app_bundle.join("Contents").join("MacOS");
        std::fs::create_dir_all(&app_macos).unwrap();
        let app_exe = app_macos.join("herdr-mcp");
        std::fs::write(&app_exe, b"image").unwrap();

        let marker = serde_json::json!({
            "schema_version": 1,
            "layout": "single_host_app_v1",
            "stable_app_path": app_bundle.to_string_lossy(),
            "generation_id": "rust-6840e323b62c5bf7",
        });
        std::fs::write(
            config_dir.join("runtime").join("app-layout.json"),
            serde_json::to_vec_pretty(&marker).unwrap(),
        )
        .unwrap();

        assert_eq!(
            managed_host_generation_for_config(
                &app_exe,
                &config_dir,
                Some("rust-6840e323b62c5bf7"),
            ),
            "rust-6840e323b62c5bf7"
        );

        // Symlink escaping the generation directory must fail closed.
        let outside_exe = root.join("outside").join("herdr-mcp");
        std::fs::create_dir_all(outside_exe.parent().unwrap()).unwrap();
        std::fs::write(&outside_exe, b"image").unwrap();
        std::fs::remove_file(generation_dir.join("herdr-mcp")).unwrap();
        std::os::unix::fs::symlink(&outside_exe, generation_dir.join("herdr-mcp")).unwrap();
        assert_eq!(
            managed_host_generation_for_config(
                &app_exe,
                &config_dir,
                Some("rust-6840e323b62c5bf7"),
            ),
            DEFAULT_RUNTIME_GENERATION
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
