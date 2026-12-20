//! Foreground `herdr-mcp link run` entry for a staged Rust Link candidate.
//!
//! Loads credentials with Node `macos-daemon.ts` parity (env override, then
//! the platform device-credential store for the link secret, then the managed
//! local service credential for `HERDR_MCP_TOKEN`). This path never mutates
//! service ownership, `runtime/current`, or production Link ownership.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::config::{Config, resolve_runtime_port};
use crate::instance::{DEFAULT_RUNTIME_PORT, InstanceId};
use crate::paths::RuntimePaths;

use super::daemon::{
    DaemonConfigError, LinkDaemonConfig, read_link_daemon_config_with_auth, run_link_daemon,
};
use super::local_mcp::{default_endpoint_for_port, endpoint_targets_port};

/// Default Keychain service for Rust Link soak/candidate (epoch-2 Edge).
///
/// Node canary still uses `herdr-edge-dev-link-secret` against edge-dev. Rust
/// `link run` requires public contract epoch 2, so defaults follow edge-prod.
pub const MACOS_LINK_KEYCHAIN_SERVICE: &str = crate::device_auth::LEGACY_LINK_CREDENTIAL_SERVICE;
/// Legacy fallback Edge WSS URL for Rust Link when no instance-specific
/// canonical public origin has been configured yet. New installations should
/// persist `[edge].public_origin` during setup instead of relying on this.
pub const MACOS_DEFAULT_EDGE_URL: &str = "wss://herdr-edge-prod.whshang.workers.dev/ws";
/// Default workstation id for foreground `link run` without env overrides.
pub const MACOS_DEFAULT_WORKSTATION_ID: &str = "dev-rust-link-candidate";
/// Historical DEV Edge Worker host. The default Rust Link credential is the
/// production item, so that credential must never be loaded for this host.
const LEGACY_DEV_EDGE_HOST: &str = "herdr-edge-dev.whshang.workers.dev";

const SERVER_PLIST_REL: &str = "Library/LaunchAgents/dev.herdr-mcp.server.plist";

/// CLI entry: load config and run the staged daemon in the foreground.
pub fn run() -> Result<ExitCode, String> {
    #[cfg(target_os = "macos")]
    precheck_bridge_admission_from_env(&env_map_from_process())?;
    let mut config = load_link_run_config().map_err(|error| error.to_string())?;
    let lock_dir = config
        .runtime_control_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    #[cfg(target_os = "macos")]
    crate::updater::precheck_bridge_admission_for_link_start(&[lock_dir.as_path()])
        .map_err(|error| format!("herdr-mcp link run: {error}"))?;
    let _owner_lock = match super::ownership::LinkOwnerLock::try_acquire(
        &lock_dir,
        "link_run",
        &config.workstation_id,
        None,
    )? {
        super::ownership::LinkOwnerLockStatus::Acquired(lock) => lock,
        super::ownership::LinkOwnerLockStatus::HeldBy(Some(holder)) => {
            return Err(format!(
                "herdr-mcp link run: refusing duplicate Link connection; {} pid={} already owns Link for {} in {}",
                holder.owner,
                holder.pid,
                holder.workstation_id,
                lock_dir.display()
            ));
        }
        super::ownership::LinkOwnerLockStatus::HeldBy(None) => {
            return Err(format!(
                "herdr-mcp link run: refusing duplicate Link connection; another process already holds Link owner lock in {}",
                lock_dir.display()
            ));
        }
    };
    // Reachable incompatible Edges always fail closed. The only deferable case
    // is direct transport unavailability when a qualified Relay route is
    // actually available. Qualified means either the compiled mainland-UAT
    // baseline or a validated signed remote pool. Authenticated Edge hello
    // remains the final runtime-contract fence after Relay transport succeeds.
    if let Err(error) = super::edge_contract::probe_edge_contract_for_rust_link(&config.edge_url) {
        let relay_available = validated_relay_route_available(&config)?;
        if should_defer_contract_probe_to_hello(&error, relay_available) {
            eprintln!(
                "[herdr-link] warn direct Edge /health is unreachable; using a qualified Relay route and deferring the final runtime-contract fence to authenticated Edge hello"
            );
        } else {
            return Err(format!("herdr-mcp link run: {error}"));
        }
    }
    maybe_self_claim_on_startup_in(&lock_dir, &mut config);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("herdr-mcp link run: tokio runtime: {error}"))?;
    let code = runtime
        .block_on(run_link_daemon(config))
        .map_err(|error| format!("herdr-mcp link run: {error}"))?;
    Ok(ExitCode::from(code as u8))
}

#[cfg(target_os = "macos")]
fn precheck_bridge_admission_from_env(env_map: &HashMap<String, String>) -> Result<(), String> {
    let mut dirs = Vec::<PathBuf>::new();
    if let Ok(instance) = resolve_link_instance(env_map)
        && let Some(dir) = instance_config_dir(env_map, &instance)
    {
        dirs.push(dir);
    } else if let Some(dir) = optional_trimmed(env_map, "HERDR_MCP_CONFIG_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(dir) = optional_trimmed(env_map, "HERDR_MCP_STATE_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(dir) = optional_trimmed(env_map, "HERDR_RUNTIME_CONTROL_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(control_path) = optional_trimmed(env_map, "HERDR_RUNTIME_CONTROL_PATH")
        && let Some(parent) = Path::new(&control_path).parent()
        && !parent.as_os_str().is_empty()
    {
        dirs.push(parent.to_path_buf());
    }
    let dir_refs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    crate::updater::precheck_bridge_admission_for_link_start(&dir_refs)
        .map_err(|error| format!("herdr-mcp link run: {error}"))
}

fn should_defer_contract_probe_to_hello(
    error: &super::edge_contract::EdgeContractError,
    relay_available: bool,
) -> bool {
    relay_available && error.is_transport_unavailable()
}

fn validated_relay_route_available(config: &LinkDaemonConfig) -> Result<bool, String> {
    let paths = RuntimePaths::discover()
        .map_err(|error| format!("herdr-mcp link run: runtime paths: {error}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0);
    let pool = super::relay_manifest::load_cached_pool(&paths, now);
    validated_relay_route_available_for_pool(config, &pool)
}

fn validated_relay_route_available_for_pool(
    config: &LinkDaemonConfig,
    pool: &super::relay_manifest::RelayPoolLoad,
) -> Result<bool, String> {
    if !relay_pool_can_bridge_direct_outage(pool) {
        return Ok(false);
    }
    let routes = super::ladder::build_ladder_routes(
        &config.edge_url,
        config.public_origin.as_deref(),
        config.link_upstream_origin.as_deref(),
        &config.workstation_id,
        None,
        &pool.relays,
    )
    .map_err(|error| format!("herdr-mcp link run: transport ladder error: {error}"))?;
    Ok(routes
        .iter()
        .any(|route| route.kind == super::ladder::TransportRouteKind::SharedRelay))
}

fn relay_pool_can_bridge_direct_outage(pool: &super::relay_manifest::RelayPoolLoad) -> bool {
    !pool.relays.is_empty() && matches!(pool.source, "embedded" | "cached-remote")
}

/// True only when explicit Edge configuration is present in `config` or
/// `env_map`. Single-host mode uses this for lazy Link initialization so a
/// workstation without Edge config never spawns a Link task or touches
/// production Edge/Keychain defaults.
pub(crate) fn host_edge_config_present(config: &Config, env_map: &HashMap<String, String>) -> bool {
    optional_trimmed(env_map, "HERDR_EDGE_URL").is_some()
        || config.edge_public_origin.is_some()
        || config.edge_link_upstream_origin.is_some()
        || config.edge_device_id.is_some()
}

/// Build a Link daemon configuration for P1-1 single-host candidate mode.
///
/// Lazy: returns `Ok(None)` when no Edge configuration exists.
/// Isolated: always binds `HERDR_MCP_ENDPOINT` to this host's `bound_port`,
/// uses the host's in-memory `runtime_token`, keeps `runtime-control` inside
/// `paths.config_dir`, loads named-instance device credentials strictly from
/// `paths.config_dir` via A5f-2's isolated credential path, and never falls
/// back to `MACOS_DEFAULT_EDGE_URL`, `MACOS_DEFAULT_WORKSTATION_ID`, the
/// production server plist, or production credential items.
pub(crate) fn load_link_config_for_host(
    paths: &RuntimePaths,
    config: &Config,
    bound_port: u16,
    runtime_token: &str,
) -> Result<Option<LinkDaemonConfig>, String> {
    load_link_config_for_host_from_env(
        paths,
        config,
        bound_port,
        runtime_token,
        env_map_from_process(),
    )
}

fn load_link_config_for_host_from_env(
    paths: &RuntimePaths,
    config: &Config,
    bound_port: u16,
    runtime_token: &str,
    mut env_map: HashMap<String, String>,
) -> Result<Option<LinkDaemonConfig>, String> {
    if !host_edge_config_present(config, &env_map) {
        return Ok(None);
    }
    if let Some(instance_name) = paths.instance.name() {
        reject_production_config_dir(&paths.config_dir, &env_map, instance_name)
            .map_err(|error| format!("host link config: {error}"))?;
    }
    env_map.insert(
        "HERDR_MCP_ENDPOINT".to_owned(),
        default_endpoint_for_port(bound_port),
    );
    env_map.insert("HERDR_MCP_TOKEN".to_owned(), runtime_token.to_owned());
    env_map.insert(
        "HERDR_RUNTIME_CONTROL_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    if optional_trimmed(&env_map, "HERDR_EDGE_URL").is_none() {
        let edge_url = config
            .edge_ws_url()
            .map_err(|error| format!("host link config: {error}"))?
            .ok_or_else(|| {
                "host link config: edge.public_origin or HERDR_EDGE_URL is required".to_owned()
            })?;
        env_map.insert("HERDR_EDGE_URL".to_owned(), edge_url);
    }
    if optional_trimmed(&env_map, "HERDR_WORKSTATION_ID").is_none() {
        let device_id = config.edge_device_id.as_deref().ok_or_else(|| {
            "host link config: edge.device_id or HERDR_WORKSTATION_ID is required".to_owned()
        })?;
        env_map.insert("HERDR_WORKSTATION_ID".to_owned(), device_id.to_owned());
    }
    if let Some(instance_name) = paths.instance.name() {
        if let Some(device_id) = config.edge_device_id.as_deref() {
            if let Some(existing_workstation) = optional_trimmed(&env_map, "HERDR_WORKSTATION_ID")
                && existing_workstation != device_id
            {
                return Err(format!(
                    "host link config: refusing to run Link for named instance '{instance_name}' with HERDR_WORKSTATION_ID='{existing_workstation}' (expected enrolled edge.device_id '{device_id}')"
                ));
            }
            let expected_service = crate::device_auth::device_credential_service(device_id);
            if let Some(existing_service) =
                optional_trimmed(&env_map, "HERDR_LINK_KEYCHAIN_SERVICE")
            {
                if existing_service == MACOS_LINK_KEYCHAIN_SERVICE {
                    return Err(format!(
                        "host link config: refusing to load legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) for named instance '{instance_name}'; use the instance's device-specific HERDR_LINK_KEYCHAIN_SERVICE ({expected_service})"
                    ));
                }
                if existing_service != expected_service {
                    return Err(format!(
                        "host link config: refusing to run Link for named instance '{instance_name}' with mismatched HERDR_LINK_KEYCHAIN_SERVICE='{existing_service}' (expected '{expected_service}')"
                    ));
                }
            } else {
                env_map.insert("HERDR_LINK_KEYCHAIN_SERVICE".to_owned(), expected_service);
            }
        } else if optional_trimmed(&env_map, "HERDR_LINK_KEYCHAIN_SERVICE").as_deref()
            == Some(MACOS_LINK_KEYCHAIN_SERVICE)
        {
            return Err(format!(
                "host link config: refusing to load legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) for named instance '{instance_name}'"
            ));
        }
    } else if optional_trimmed(&env_map, "HERDR_LINK_KEYCHAIN_SERVICE").is_none()
        && let Some(service) = config.edge_link_keychain_service()
    {
        env_map.insert("HERDR_LINK_KEYCHAIN_SERVICE".to_owned(), service);
    }
    if optional_trimmed(&env_map, "HERDR_DEVICE_NAME").is_none()
        && let Some(name) = crate::device_name::system_device_display_name()
    {
        env_map.insert("HERDR_DEVICE_NAME".to_owned(), name);
    }
    if optional_trimmed(&env_map, "HERDR_PUBLIC_ORIGIN").is_none()
        && let Some(origin) = config.edge_public_origin.clone()
    {
        env_map.insert("HERDR_PUBLIC_ORIGIN".to_owned(), origin);
    }
    if optional_trimmed(&env_map, "HERDR_LINK_UPSTREAM_ORIGIN").is_none()
        && let Some(upstream) = config.edge_link_upstream_origin.clone()
    {
        env_map.insert("HERDR_LINK_UPSTREAM_ORIGIN".to_owned(), upstream);
    }
    let preloaded_auth = if optional_trimmed(&env_map, "HERDR_LINK_TOKEN").is_none() {
        let auth = if let Some(instance_name) = paths.instance.name() {
            load_isolated_link_auth(&env_map, instance_name, Some(&paths.config_dir))
                .map_err(|error| format!("host link config: {error}"))?
        } else {
            load_link_auth_from_keychain(&env_map).map_err(|error| error.to_string())?
        };
        Some(auth)
    } else {
        None
    };
    read_link_daemon_config_with_auth(&env_map, preloaded_auth)
        .map(Some)
        .map_err(|error| error.to_string())
}

pub(crate) fn maybe_self_claim_on_startup_in(config_dir: &Path, config: &mut LinkDaemonConfig) {
    let origin = config
        .public_origin
        .as_deref()
        .filter(|value| value.starts_with("https://"))
        .map(str::to_owned)
        .or_else(|| {
            let mut url = url::Url::parse(&config.edge_url).ok()?;
            if url.scheme() != "wss" {
                return None;
            }
            url.set_scheme("https").ok()?;
            let host = url.host_str()?.to_owned();
            let port_suffix = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            Some(format!("https://{host}{port_suffix}"))
        });
    let Some(edge_origin) = origin else {
        return;
    };
    let account = current_username();
    let isolated = env::var("HERDR_MCP_INSTANCE")
        .ok()
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "default");
    maybe_self_claim_on_startup_with_origin(config_dir, &edge_origin, &account, isolated, config);
}

pub(crate) fn maybe_self_claim_on_startup_with_origin(
    config_dir: &Path,
    edge_origin: &str,
    account: &str,
    isolated: bool,
    config: &mut LinkDaemonConfig,
) {
    let Some(bearer) = config.device_auth.bearer_secret().map(str::to_owned) else {
        return;
    };
    if config.device_auth.ed25519_keypair().is_some() {
        return;
    }
    if crate::device_auth::validate_canonical_device_secret_str(&bearer).is_err() {
        return;
    }
    if crate::config::normalize_device_id(&config.workstation_id).is_err() {
        return;
    }
    let Ok(client) = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(5))
        .build()
    else {
        return;
    };
    match crate::device_auth::self_claim_public_key_blocking(
        &client,
        edge_origin,
        &config.workstation_id,
        &bearer,
        config_dir,
        account,
        isolated,
    ) {
        Ok((crate::device_auth::SelfClaimOutcome::Claimed { .. }, Some(kp))) => {
            if let Ok(upgraded) =
                crate::device_auth::DeviceAuthMaterial::from_bearer_and_ed25519(bearer, kp)
            {
                config.device_auth = upgraded;
            }
        }
        Ok((
            crate::device_auth::SelfClaimOutcome::HijackConflict {
                existing_key_fingerprint,
                attempted_key_fingerprint,
                alert_id,
            },
            _,
        )) => {
            eprintln!(
                "[herdr-link] warn self-claim rejected (409 public_key_already_bound): device={} existing_fingerprint={} attempted_fingerprint={} alert_id={}; keeping existing bearer auth",
                config.workstation_id,
                existing_key_fingerprint.as_deref().unwrap_or("unknown"),
                attempted_key_fingerprint.as_deref().unwrap_or("unknown"),
                alert_id.as_deref().unwrap_or("none"),
            );
        }
        Ok((crate::device_auth::SelfClaimOutcome::UnsupportedDowngradeToBearer { .. }, _))
        | Ok((_, None))
        | Err(_) => {}
    }
}

/// Preflight Edge `/health` for single-host Link task.
///
/// Reuses the exact `probe_edge_contract_for_rust_link` + Relay deferral check.
pub(crate) fn probe_edge_contract_for_host(
    config: &LinkDaemonConfig,
) -> Result<(), super::edge_contract::EdgeContractError> {
    if let Err(error) = super::edge_contract::probe_edge_contract_for_rust_link(&config.edge_url) {
        let relay_available = validated_relay_route_available(config).unwrap_or(false);
        if should_defer_contract_probe_to_hello(&error, relay_available) {
            eprintln!(
                "[herdr-host-link] warn direct Edge /health is unreachable; using a qualified Relay route and deferring the final runtime-contract fence to authenticated Edge hello"
            );
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

/// Build daemon config from process environment (+ platform credential fallbacks).
pub fn load_link_run_config() -> Result<LinkDaemonConfig, DaemonConfigError> {
    load_link_run_config_from_env(env_map_from_process())
}

fn load_link_run_config_from_env(
    mut env_map: HashMap<String, String>,
) -> Result<LinkDaemonConfig, DaemonConfigError> {
    let preloaded_auth = enrich_macos_credentials(&mut env_map)?;
    read_link_daemon_config_with_auth(&env_map, preloaded_auth)
}

fn env_map_from_process() -> HashMap<String, String> {
    env::vars().collect()
}

/// Resolve the target instance from `HERDR_MCP_INSTANCE` in `env_map` (falling
/// back to the default production instance when unset/empty). Invalid instance
/// names fail closed instead of silently falling back to default.
pub(crate) fn resolve_link_instance(
    env_map: &HashMap<String, String>,
) -> Result<InstanceId, DaemonConfigError> {
    match optional_trimmed(env_map, "HERDR_MCP_INSTANCE") {
        Some(raw) => InstanceId::parse(&raw).map_err(DaemonConfigError::Message),
        None => Ok(InstanceId::default_instance()),
    }
}

pub(crate) fn instance_config_dir(
    env_map: &HashMap<String, String>,
    instance: &InstanceId,
) -> Option<PathBuf> {
    if let Some(dir) = optional_trimmed(env_map, "HERDR_MCP_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = optional_trimmed(env_map, "XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join(instance.config_leaf()));
    }
    optional_trimmed(env_map, "HOME")
        .or_else(|| optional_trimmed(env_map, "USERPROFILE"))
        .map(PathBuf::from)
        .or_else(home_dir)
        .map(|home| home.join(".config").join(instance.config_leaf()))
}

/// Fill Edge/workstation defaults and resolve link/MCP secrets without printing them.
fn enrich_macos_credentials(
    env_map: &mut HashMap<String, String>,
) -> Result<Option<crate::device_auth::DeviceAuthMaterial>, DaemonConfigError> {
    let instance = resolve_link_instance(env_map)?;
    let config_dir = instance_config_dir(env_map, &instance);
    if let (Some(instance_name), Some(dir)) = (instance.name(), config_dir.as_deref()) {
        reject_production_config_dir(dir, env_map, instance_name)?;
    }
    let configured = match config_dir.as_deref() {
        Some(dir) => {
            let config_file = dir.join("config.json");
            match Config::load_for_instance(&config_file, &instance) {
                Ok(config) => Some(config),
                Err(error) if instance.is_named() => {
                    return Err(DaemonConfigError::Message(error));
                }
                Err(_) => None,
            }
        }
        None => None,
    };
    enrich_macos_credentials_for_instance(
        env_map,
        &instance,
        config_dir.as_deref(),
        configured.as_ref(),
    )
}

#[cfg(test)]
fn enrich_macos_credentials_with_config(
    env_map: &mut HashMap<String, String>,
    configured: Option<&Config>,
) -> Result<(), DaemonConfigError> {
    let instance = resolve_link_instance(env_map)?;
    let config_dir = instance_config_dir(env_map, &instance);
    if let (Some(instance_name), Some(dir)) = (instance.name(), config_dir.as_deref()) {
        reject_production_config_dir(dir, env_map, instance_name)?;
    }
    let _ = enrich_macos_credentials_for_instance(
        env_map,
        &instance,
        config_dir.as_deref(),
        configured,
    )?;
    Ok(())
}

fn enrich_macos_credentials_for_instance(
    env_map: &mut HashMap<String, String>,
    instance: &InstanceId,
    config_dir: Option<&Path>,
    configured: Option<&Config>,
) -> Result<Option<crate::device_auth::DeviceAuthMaterial>, DaemonConfigError> {
    // `link run` targets `runtime.port` from the loaded config, and falls back
    // to the instance default when no config supplied one — the same shared
    // resolution `candidate` uses, with each entrypoint's own fallback.
    let runtime_port = resolve_runtime_port(
        configured.map(|config| config.runtime_port),
        instance.default_port(),
    );
    if let Some(instance_name) = instance.name() {
        if runtime_port == DEFAULT_RUNTIME_PORT {
            return Err(DaemonConfigError::Message(format!(
                "refusing to run Link for named instance '{instance_name}' on production runtime port {DEFAULT_RUNTIME_PORT}"
            )));
        }
        if let Some(existing_endpoint) = optional_trimmed(env_map, "HERDR_MCP_ENDPOINT") {
            if endpoint_targets_port(&existing_endpoint, DEFAULT_RUNTIME_PORT) {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to point named instance '{instance_name}' Link at production runtime port {DEFAULT_RUNTIME_PORT} ({existing_endpoint})"
                )));
            }
        } else {
            env_map.insert(
                "HERDR_MCP_ENDPOINT".to_owned(),
                default_endpoint_for_port(runtime_port),
            );
        }

        let Some(device_id) = configured.and_then(|config| config.edge_device_id.as_deref()) else {
            return Err(DaemonConfigError::Message(format!(
                "refusing to run Link for named instance '{instance_name}': missing edge.device_id; enroll a dedicated device identity for this instance and never fall back to the production link credential ({MACOS_LINK_KEYCHAIN_SERVICE})"
            )));
        };
        if let Some(existing_workstation) = optional_trimmed(env_map, "HERDR_WORKSTATION_ID") {
            if existing_workstation != device_id {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to run Link for named instance '{instance_name}' with HERDR_WORKSTATION_ID='{existing_workstation}' (expected enrolled edge.device_id '{device_id}')"
                )));
            }
        } else {
            env_map.insert("HERDR_WORKSTATION_ID".to_owned(), device_id.to_owned());
        }

        if optional_trimmed(env_map, "HERDR_EDGE_URL").is_none() {
            let Some(edge_url) = configured.and_then(|config| config.edge_ws_url().ok().flatten())
            else {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to run Link for named instance '{instance_name}' without a configured Edge origin; set edge.public_origin or HERDR_EDGE_URL instead of falling back to the production Edge ({MACOS_DEFAULT_EDGE_URL})"
                )));
            };
            env_map.insert("HERDR_EDGE_URL".to_owned(), edge_url);
        }

        let expected_service = crate::device_auth::device_credential_service(device_id);
        if let Some(existing_service) = optional_trimmed(env_map, "HERDR_LINK_KEYCHAIN_SERVICE") {
            if existing_service == MACOS_LINK_KEYCHAIN_SERVICE {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to load the legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) for named instance '{instance_name}'; use the instance's device-specific HERDR_LINK_KEYCHAIN_SERVICE ({expected_service})"
                )));
            }
            if existing_service != expected_service {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to run Link for named instance '{instance_name}' with mismatched HERDR_LINK_KEYCHAIN_SERVICE='{existing_service}' (expected '{expected_service}')"
                )));
            }
        } else {
            env_map.insert("HERDR_LINK_KEYCHAIN_SERVICE".to_owned(), expected_service);
        }
    } else {
        if optional_trimmed(env_map, "HERDR_MCP_ENDPOINT").is_none()
            && runtime_port != DEFAULT_RUNTIME_PORT
        {
            env_map.insert(
                "HERDR_MCP_ENDPOINT".to_owned(),
                default_endpoint_for_port(runtime_port),
            );
        }
        if optional_trimmed(env_map, "HERDR_EDGE_URL").is_none() {
            let edge_url = configured
                .and_then(|config| config.edge_ws_url().ok().flatten())
                .unwrap_or_else(|| MACOS_DEFAULT_EDGE_URL.to_owned());
            env_map.insert("HERDR_EDGE_URL".to_owned(), edge_url);
        }
        if optional_trimmed(env_map, "HERDR_WORKSTATION_ID").is_none() {
            let workstation_id = configured
                .and_then(|config| config.edge_device_id.clone())
                .unwrap_or_else(|| MACOS_DEFAULT_WORKSTATION_ID.to_owned());
            env_map.insert("HERDR_WORKSTATION_ID".to_owned(), workstation_id);
        }
        if optional_trimmed(env_map, "HERDR_LINK_KEYCHAIN_SERVICE").is_none()
            && let Some(service) = configured.and_then(Config::edge_link_keychain_service)
        {
            env_map.insert("HERDR_LINK_KEYCHAIN_SERVICE".to_owned(), service);
        }
    }

    if optional_trimmed(env_map, "HERDR_DEVICE_NAME").is_none()
        && let Some(name) = crate::device_name::system_device_display_name()
    {
        env_map.insert("HERDR_DEVICE_NAME".to_owned(), name);
    }

    let preloaded_auth = if optional_trimmed(env_map, "HERDR_LINK_TOKEN").is_none() {
        let auth = if let Some(instance_name) = instance.name() {
            load_isolated_link_auth(env_map, instance_name, config_dir)?
        } else {
            load_link_auth_from_keychain(env_map)?
        };
        Some(auth)
    } else {
        None
    };

    if optional_trimmed(env_map, "HERDR_PUBLIC_ORIGIN").is_none()
        && let Some(origin) = configured.and_then(|config| config.edge_public_origin.clone())
    {
        env_map.insert("HERDR_PUBLIC_ORIGIN".to_owned(), origin);
    }
    if optional_trimmed(env_map, "HERDR_LINK_UPSTREAM_ORIGIN").is_none()
        && let Some(upstream) =
            configured.and_then(|config| config.edge_link_upstream_origin.clone())
    {
        env_map.insert("HERDR_LINK_UPSTREAM_ORIGIN".to_owned(), upstream);
    }

    if optional_trimmed(env_map, "HERDR_MCP_TOKEN").is_none() {
        let token = load_runtime_token_from_server_plist(env_map, instance)?;
        env_map.insert("HERDR_MCP_TOKEN".to_owned(), token);
    }

    Ok(preloaded_auth)
}

/// Resolve the Keychain service name to read for the Link token.
///
/// Fails closed before any device-credential read when:
/// - the run targets the historical DEV Edge with the legacy production service
///   (implicit or explicit `#867` fence); or
/// - neither an enrolled `edge.device_id` nor an explicit
///   `HERDR_LINK_KEYCHAIN_SERVICE` is present (`#870`: never fall back to
///   `MACOS_LINK_KEYCHAIN_SERVICE` when device identity is missing).
fn resolved_link_keychain_service(
    env_map: &HashMap<String, String>,
) -> Result<String, DaemonConfigError> {
    let candidate = optional_trimmed(env_map, "HERDR_LINK_KEYCHAIN_SERVICE");
    let effective = candidate.as_deref().unwrap_or(MACOS_LINK_KEYCHAIN_SERVICE);
    fence_legacy_dev_edge_prod_credential(env_map, effective)?;
    match candidate {
        Some(service) => Ok(service),
        None => Err(DaemonConfigError::Message(format!(
            "refusing to fall back to the legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) when edge.device_id is missing; configure edge.device_id or set a device-specific HERDR_LINK_KEYCHAIN_SERVICE"
        ))),
    }
}

/// True only for the exact legacy DEV Edge host: parsed as a URL, host-only,
/// lowercased, one trailing dot removed. A hostile superdomain, a lookalike
/// suffix, or a host mentioned in a path/query never matches.
fn edge_url_targets_legacy_dev_edge(edge_url: &str) -> bool {
    url::Url::parse(edge_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host.trim_end_matches('.') == LEGACY_DEV_EDGE_HOST)
}

/// Fail closed before any device-credential read when the run is aimed at the
/// historical DEV Edge but would use the legacy production Link credential.
fn fence_legacy_dev_edge_prod_credential(
    env_map: &HashMap<String, String>,
    service: &str,
) -> Result<(), DaemonConfigError> {
    if service != MACOS_LINK_KEYCHAIN_SERVICE {
        return Ok(());
    }
    let Some(edge_url) = optional_trimmed(env_map, "HERDR_EDGE_URL") else {
        return Ok(());
    };
    if !edge_url_targets_legacy_dev_edge(&edge_url) {
        return Ok(());
    }
    Err(DaemonConfigError::Message(format!(
        "refusing to load the legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) for the DEV Edge host {LEGACY_DEV_EDGE_HOST}; use a device-specific HERDR_LINK_KEYCHAIN_SERVICE for DEV and never copy the production secret into HERDR_LINK_TOKEN"
    )))
}

fn production_config_dirs_from_env(env_map: &HashMap<String, String>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = optional_trimmed(env_map, "HOME")
        .or_else(|| optional_trimmed(env_map, "USERPROFILE"))
        .map(PathBuf::from)
        .or_else(home_dir)
    {
        dirs.push(
            home.join(".config")
                .join(crate::instance::DEFAULT_CONFIG_LEAF),
        );
    }
    if let Some(xdg) = optional_trimmed(env_map, "XDG_CONFIG_HOME").or_else(|| {
        env::var("XDG_CONFIG_HOME")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }) {
        let xdg_prod = PathBuf::from(xdg).join(crate::instance::DEFAULT_CONFIG_LEAF);
        if !dirs.contains(&xdg_prod) {
            dirs.push(xdg_prod);
        }
    }
    dirs
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_or_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let normalized = normalize_lexical(path);
    if let Ok(canon) = fs::canonicalize(&normalized) {
        return Some(canon);
    }
    let mut tail = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut resolved = canon_parent;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        cursor = parent;
    }
    None
}

fn reject_production_config_dir(
    dir: &Path,
    env_map: &HashMap<String, String>,
    instance_name: &str,
) -> Result<(), DaemonConfigError> {
    let lexical_dir = normalize_lexical(dir);
    let canon_dir = canonicalize_or_existing_ancestor(dir);
    for prod_dir in production_config_dirs_from_env(env_map) {
        let lexical_prod = normalize_lexical(&prod_dir);
        if lexical_dir == lexical_prod || lexical_dir.starts_with(&lexical_prod) {
            return Err(DaemonConfigError::Message(format!(
                "refusing to use production config directory {} for named instance '{instance_name}'",
                prod_dir.display()
            )));
        }
        if let Some(ref resolved_dir) = canon_dir {
            if resolved_dir == &lexical_prod || resolved_dir.starts_with(&lexical_prod) {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to use production config directory {} for named instance '{instance_name}'",
                    prod_dir.display()
                )));
            }
            if let Some(canon_prod) = canonicalize_or_existing_ancestor(&prod_dir)
                && (resolved_dir == &canon_prod || resolved_dir.starts_with(&canon_prod))
            {
                return Err(DaemonConfigError::Message(format!(
                    "refusing to use production config directory {} for named instance '{instance_name}'",
                    prod_dir.display()
                )));
            }
        }
    }
    Ok(())
}

fn resolve_isolated_config_dir_for_link(
    config_dir: Option<&Path>,
    env_map: &HashMap<String, String>,
    instance_name: &str,
) -> Result<PathBuf, DaemonConfigError> {
    let Some(dir) = config_dir else {
        return Err(DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': isolated config directory is unavailable; set HERDR_MCP_CONFIG_DIR or HOME"
        )));
    };
    if dir.as_os_str().is_empty() || dir.to_string_lossy().chars().any(char::is_control) {
        return Err(DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': isolated config dir must be a non-empty valid path"
        )));
    }
    let trimmed: PathBuf = dir.components().collect();
    if trimmed.as_os_str().is_empty() {
        return Err(DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': isolated config dir must be a non-empty valid path"
        )));
    }
    let meta = fs::symlink_metadata(&trimmed).map_err(|error| {
        DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': cannot inspect isolated config dir {}: {error}",
            trimmed.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': isolated config dir {} must be a real non-symlink directory",
            trimmed.display()
        )));
    }
    let canon = fs::canonicalize(&trimmed).map_err(|error| {
        DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': cannot canonicalize isolated config dir {}: {error}",
            trimmed.display()
        ))
    })?;
    let canon_meta = fs::symlink_metadata(&canon).map_err(|error| {
        DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': cannot re-inspect isolated config dir {}: {error}",
            canon.display()
        ))
    })?;
    if canon_meta.file_type().is_symlink() || !canon_meta.is_dir() {
        return Err(DaemonConfigError::Message(format!(
            "refusing to start Link for named instance '{instance_name}': isolated config dir {} must be a real non-symlink directory",
            canon.display()
        )));
    }
    reject_production_config_dir(&canon, env_map, instance_name)?;
    let config_file = canon.join("config.json");
    match fs::symlink_metadata(&config_file) {
        Ok(file_meta) if file_meta.file_type().is_symlink() || !file_meta.is_file() => {
            return Err(DaemonConfigError::Message(format!(
                "refusing to start Link for named instance '{instance_name}': isolated config file {} must be a regular non-symlink file",
                config_file.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(DaemonConfigError::Message(format!(
                "refusing to start Link for named instance '{instance_name}': cannot inspect isolated config file {}: {error}",
                config_file.display()
            )));
        }
    }
    Ok(canon)
}

/// Load a named instance's device credential strictly from its isolated config
/// directory via `credential_store::load_in_config_dir` (matching A5f's
/// `worker connect --isolated-config-dir`). Fails closed on any missing or
/// unreadable credential and never falls back to production credential items.
fn load_isolated_link_auth(
    env_map: &HashMap<String, String>,
    instance_name: &str,
    config_dir: Option<&Path>,
) -> Result<crate::device_auth::DeviceAuthMaterial, DaemonConfigError> {
    let service = resolved_link_keychain_service(env_map)?;
    if service == MACOS_LINK_KEYCHAIN_SERVICE {
        return Err(DaemonConfigError::Message(format!(
            "refusing to load the legacy production link credential ({MACOS_LINK_KEYCHAIN_SERVICE}) for named instance '{instance_name}'"
        )));
    }
    let canon_dir = resolve_isolated_config_dir_for_link(config_dir, env_map, instance_name)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let username = optional_trimmed(env_map, "USER").unwrap_or_else(current_username);
    #[cfg(target_os = "windows")]
    let username = optional_trimmed(env_map, "USERNAME").unwrap_or_else(current_username);

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        crate::device_auth::DeviceCredentialStore::load_in_config_dir(
            &canon_dir,
            &service,
            &username,
        )
        .map_err(|error| {
            DaemonConfigError::Message(format!(
                "refusing to start Link for named instance '{instance_name}': isolated device credential ({service}) in {} is unavailable ({error}); never falling back to the production link credential ({MACOS_LINK_KEYCHAIN_SERVICE})",
                canon_dir.display()
            ))
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = canon_dir;
        Err(DaemonConfigError::Message(
            "HERDR_LINK_TOKEN is required on this platform".to_owned(),
        ))
    }
}

fn load_link_auth_from_keychain(
    env_map: &HashMap<String, String>,
) -> Result<crate::device_auth::DeviceAuthMaterial, DaemonConfigError> {
    let service = resolved_link_keychain_service(env_map)?;
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let env_key = if cfg!(target_os = "windows") {
            "USERNAME"
        } else {
            "USER"
        };
        let username = optional_trimmed(env_map, env_key).unwrap_or_else(current_username);
        crate::device_auth::DeviceCredentialStore::load_default(&service, &username)
            .map_err(DaemonConfigError::Message)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = service;
        Err(DaemonConfigError::Message(
            "HERDR_LINK_TOKEN is required on this platform".to_owned(),
        ))
    }
}

fn load_runtime_token_from_server_plist(
    env_map: &HashMap<String, String>,
    instance: &InstanceId,
) -> Result<String, DaemonConfigError> {
    #[cfg(target_os = "macos")]
    {
        let home = optional_trimmed(env_map, "HOME")
            .map(PathBuf::from)
            .or_else(home_dir)
            .ok_or_else(|| {
                DaemonConfigError::Message(
                    "HOME is required to load local MCP credential".to_owned(),
                )
            })?;
        let plist = server_plist_path_for_instance(&home, instance);
        command_text(
            "/usr/libexec/PlistBuddy",
            &[
                "-c",
                "Print :EnvironmentVariables:HERDR_MCP_TOKEN",
                plist.to_str().ok_or_else(|| {
                    DaemonConfigError::Message("server plist path is not valid UTF-8".to_owned())
                })?,
            ],
            "local MCP credential",
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = instance;
        #[cfg(target_os = "linux")]
        {
            let _ = env_map;
            crate::linux_service_manager::runtime_token_for_link()
                .map_err(DaemonConfigError::Message)
        }

        #[cfg(target_os = "windows")]
        {
            let _ = env_map;
            crate::windows_service_manager::runtime_token_for_link()
                .map_err(DaemonConfigError::Message)
        }

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = env_map;
            Err(DaemonConfigError::Message(
                "HERDR_MCP_TOKEN is required on this platform".to_owned(),
            ))
        }
    }
}

fn server_plist_path(home: &Path) -> PathBuf {
    server_plist_path_for_instance(home, &InstanceId::default_instance())
}

fn server_plist_path_for_instance(home: &Path, instance: &InstanceId) -> PathBuf {
    if instance.is_default() {
        home.join(SERVER_PLIST_REL)
    } else {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", instance.service_label()))
    }
}

fn command_text(file: &str, args: &[&str], label: &str) -> Result<String, DaemonConfigError> {
    let output = Command::new(file).args(args).output().map_err(|_| {
        DaemonConfigError::Message(format!("herdr-link macOS: unable to load {label}"))
    })?;
    if !output.status.success() {
        return Err(DaemonConfigError::Message(format!(
            "herdr-link macOS: unable to load {label}"
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        return Err(DaemonConfigError::Message(format!(
            "herdr-link macOS: unable to load {label}"
        )));
    }
    Ok(text)
}

fn optional_trimmed(env_map: &HashMap<String, String>, name: &str) -> Option<String> {
    env_map
        .get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn current_username() -> String {
    #[cfg(target_os = "windows")]
    {
        env::var("USERNAME")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned())
    }
    #[cfg(not(target_os = "windows"))]
    Command::new("id")
        .arg("-un")
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if name.is_empty() { None } else { Some(name) }
            } else {
                None
            }
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

/// True when this binary exposes `herdr-mcp link run` (G5 gate `rust_cli_link_run`).
pub const LINK_RUN_WIRED: bool = true;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::link::daemon::{
        PUBLIC_CONTRACT_EPOCH, PUBLIC_CONTRACT_HASH, read_link_daemon_config,
    };

    fn base_env() -> HashMap<String, String> {
        HashMap::from([
            (
                "HERDR_EDGE_URL".to_owned(),
                "wss://herdr-edge-dev.example/ws".to_owned(),
            ),
            ("HERDR_WORKSTATION_ID".to_owned(), "dev-w1".to_owned()),
            ("HERDR_LINK_TOKEN".to_owned(), "link-secret".to_owned()),
            ("HERDR_MCP_TOKEN".to_owned(), "runtime-secret".to_owned()),
        ])
    }

    #[test]
    fn env_credentials_build_daemon_config_without_keychain() {
        let cfg = read_link_daemon_config(&base_env()).expect("config");
        assert_eq!(cfg.edge_url, "wss://herdr-edge-dev.example/ws");
        assert_eq!(cfg.workstation_id, "dev-w1");
        assert_eq!(cfg.device_auth.expose_bearer_for_store(), "link-secret");
        assert_eq!(cfg.runtime_token, "runtime-secret");
        assert_eq!(cfg.contract_epoch, PUBLIC_CONTRACT_EPOCH);
        assert_eq!(cfg.contract_hash, PUBLIC_CONTRACT_HASH);
    }

    #[test]
    fn enrich_applies_macos_defaults_when_env_tokens_present() {
        let mut env_map = HashMap::from([
            ("HERDR_LINK_TOKEN".to_owned(), "link-secret".to_owned()),
            ("HERDR_MCP_TOKEN".to_owned(), "runtime-secret".to_owned()),
        ]);
        enrich_macos_credentials_with_config(&mut env_map, None).expect("enrich");
        assert_eq!(
            env_map.get("HERDR_EDGE_URL").map(String::as_str),
            Some(MACOS_DEFAULT_EDGE_URL)
        );
        assert_eq!(
            env_map.get("HERDR_WORKSTATION_ID").map(String::as_str),
            Some(MACOS_DEFAULT_WORKSTATION_ID)
        );
        let cfg = read_link_daemon_config(&env_map).expect("config");
        assert_eq!(cfg.edge_url, MACOS_DEFAULT_EDGE_URL);
        assert_eq!(cfg.workstation_id, MACOS_DEFAULT_WORKSTATION_ID);
    }

    #[test]
    fn enrich_uses_link_upstream_origin_when_configured() {
        let mut env_map = HashMap::from([
            ("HERDR_LINK_TOKEN".to_owned(), "link-secret".to_owned()),
            ("HERDR_MCP_TOKEN".to_owned(), "runtime-secret".to_owned()),
        ]);
        let config = Config {
            edge_public_origin: Some("https://custom.example.com".to_owned()),
            edge_link_upstream_origin: Some("https://backend.workers.dev".to_owned()),
            edge_device_id: Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()),
            ..Config::default()
        };
        enrich_macos_credentials_with_config(&mut env_map, Some(&config)).expect("enrich");
        assert_eq!(
            env_map.get("HERDR_EDGE_URL").map(String::as_str),
            Some("wss://backend.workers.dev/ws")
        );
        let cfg = read_link_daemon_config(&env_map).expect("config");
        assert_eq!(cfg.edge_url, "wss://backend.workers.dev/ws");
    }

    #[test]
    fn credential_errors_never_embed_secret_values() {
        let error = DaemonConfigError::Message(
            "herdr-link macOS: unable to load workstation link credential".to_owned(),
        );
        let text = error.to_string();
        assert!(text.contains("unable to load workstation link credential"));
        assert!(!text.contains("link-secret"));
        assert!(!text.contains("runtime-secret"));
    }

    #[test]
    fn contract_probe_is_deferred_only_for_transport_unavailability_with_relay() {
        use crate::link::ladder::default_embedded_relays;
        use crate::link::relay_manifest::RelayPoolLoad;

        let transport = super::super::edge_contract::EdgeContractError::TransportUnavailable(
            "connection reset".to_owned(),
        );
        let mismatch =
            super::super::edge_contract::EdgeContractError::Message("epoch mismatch".to_owned());
        assert!(should_defer_contract_probe_to_hello(&transport, true));
        assert!(!should_defer_contract_probe_to_hello(&transport, false));
        assert!(!should_defer_contract_probe_to_hello(&mismatch, true));

        let embedded = RelayPoolLoad {
            relays: default_embedded_relays(),
            source: "embedded",
            metadata: None,
            freshness: "missing",
            error_class: None,
            revision_floor: None,
        };
        let make_cfg = |link_upstream_origin: Option<&str>| LinkDaemonConfig {
            edge_url: "wss://custom.example.test/ws".to_owned(),
            workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "test-token",
            ),
            runtime_token: "runtime-token".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: "rust-test".to_owned(),
            runtime_version: None,
            contract_epoch: 6,
            contract_hash: "sha256:test".to_owned(),
            runtime_control_path: PathBuf::from("/tmp/runtime-control.json"),
            runtime_status_path: PathBuf::from("/tmp/runtime-status.json"),
            runtime_control_poll_ms: 1000,
            public_origin: Some("https://custom.example.test".to_owned()),
            link_upstream_origin: link_upstream_origin.map(str::to_owned),
            preferred_route_kind: None,
            ladder: None,
        };

        let with_workers_dev = make_cfg(Some("https://my-worker.workers.dev"));
        let relay_with_wd =
            validated_relay_route_available_for_pool(&with_workers_dev, &embedded).unwrap();
        assert!(relay_with_wd);
        assert!(should_defer_contract_probe_to_hello(
            &transport,
            relay_with_wd
        ));
        assert!(!should_defer_contract_probe_to_hello(
            &mismatch,
            relay_with_wd
        ));

        let without_workers_dev = make_cfg(None);
        let relay_without_wd =
            validated_relay_route_available_for_pool(&without_workers_dev, &embedded).unwrap();
        assert!(!relay_without_wd);
        assert!(!should_defer_contract_probe_to_hello(
            &transport,
            relay_without_wd
        ));
    }

    #[test]
    fn direct_outage_bridge_accepts_qualified_embedded_or_signed_remote_pool_only() {
        use crate::link::ladder::default_embedded_relays;
        use crate::link::relay_manifest::RelayPoolLoad;

        let embedded = RelayPoolLoad {
            relays: default_embedded_relays(),
            source: "embedded",
            metadata: None,
            freshness: "missing",
            error_class: None,
            revision_floor: None,
        };
        assert!(relay_pool_can_bridge_direct_outage(&embedded));

        let mut remote = embedded.clone();
        remote.source = "cached-remote";
        remote.freshness = "fresh";
        assert!(relay_pool_can_bridge_direct_outage(&remote));

        let mut empty = embedded.clone();
        empty.relays.clear();
        assert!(!relay_pool_can_bridge_direct_outage(&empty));

        let mut unknown = embedded;
        unknown.source = "unknown";
        assert!(!relay_pool_can_bridge_direct_outage(&unknown));
    }

    const DEV_EDGE_WS: &str = "wss://herdr-edge-dev.whshang.workers.dev/ws";

    /// Env for the fence cases. `USER` cannot own a real credential item, so a
    /// regression that drops the fence fails on the store error instead of
    /// reading the production secret.
    fn fence_env(edge_url: &str) -> HashMap<String, String> {
        HashMap::from([
            ("HERDR_EDGE_URL".to_owned(), edge_url.to_owned()),
            (
                "USER".to_owned(),
                "herdr-dev-prod-fence-nonexistent-account".to_owned(),
            ),
        ])
    }

    #[test]
    fn dev_edge_host_with_legacy_prod_credential_fails_before_keychain() {
        // Implicit default (production) service, with no HERDR_LINK_TOKEN, so
        // `enrich` would otherwise read the device store here.
        let mut env_map = fence_env(DEV_EDGE_WS);
        let error = enrich_macos_credentials_with_config(&mut env_map, None)
            .expect_err("legacy dev Edge + production link credential must fail closed");
        let text = error.to_string();
        assert!(text.contains("refusing to load the legacy production link credential"));
        assert!(text.contains(LEGACY_DEV_EDGE_HOST));
        assert!(!text.contains("unable to load workstation link credential"));
        assert_eq!(env_map.get("HERDR_LINK_TOKEN"), None);
        assert_eq!(env_map.get("HERDR_MCP_TOKEN"), None);

        // The same production service set explicitly is the same rejection, and
        // host matching stays exact: a trailing dot is that host, a hostile
        // superdomain is not.
        let explicit = fence_env(DEV_EDGE_WS);
        assert!(
            fence_legacy_dev_edge_prod_credential(&explicit, MACOS_LINK_KEYCHAIN_SERVICE).is_err()
        );
        assert!(edge_url_targets_legacy_dev_edge(
            "wss://Herdr-Edge-Dev.whshang.workers.dev./ws"
        ));
        assert!(!edge_url_targets_legacy_dev_edge(
            "wss://herdr-edge-dev.whshang.workers.dev.evil.example/ws"
        ));
    }

    /// The exact shape of the live `dev.herdr-mcp.link-rust-candidate` job:
    /// a DEV Edge URL with the production Link service pinned explicitly.
    #[test]
    fn dev_edge_host_with_explicit_prod_keychain_service_fails_before_keychain() {
        let mut env_map = fence_env(DEV_EDGE_WS);
        env_map.insert(
            "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
            MACOS_LINK_KEYCHAIN_SERVICE.to_owned(),
        );
        let error = enrich_macos_credentials_with_config(&mut env_map, None)
            .expect_err("explicit production service + DEV Edge must fail closed");
        let text = error.to_string();
        assert!(text.contains("refusing to load the legacy production link credential"));
        assert!(text.contains(LEGACY_DEV_EDGE_HOST));
        assert!(!text.contains("unable to load workstation link credential"));
        assert_eq!(env_map.get("HERDR_LINK_TOKEN"), None);
        assert_eq!(env_map.get("HERDR_MCP_TOKEN"), None);
    }

    #[test]
    fn fence_allows_prod_host_and_dev_device_credentials() {
        let prod = fence_env(MACOS_DEFAULT_EDGE_URL);
        assert!(
            fence_legacy_dev_edge_prod_credential(&prod, MACOS_LINK_KEYCHAIN_SERVICE).is_ok(),
            "healthy production Link must stay allowed"
        );
        let dev_device = "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        assert!(
            fence_legacy_dev_edge_prod_credential(&fence_env(DEV_EDGE_WS), dev_device).is_ok(),
            "dev device-specific credential must stay allowed"
        );
    }

    #[test]
    fn server_plist_path_is_under_launch_agents() {
        let path = server_plist_path(Path::new("/Users/example"));
        assert_eq!(
            path,
            PathBuf::from("/Users/example/Library/LaunchAgents/dev.herdr-mcp.server.plist")
        );
        let named = InstanceId::parse("dev698").unwrap();
        assert_eq!(
            server_plist_path_for_instance(Path::new("/Users/example"), &named),
            PathBuf::from("/Users/example/Library/LaunchAgents/dev.herdr-mcp.dev698.server.plist")
        );
    }

    #[test]
    fn missing_device_id_without_explicit_service_refuses_prod_fallback() {
        let mut env_map = fence_env("wss://edge.example/ws");
        let config = Config::default();
        let error = enrich_macos_credentials_with_config(&mut env_map, Some(&config))
            .expect_err("missing edge.device_id must not fall back to prod keychain service");
        let text = error.to_string();
        assert!(text.contains("refusing to fall back to the legacy production link credential"));
        assert!(text.contains(MACOS_LINK_KEYCHAIN_SERVICE));
        assert!(!text.contains("unable to load workstation link credential"));
        assert_eq!(env_map.get("HERDR_LINK_TOKEN"), None);
        assert_eq!(env_map.get("HERDR_MCP_TOKEN"), None);
    }

    #[test]
    fn named_instance_without_device_id_fails_before_keychain_and_plist() {
        let named = InstanceId::parse("dev698").unwrap();
        let config = Config {
            runtime_port: named.default_port(),
            edge_public_origin: Some("https://herdr-edge-dev.whshang.workers.dev".to_owned()),
            edge_device_id: None,
            ..Config::default()
        };
        let mut env_map = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
            (
                "USER".to_owned(),
                "herdr-dev-prod-fence-nonexistent-account".to_owned(),
            ),
        ]);
        let error = enrich_macos_credentials_with_config(&mut env_map, Some(&config))
            .expect_err("named instance without edge.device_id must fail closed");
        let text = error.to_string();
        assert!(text.contains("named instance 'dev698'"));
        assert!(text.contains("missing edge.device_id"));
        assert!(text.contains(MACOS_LINK_KEYCHAIN_SERVICE));
        assert_eq!(env_map.get("HERDR_LINK_TOKEN"), None);
        assert_eq!(env_map.get("HERDR_MCP_TOKEN"), None);
    }

    #[test]
    fn named_instance_refuses_prod_or_mismatched_keychain_service_and_port_8772() {
        let named = InstanceId::parse("dev698").unwrap();
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let config = Config {
            runtime_port: named.default_port(),
            edge_public_origin: Some("https://herdr-edge-dev.whshang.workers.dev".to_owned()),
            edge_device_id: Some(device_id.to_owned()),
            ..Config::default()
        };

        // Explicit production Keychain service on a named instance must fail closed.
        let mut prod_service_env = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
            (
                "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
                MACOS_LINK_KEYCHAIN_SERVICE.to_owned(),
            ),
            (
                "USER".to_owned(),
                "herdr-dev-prod-fence-nonexistent-account".to_owned(),
            ),
        ]);
        let err = enrich_macos_credentials_with_config(&mut prod_service_env, Some(&config))
            .expect_err("named instance with prod keychain service must fail");
        assert!(err.to_string().contains(MACOS_LINK_KEYCHAIN_SERVICE));
        assert_eq!(prod_service_env.get("HERDR_LINK_TOKEN"), None);

        // Mismatched device keychain service must fail closed.
        let mut wrong_service_env = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
            (
                "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
                "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAW".to_owned(),
            ),
            (
                "USER".to_owned(),
                "herdr-dev-prod-fence-nonexistent-account".to_owned(),
            ),
        ]);
        let err = enrich_macos_credentials_with_config(&mut wrong_service_env, Some(&config))
            .expect_err("named instance with mismatched service must fail");
        assert!(
            err.to_string()
                .contains("mismatched HERDR_LINK_KEYCHAIN_SERVICE")
        );

        // Explicit production port 8772 endpoint on a named instance must fail closed.
        let mut prod_port_env = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
            (
                "HERDR_MCP_ENDPOINT".to_owned(),
                "http://127.0.0.1:8772/mcp".to_owned(),
            ),
            ("HERDR_LINK_TOKEN".to_owned(), "dev-link-secret".to_owned()),
            (
                "HERDR_MCP_TOKEN".to_owned(),
                "dev-runtime-secret".to_owned(),
            ),
        ]);
        let err = enrich_macos_credentials_with_config(&mut prod_port_env, Some(&config))
            .expect_err("named instance targeting port 8772 must fail");
        assert!(err.to_string().contains("production runtime port 8772"));
    }

    #[test]
    fn named_instance_isolates_endpoint_plist_credentials_and_control_dir_from_prod() {
        let named = InstanceId::parse("dev698").unwrap();
        let expected_port = named.default_port();
        assert_ne!(expected_port, DEFAULT_RUNTIME_PORT);
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let config = Config {
            runtime_port: expected_port,
            edge_public_origin: Some("https://herdr-edge-dev.whshang.workers.dev".to_owned()),
            edge_device_id: Some(device_id.to_owned()),
            ..Config::default()
        };

        let temp_home = std::env::temp_dir().join(format!(
            "herdr-mcp-link-named-isolation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let launch_agents = temp_home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&launch_agents).unwrap();

        #[cfg(target_os = "macos")]
        {
            // Write both a production server plist and a named-instance server plist
            // with distinct tokens so any fallback to production would be caught.
            let write_plist = |label: &str, token: &str| {
                let mut env_dict = plist::Dictionary::new();
                env_dict.insert(
                    "HERDR_MCP_TOKEN".to_owned(),
                    plist::Value::String(token.to_owned()),
                );
                let mut root = plist::Dictionary::new();
                root.insert("Label".to_owned(), plist::Value::String(label.to_owned()));
                root.insert(
                    "EnvironmentVariables".to_owned(),
                    plist::Value::Dictionary(env_dict),
                );
                let path = launch_agents.join(format!("{label}.plist"));
                plist::Value::Dictionary(root).to_file_xml(&path).unwrap();
                path
            };
            write_plist("dev.herdr-mcp.server", "prod-runtime-secret-must-not-leak");
            let named_plist =
                write_plist("dev.herdr-mcp.dev698.server", "dev698-isolated-mcp-token");

            let mut env_map = HashMap::from([
                ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
                ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
                (
                    "HERDR_LINK_TOKEN".to_owned(),
                    "dev698-isolated-link-secret".to_owned(),
                ),
            ]);
            enrich_macos_credentials_with_config(&mut env_map, Some(&config))
                .expect("named instance enrich");
            assert_eq!(
                env_map.get("HERDR_MCP_TOKEN").map(String::as_str),
                Some("dev698-isolated-mcp-token"),
                "named instance must read its own server plist token and never the production token"
            );

            // Removing the named instance plist while leaving the production plist in
            // place must fail closed instead of falling back to production.
            std::fs::remove_file(&named_plist).unwrap();
            let mut missing_named_plist_env = HashMap::from([
                ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
                ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
                (
                    "HERDR_LINK_TOKEN".to_owned(),
                    "dev698-isolated-link-secret".to_owned(),
                ),
            ]);
            assert!(
                enrich_macos_credentials_with_config(&mut missing_named_plist_env, Some(&config))
                    .is_err(),
                "missing named-instance server plist must not fall back to dev.herdr-mcp.server.plist"
            );
        }

        let mut env_map = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "dev698".to_owned()),
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            (
                "HERDR_LINK_TOKEN".to_owned(),
                "dev698-isolated-link-secret".to_owned(),
            ),
            (
                "HERDR_MCP_TOKEN".to_owned(),
                "dev698-isolated-mcp-token".to_owned(),
            ),
        ]);
        enrich_macos_credentials_with_config(&mut env_map, Some(&config))
            .expect("named instance enrich");
        assert_eq!(
            env_map.get("HERDR_WORKSTATION_ID").map(String::as_str),
            Some(device_id)
        );
        assert_eq!(
            env_map
                .get("HERDR_LINK_KEYCHAIN_SERVICE")
                .map(String::as_str),
            Some("herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert_eq!(
            env_map.get("HERDR_MCP_ENDPOINT").map(String::as_str),
            Some(format!("http://127.0.0.1:{expected_port}/mcp").as_str())
        );

        let daemon_cfg = read_link_daemon_config(&env_map).expect("daemon config");
        assert_eq!(
            daemon_cfg.runtime_endpoint,
            format!("http://127.0.0.1:{expected_port}/mcp")
        );
        assert_eq!(
            daemon_cfg.runtime_control_path,
            temp_home.join(".config/herdr-mcp-dev698/runtime-control.json")
        );
        assert_eq!(
            daemon_cfg.runtime_status_path,
            temp_home.join(".config/herdr-mcp-dev698/runtime-status.json")
        );

        // Pointing runtime-control at the production config dir on a named instance must fail.
        let mut bad_control_env = env_map.clone();
        bad_control_env.insert(
            "HERDR_RUNTIME_CONTROL_PATH".to_owned(),
            temp_home
                .join(".config/herdr-mcp/runtime-control.json")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(read_link_daemon_config(&bad_control_env).is_err());

        let _ = std::fs::remove_dir_all(&temp_home);
    }

    #[cfg(target_os = "macos")]
    #[cfg(target_os = "macos")]
    pub(crate) fn install_fake_macos_credential_helper(
        config_dir: &Path,
        touch_marker: Option<&Path>,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let calls_log = config_dir.join("helper-calls.jsonl");
        let store_file = config_dir.join("fake-keychain.json");
        let helper = crate::macos_credential_helper::helper_path(config_dir);
        let metadata = crate::macos_credential_helper::metadata_path(config_dir);
        let marker_line = match touch_marker {
            Some(path) => format!("pathlib.Path({:?}).write_text('touched')", path.as_os_str()),
            None => "pass".to_owned(),
        };
        let script = [
            "#!/usr/bin/python3".to_owned(),
            "import json, pathlib, sys".to_owned(),
            marker_line,
            "req = json.loads(sys.stdin.read())".to_owned(),
            format!("calls = pathlib.Path({:?})", calls_log.as_os_str()),
            "with calls.open('a', encoding='utf-8') as f:".to_owned(),
            "    f.write(json.dumps({'op': req.get('op'), 'service': req.get('service'), 'account': req.get('account')}) + '\\n')".to_owned(),
            format!("store_path = pathlib.Path({:?})", store_file.as_os_str()),
            "data = json.loads(store_path.read_text(encoding='utf-8')) if store_path.exists() else {}".to_owned(),
            "key = f\"{req['service']}\\0{req['account']}\"".to_owned(),
            "op = req.get('op')".to_owned(),
            "if op == 'store':".to_owned(),
            "    data[key] = req['secret']".to_owned(),
            "    store_path.write_text(json.dumps(data), encoding='utf-8')".to_owned(),
            "    print(json.dumps({'ok': True}))".to_owned(),
            "elif op == 'load':".to_owned(),
            "    if key in data:".to_owned(),
            "        print(json.dumps({'ok': True, 'secret': data[key]}))".to_owned(),
            "    else:".to_owned(),
            "        print(json.dumps({'ok': False, 'code': 'not_found', 'message': 'missing'}))".to_owned(),
            "elif op == 'delete':".to_owned(),
            "    data.pop(key, None)".to_owned(),
            "    store_path.write_text(json.dumps(data), encoding='utf-8')".to_owned(),
            "    print(json.dumps({'ok': True}))".to_owned(),
            "else:".to_owned(),
            "    print(json.dumps({'ok': False, 'code': 'invalid_op'}))".to_owned(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let meta_json = serde_json::json!({
            "schema_version": 1,
            "compat_revision": crate::macos_credential_helper::COMPAT_REVISION,
        });
        std::fs::write(&metadata, serde_json::to_vec(&meta_json).unwrap()).unwrap();
        std::fs::set_permissions(&metadata, std::fs::Permissions::from_mode(0o600)).unwrap();
        calls_log
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn decode_hex_auth_protocol(proto: &str) -> Option<String> {
        let hex = proto.strip_prefix(super::super::socket_driver::LINK_AUTH_PROTOCOL_PREFIX)?;
        if !hex.len().is_multiple_of(2) {
            return None;
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        for pair in hex.as_bytes().chunks_exact(2) {
            let text = std::str::from_utf8(pair).ok()?;
            bytes.push(u8::from_str_radix(text, 16).ok()?);
        }
        String::from_utf8(bytes).ok()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn named_instance_isolated_config_dir_resolves_credential_and_authenticates_to_fake_edge()
    {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-link-iso-main-{}-{unique}",
            std::process::id()
        ));
        let temp_home = root.join("home");
        let prod_dir = temp_home.join(".config/herdr-mcp");
        let isolated_dir = root.join("isolated-a5f2");
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::create_dir_all(&isolated_dir).unwrap();
        std::fs::set_permissions(&isolated_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let named = InstanceId::parse("a5f2-iso").unwrap();
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let expected_service = format!("herdr-edge-link-{device_id}");
        let account = "a5f2-tester";
        let isolated_secret = "a5f2-isolated-device-secret-token";
        let prod_secret = "prod-secret-must-never-be-read";

        let prod_touched = root.join("prod-touched");
        #[cfg(target_os = "macos")]
        {
            install_fake_macos_credential_helper(&prod_dir, Some(&prod_touched));
            let _ = install_fake_macos_credential_helper(&isolated_dir, None);
        }
        #[cfg(target_os = "linux")]
        {
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                MACOS_LINK_KEYCHAIN_SERVICE,
                account,
                prod_secret,
            )
            .unwrap();
        }
        let _ = prod_secret;

        // Start a local fake Edge WebSocket server to verify the resolved credential
        // actually reaches Edge in the Link auth protocol handshake.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_edge_addr = listener.local_addr().unwrap();
        let observed: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let observed_server = Arc::clone(&observed);
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let callback = move |req: &Request, mut resp: Response| {
                let path = req.uri().path().to_owned();
                let protos = req
                    .headers()
                    .get(SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                *observed_server.lock().unwrap() = Some((path, protos));
                resp.headers_mut().insert(
                    SEC_WEBSOCKET_PROTOCOL,
                    HeaderValue::from_static(super::super::socket_driver::LINK_SUBPROTOCOL),
                );
                Ok(resp)
            };
            let _ws = tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .unwrap();
        });

        // Write isolated enrollment fixture matching A5f `worker connect --isolated-config-dir`.
        let mut isolated_cfg = Config::missing_file_default_for_instance(&named);
        isolated_cfg
            .set_edge_public_origin(&format!("https://127.0.0.1:{}", fake_edge_addr.port()))
            .unwrap();
        isolated_cfg.set_edge_device_id(device_id).unwrap();
        isolated_cfg
            .save(&isolated_dir.join("config.json"))
            .unwrap();
        crate::credential_store::store_in_config_dir(
            &isolated_dir,
            &expected_service,
            account,
            isolated_secret,
        )
        .unwrap();

        let env_map = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "a5f2-iso".to_owned()),
            (
                "HERDR_MCP_CONFIG_DIR".to_owned(),
                isolated_dir.to_string_lossy().into_owned(),
            ),
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            ("USER".to_owned(), account.to_owned()),
            (
                "HERDR_MCP_TOKEN".to_owned(),
                "a5f2-isolated-runtime-token".to_owned(),
            ),
        ]);

        let daemon_cfg =
            load_link_run_config_from_env(env_map.clone()).expect("isolated link config");
        assert_eq!(daemon_cfg.workstation_id, device_id);
        assert_eq!(
            daemon_cfg.device_auth.expose_bearer_for_store(),
            isolated_secret
        );
        assert_eq!(
            daemon_cfg.edge_url,
            format!("wss://127.0.0.1:{}/ws", fake_edge_addr.port())
        );
        assert!(!prod_touched.exists());

        // Precedence: explicit HERDR_LINK_TOKEN wins over isolated config-dir credential.
        let mut explicit_env = env_map;
        explicit_env.insert(
            "HERDR_LINK_TOKEN".to_owned(),
            "explicit-link-token-override".to_owned(),
        );
        let explicit_cfg =
            load_link_run_config_from_env(explicit_env).expect("explicit token override");
        assert_eq!(
            explicit_cfg.device_auth.expose_bearer_for_store(),
            "explicit-link-token-override"
        );

        // Handshake with the fake Edge using Link's real URL & auth protocol builders.
        let ws_url = super::super::socket_driver::build_edge_url(
            &daemon_cfg.edge_url,
            &daemon_cfg.workstation_id,
        )
        .unwrap()
        .replacen("wss://", "ws://", 1);
        let mut req = ws_url.into_client_request().unwrap();
        let protocols = super::super::socket_driver::build_link_protocols(
            super::super::socket_driver::LINK_SUBPROTOCOL,
            daemon_cfg.device_auth.expose_bearer_for_store(),
        );
        req.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&protocols.join(", ")).unwrap(),
        );
        let tcp = TcpStream::connect(fake_edge_addr).await.unwrap();
        let (_client_ws, _resp) = tokio_tungstenite::client_async(req, tcp).await.unwrap();
        server_task.await.unwrap();

        let (seen_path, seen_protos) = observed
            .lock()
            .unwrap()
            .clone()
            .expect("fake Edge must observe handshake");
        assert_eq!(seen_path, format!("/ws/{device_id}"));
        let decoded_token = seen_protos
            .split(',')
            .map(str::trim)
            .find_map(decode_hex_auth_protocol)
            .expect("fake Edge must observe herdr-auth bearer protocol");
        assert_eq!(decoded_token, isolated_secret);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn named_instance_missing_isolated_credential_fails_closed_without_prod_lookup() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-link-iso-missing-{}-{unique}",
            std::process::id()
        ));
        let temp_home = root.join("home");
        let prod_dir = temp_home.join(".config/herdr-mcp");
        let isolated_dir = root.join("isolated-missing");
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::create_dir_all(&isolated_dir).unwrap();
        std::fs::set_permissions(&isolated_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let named = InstanceId::parse("a5f2-miss").unwrap();
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let expected_service = format!("herdr-edge-link-{device_id}");
        let account = "a5f2-tester";
        let prod_secret = "prod-secret-must-never-leak";

        let prod_touched = root.join("prod-touched");
        #[cfg(target_os = "macos")]
        let isolated_calls_log = {
            install_fake_macos_credential_helper(&prod_dir, Some(&prod_touched));
            install_fake_macos_credential_helper(&isolated_dir, None)
        };
        #[cfg(target_os = "linux")]
        {
            // Seed BOTH the production service and the device service inside the
            // production config dir to prove neither is ever read by a named instance.
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                MACOS_LINK_KEYCHAIN_SERVICE,
                account,
                prod_secret,
            )
            .unwrap();
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                &expected_service,
                account,
                prod_secret,
            )
            .unwrap();
        }

        let mut isolated_cfg = Config::missing_file_default_for_instance(&named);
        isolated_cfg
            .set_edge_public_origin("https://edge.example.test")
            .unwrap();
        isolated_cfg.set_edge_device_id(device_id).unwrap();
        isolated_cfg
            .save(&isolated_dir.join("config.json"))
            .unwrap();

        let env_map = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "a5f2-miss".to_owned()),
            (
                "HERDR_MCP_CONFIG_DIR".to_owned(),
                isolated_dir.to_string_lossy().into_owned(),
            ),
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            ("USER".to_owned(), account.to_owned()),
            (
                "HERDR_MCP_TOKEN".to_owned(),
                "a5f2-isolated-runtime-token".to_owned(),
            ),
        ]);

        let error = load_link_run_config_from_env(env_map)
            .expect_err("missing isolated credential must fail closed");
        let text = error.to_string();
        assert!(text.contains("named instance 'a5f2-miss'"), "got: {text}");
        assert!(text.contains(&expected_service), "got: {text}");
        assert!(text.contains(MACOS_LINK_KEYCHAIN_SERVICE), "got: {text}");
        assert!(!text.contains(prod_secret), "secret leaked into error text");
        assert!(
            !prod_touched.exists(),
            "missing isolated credential must never touch the production credential helper"
        );
        #[cfg(target_os = "macos")]
        {
            let calls = std::fs::read_to_string(&isolated_calls_log).unwrap_or_default();
            assert!(calls.contains(&expected_service));
            assert!(
                !calls.contains(MACOS_LINK_KEYCHAIN_SERVICE),
                "named instance must never look up the production credential service"
            );
        }

        // Pointing HERDR_MCP_CONFIG_DIR directly at the production config dir
        // on a named instance must also fail closed before touching credentials.
        let prod_pointed_env = HashMap::from([
            ("HERDR_MCP_INSTANCE".to_owned(), "a5f2-miss".to_owned()),
            (
                "HERDR_MCP_CONFIG_DIR".to_owned(),
                prod_dir.to_string_lossy().into_owned(),
            ),
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            ("USER".to_owned(), account.to_owned()),
            (
                "HERDR_MCP_TOKEN".to_owned(),
                "a5f2-isolated-runtime-token".to_owned(),
            ),
        ]);
        let prod_err = load_link_run_config_from_env(prod_pointed_env)
            .expect_err("named instance pointing at production config dir must fail closed");
        assert!(
            prod_err
                .to_string()
                .contains("refusing to use production config directory")
        );
        assert!(!prod_touched.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn host_link_config_named_instance_loads_isolated_credential() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-host-link-iso-main-{}-{unique}",
            std::process::id()
        ));
        let temp_home = root.join("home");
        let prod_dir = temp_home.join(".config/herdr-mcp");
        let isolated_dir = root.join("isolated-p11");
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::create_dir_all(&isolated_dir).unwrap();
        std::fs::set_permissions(&isolated_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let named = InstanceId::parse("p11-iso").unwrap();
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let expected_service = format!("herdr-edge-link-{device_id}");
        let account = "p11-tester";
        let isolated_secret = "p11-host-isolated-device-secret";
        let prod_secret = "prod-secret-must-never-be-read";

        let prod_touched = root.join("prod-touched");
        #[cfg(target_os = "macos")]
        {
            install_fake_macos_credential_helper(&prod_dir, Some(&prod_touched));
            let _ = install_fake_macos_credential_helper(&isolated_dir, None);
        }
        #[cfg(target_os = "linux")]
        {
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                MACOS_LINK_KEYCHAIN_SERVICE,
                account,
                prod_secret,
            )
            .unwrap();
        }
        let _ = prod_secret;

        let mut isolated_cfg = Config::missing_file_default_for_instance(&named);
        isolated_cfg
            .set_edge_public_origin("https://edge.example.test")
            .unwrap();
        isolated_cfg.set_edge_device_id(device_id).unwrap();
        isolated_cfg
            .save(&isolated_dir.join("config.json"))
            .unwrap();
        crate::credential_store::store_in_config_dir(
            &isolated_dir,
            &expected_service,
            account,
            isolated_secret,
        )
        .unwrap();

        let paths = RuntimePaths {
            instance: named,
            config_dir: isolated_dir.clone(),
            config_file: isolated_dir.join("config.json"),
            dev_state_dir: root.join("dev-state"),
            herdr_socket: None,
        };
        let env_map = HashMap::from([
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            ("USER".to_owned(), account.to_owned()),
        ]);

        let daemon_cfg = load_link_config_for_host_from_env(
            &paths,
            &isolated_cfg,
            19873,
            "host-in-memory-runtime-token",
            env_map.clone(),
        )
        .expect("host link config must load isolated credential")
        .expect("Edge config is present");
        assert_eq!(daemon_cfg.workstation_id, device_id);
        assert_eq!(
            daemon_cfg.device_auth.expose_bearer_for_store(),
            isolated_secret
        );
        assert_eq!(daemon_cfg.runtime_endpoint, "http://127.0.0.1:19873/mcp");
        assert_eq!(daemon_cfg.runtime_token, "host-in-memory-runtime-token");
        assert_eq!(daemon_cfg.edge_url, "wss://edge.example.test/ws");
        assert!(
            daemon_cfg.runtime_control_path.starts_with(&isolated_dir),
            "expected runtime_control_path inside {}, got {}",
            isolated_dir.display(),
            daemon_cfg.runtime_control_path.display()
        );
        assert!(!prod_touched.exists());

        // Explicit HERDR_LINK_TOKEN still takes precedence over isolated credential store.
        let mut explicit_env = env_map;
        explicit_env.insert(
            "HERDR_LINK_TOKEN".to_owned(),
            "explicit-host-link-token".to_owned(),
        );
        let explicit_cfg = load_link_config_for_host_from_env(
            &paths,
            &isolated_cfg,
            19873,
            "host-in-memory-runtime-token",
            explicit_env,
        )
        .expect("explicit token override")
        .expect("Edge config is present");
        assert_eq!(
            explicit_cfg.device_auth.expose_bearer_for_store(),
            "explicit-host-link-token"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn host_link_config_named_instance_missing_credential_or_prod_dir_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-host-link-iso-fail-{}-{unique}",
            std::process::id()
        ));
        let temp_home = root.join("home");
        let prod_dir = temp_home.join(".config/herdr-mcp");
        let isolated_dir = root.join("isolated-missing");
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::create_dir_all(&isolated_dir).unwrap();
        std::fs::set_permissions(&isolated_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let named = InstanceId::parse("p11-miss").unwrap();
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let expected_service = format!("herdr-edge-link-{device_id}");
        let account = "p11-tester";
        let prod_secret = "prod-secret-must-never-leak";

        let prod_touched = root.join("prod-touched");
        #[cfg(target_os = "macos")]
        {
            install_fake_macos_credential_helper(&prod_dir, Some(&prod_touched));
            let _ = install_fake_macos_credential_helper(&isolated_dir, None);
        }
        #[cfg(target_os = "linux")]
        {
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                MACOS_LINK_KEYCHAIN_SERVICE,
                account,
                prod_secret,
            )
            .unwrap();
            crate::credential_store::store_in_config_dir(
                &prod_dir,
                &expected_service,
                account,
                prod_secret,
            )
            .unwrap();
        }

        let mut isolated_cfg = Config::missing_file_default_for_instance(&named);
        isolated_cfg
            .set_edge_public_origin("https://edge.example.test")
            .unwrap();
        isolated_cfg.set_edge_device_id(device_id).unwrap();
        isolated_cfg
            .save(&isolated_dir.join("config.json"))
            .unwrap();

        let isolated_paths = RuntimePaths {
            instance: named.clone(),
            config_dir: isolated_dir.clone(),
            config_file: isolated_dir.join("config.json"),
            dev_state_dir: root.join("dev-state"),
            herdr_socket: None,
        };
        let env_map = HashMap::from([
            ("HOME".to_owned(), temp_home.to_string_lossy().into_owned()),
            ("USER".to_owned(), account.to_owned()),
        ]);

        let err = load_link_config_for_host_from_env(
            &isolated_paths,
            &isolated_cfg,
            19873,
            "host-in-memory-runtime-token",
            env_map.clone(),
        )
        .expect_err("missing isolated credential must fail closed");
        assert!(err.contains("named instance 'p11-miss'"), "got: {err}");
        assert!(err.contains(&expected_service), "got: {err}");
        assert!(!err.contains(prod_secret), "secret leaked into error text");
        assert!(!prod_touched.exists());

        // Pointing a named instance host at the production config dir must fail closed
        // even when HERDR_LINK_TOKEN is explicitly provided.
        let prod_paths = RuntimePaths {
            instance: named,
            config_dir: prod_dir.clone(),
            config_file: prod_dir.join("config.json"),
            dev_state_dir: root.join("dev-state"),
            herdr_socket: None,
        };
        let mut explicit_env = env_map;
        explicit_env.insert(
            "HERDR_LINK_TOKEN".to_owned(),
            "explicit-token-must-still-be-rejected".to_owned(),
        );
        let prod_err = load_link_config_for_host_from_env(
            &prod_paths,
            &isolated_cfg,
            19873,
            "host-in-memory-runtime-token",
            explicit_env,
        )
        .expect_err("named instance pointing at production config dir must fail closed");
        assert!(
            prod_err.contains("refusing to use production config directory"),
            "got: {prod_err}"
        );
        assert!(!prod_touched.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn startup_self_claim_upgrades_200_keeps_bearer_on_409_and_downgrades_on_404() {
        use std::io::{BufRead, BufReader, Read, Write};
        let dir = std::env::temp_dir().join(format!(
            "herdr-link-run-self-claim-{}-{}",
            std::process::id(),
            crate::device_auth::unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bearer = "devsec_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let account = "testuser";
        #[cfg(target_os = "macos")]
        let _ = install_fake_macos_credential_helper(&dir, None);
        crate::device_auth::DeviceCredentialStore::store_in_config_dir(
            &dir,
            &crate::device_auth::device_credential_service(dev),
            account,
            &crate::device_auth::DeviceAuthMaterial::BearerSecret(bearer.to_owned()),
        )
        .unwrap();

        let make_daemon_cfg = |port: u16| LinkDaemonConfig {
            edge_url: format!("ws://127.0.0.1:{port}/ws/{dev}"),
            workstation_id: dev.to_owned(),
            device_name: None,
            device_auth: crate::device_auth::DeviceAuthMaterial::BearerSecret(bearer.to_owned()),
            runtime_token: "rt".to_owned(),
            runtime_endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            runtime_generation: "gen-1".to_owned(),
            runtime_version: None,
            contract_epoch: 6,
            contract_hash: PUBLIC_CONTRACT_HASH.to_owned(),
            runtime_control_path: dir.join("rc.json"),
            runtime_status_path: dir.join("rs.json"),
            runtime_control_poll_ms: 100,
            public_origin: Some(format!("http://127.0.0.1:{port}")),
            link_upstream_origin: None,
            preferred_route_kind: None,
            ladder: None,
        };

        let read_req = |stream: &mut std::net::TcpStream| -> (String, Vec<u8>) {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                let t = h.trim_end_matches(['\r', '\n']);
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut body).unwrap();
            }
            (path, body)
        };
        let write_resp = |stream: &mut std::net::TcpStream, status: u16, body: &str| {
            let resp = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        };

        // 1) 404 on challenge -> stays BearerSecret.
        let l404 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p404 = l404.local_addr().unwrap().port();
        let h404 = std::thread::spawn(move || {
            let (mut s, _) = l404.accept().unwrap();
            let _ = read_req(&mut s);
            write_resp(&mut s, 404, r#"{"ok":false,"error":"not_found"}"#);
        });
        let mut cfg = make_daemon_cfg(p404);
        maybe_self_claim_on_startup_with_origin(
            &dir,
            &format!("http://127.0.0.1:{p404}"),
            account,
            true,
            &mut cfg,
        );
        assert!(matches!(
            cfg.device_auth,
            crate::device_auth::DeviceAuthMaterial::BearerSecret(_)
        ));
        h404.join().unwrap();

        // 2) 409 on self-claim -> keeps BearerSecret, never upgrades.
        let l409 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p409 = l409.local_addr().unwrap().port();
        let h409 = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = l409.accept().unwrap();
                let (path, _) = read_req(&mut s);
                if idx == 0 {
                    assert_eq!(path, "/auth/challenge");
                    write_resp(
                        &mut s,
                        200,
                        &format!(
                            r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"n","workstation_id":"{dev}","host":"127.0.0.1","purpose":"self_claim"}}"#
                        ),
                    );
                } else {
                    assert_eq!(path, "/devices/self-claim");
                    write_resp(
                        &mut s,
                        409,
                        r#"{"ok":false,"code":"public_key_already_bound"}"#,
                    );
                }
            }
        });
        maybe_self_claim_on_startup_with_origin(
            &dir,
            &format!("http://127.0.0.1:{p409}"),
            account,
            true,
            &mut cfg,
        );
        assert!(matches!(
            cfg.device_auth,
            crate::device_auth::DeviceAuthMaterial::BearerSecret(_)
        ));
        h409.join().unwrap();

        // 3) 200 on self-claim -> upgrades in-memory LinkDaemonConfig to BearerAndEd25519.
        let l200 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p200 = l200.local_addr().unwrap().port();
        let h200 = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = l200.accept().unwrap();
                let (path, body) = read_req(&mut s);
                if idx == 0 {
                    assert_eq!(path, "/auth/challenge");
                    write_resp(
                        &mut s,
                        200,
                        &format!(
                            r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"n2","workstation_id":"{dev}","host":"127.0.0.1","purpose":"self_claim"}}"#
                        ),
                    );
                } else {
                    assert_eq!(path, "/devices/self-claim");
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let pk = v["public_key"].as_str().unwrap();
                    let raw = crate::device_auth::decode_canonical_b64u_fixed::<32>(pk).unwrap();
                    let fp = crate::device_auth::sha256_hex_bytes(&raw);
                    write_resp(
                        &mut s,
                        200,
                        &format!(r#"{{"ok":true,"public_key_fingerprint":"{fp}"}}"#),
                    );
                }
            }
        });
        maybe_self_claim_on_startup_with_origin(
            &dir,
            &format!("http://127.0.0.1:{p200}"),
            account,
            true,
            &mut cfg,
        );
        assert!(matches!(
            cfg.device_auth,
            crate::device_auth::DeviceAuthMaterial::BearerAndEd25519 { .. }
        ));
        h200.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
