#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use crate::cli::ServiceCommand;
use crate::cli::WorkerCommand;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use crate::config::Config;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use crate::instance::InstanceId;
#[cfg(target_os = "macos")]
use crate::link::ownership::LINK_PROD_LABEL;
use crate::locale::Locale;
use crate::paths::RuntimePaths;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use reqwest::blocking::{Client, Response};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use serde_json::json;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::env;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::fmt;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::fs::{self, OpenOptions};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::io::BufRead;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::io::Write;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
use url::Url;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const LEGACY_LINK_KEYCHAIN_SERVICE: &str = crate::device_auth::LEGACY_LINK_CREDENTIAL_SERVICE;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const PAIRING_VIA_RELAY_ENV: &str = "HERDR_MCP_PAIRING_VIA_RELAY";
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const PAIRING_CONSUME_MAX_REQUEST_BYTES: usize = 8 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const PAIRING_CONSUME_MAX_RESPONSE_BYTES: usize = 64 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const RELAY_PAIRING_PATH_HEADER: &str = "x-herdr-relay-path";
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const RELAY_PAIRING_PATH_VALUE: &str = "pairing.v1";

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pairing_via_relay_enabled(flag: bool, env_value: Option<&str>) -> bool {
    flag || env_value.map(str::trim) == Some("1")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct FleetLinkIdentity {
    edge_origin: String,
    workstation_id: String,
    auth: crate::device_auth::DeviceAuthMaterial,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PairingTransport {
    Direct,
    Relay(String),
}

#[derive(Clone, Debug)]
pub(crate) struct EnrolledCredential {
    pub(crate) device_id: String,
    pub(crate) workstation_id: String,
    pub(crate) auth: crate::device_auth::DeviceAuthMaterial,
    pub(crate) recovered_existing: bool,
    /// The device secret was loaded from the local credential store rather than
    /// minted by this pairing, so a later run can re-adopt it without the Worker.
    pub(crate) credential_persisted: bool,
    /// Recorded only when `--pairing-via-relay` / `HERDR_MCP_PAIRING_VIA_RELAY=1`
    /// opted into the relay-capable pairing flow. `None` preserves the legacy
    /// direct `worker connect` output without adding `pairing_transport`.
    pub(crate) pairing_transport: Option<PairingTransport>,
    /// Validated `https://<worker>.<subdomain>.workers.dev` upstream origin
    /// returned authoritatively by the Edge Worker on pairing consume, if any.
    pub(crate) link_upstream_origin: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pairing_create_request_body(
    ttl_seconds: u64,
    name: Option<&str>,
    recover_device_id: Option<&str>,
    direct_only: bool,
) -> Value {
    let mut body = json!({ "ttl_seconds": ttl_seconds });
    if let Some(name) = name {
        body["name"] = json!(name);
    }
    if let Some(device_id) = recover_device_id {
        body["recover_device_id"] = json!(device_id);
    }
    if direct_only {
        body["transport_policy"] = json!("direct_only");
    }
    body
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pairing_consume_request_body(pairing_id: &str, code: &str, name: Option<&str>) -> Value {
    match name {
        Some(name) => json!({ "pairing_id": pairing_id, "code": code, "name": name }),
        None => json!({ "pairing_id": pairing_id, "code": code }),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn automation_create_request_body(name: &str, device: &str) -> Value {
    json!({ "name": name, "device": device })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn connector_revoke_request_body(connector_id: &str) -> Value {
    json!({ "connector_id": connector_id })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn connector_client_revoke_request_body(client_id: &str) -> Value {
    json!({ "client_id": client_id })
}

fn format_pairing_expiry(expires_at_ms: u64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(expires_at_ms) * 1_000_000)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
}

fn inventory_now_ms() -> u64 {
    OffsetDateTime::now_utc()
        .unix_timestamp_nanos()
        .max(0)
        .saturating_div(1_000_000)
        .min(i128::from(u64::MAX)) as u64
}

fn readable_age(now_ms: u64, timestamp_ms: u64) -> String {
    if timestamp_ms > now_ms {
        return "clock skew".to_owned();
    }
    let seconds = now_ms.saturating_sub(timestamp_ms) / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 60 * 60 {
        format!("{}m", seconds / 60)
    } else if seconds < 24 * 60 * 60 {
        format!("{}h", seconds / (60 * 60))
    } else if seconds < 30 * 24 * 60 * 60 {
        format!("{}d", seconds / (24 * 60 * 60))
    } else if seconds < 365 * 24 * 60 * 60 {
        format!("{}mo", seconds / (30 * 24 * 60 * 60))
    } else {
        format!("{}y", seconds / (365 * 24 * 60 * 60))
    }
}

fn readable_timestamp(timestamp_ms: u64, now_ms: u64) -> String {
    let absolute = format_pairing_expiry(timestamp_ms).unwrap_or_else(|| "invalid time".to_owned());
    let age = readable_age(now_ms, timestamp_ms);
    if age == "clock skew" {
        format!("{absolute} (clock skew)")
    } else {
        format!("{absolute} ({age} ago)")
    }
}

fn annotate_inventory_entry(
    entry: &mut Value,
    created_at_ms: Option<u64>,
    last_used_at_ms: Option<u64>,
    now_ms: u64,
    unknown_legacy_usage: bool,
) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    object.insert(
        "age".to_owned(),
        Value::String(
            created_at_ms
                .map(|value| readable_age(now_ms, value))
                .unwrap_or_else(|| "unknown".to_owned()),
        ),
    );
    match last_used_at_ms {
        Some(value) => {
            object.insert(
                "last_used".to_owned(),
                Value::String(readable_timestamp(value, now_ms)),
            );
            object.insert("usage_state".to_owned(), Value::String("used".to_owned()));
        }
        None if unknown_legacy_usage => {
            object.insert(
                "last_used".to_owned(),
                Value::String("unknown (pre-v0.4.6)".to_owned()),
            );
            object.insert(
                "usage_state".to_owned(),
                Value::String("unknown_legacy".to_owned()),
            );
        }
        None => {
            object.insert(
                "last_used".to_owned(),
                Value::String("never used".to_owned()),
            );
            object.insert(
                "usage_state".to_owned(),
                Value::String("never_used".to_owned()),
            );
        }
    }
}

/// Scope label for the CLI-only `current_configured_device` annotation. It
/// describes the local enrollment configuration, never physical identity or
/// reachability.
const CURRENT_CONFIGURED_DEVICE_SCOPE: &str = "configured_enrollment_not_physical_device";

/// Local-annotation fields are owned by the CLI. A Worker (or any proxy in
/// front of it) may not assert which inventory row belongs to this machine.
const UNTRUSTED_LOCAL_DEVICE_ANNOTATION_FIELDS: [&str; 3] = [
    "current_configured_device",
    "current_configured_device_scope",
    "is_current_device",
];

fn strip_untrusted_local_device_annotations(payload: &mut Value) {
    if let Some(object) = payload.as_object_mut() {
        for field in UNTRUSTED_LOCAL_DEVICE_ANNOTATION_FIELDS {
            object.remove(field);
        }
    }
    if let Some(devices) = payload.get_mut("devices").and_then(Value::as_array_mut) {
        for device in devices {
            let Some(object) = device.as_object_mut() else {
                continue;
            };
            for field in UNTRUSTED_LOCAL_DEVICE_ANNOTATION_FIELDS {
                object.remove(field);
            }
        }
    }
}

fn unique_device_row_matches(payload: &Value, device_id: &str) -> bool {
    let Some(devices) = payload.get("devices").and_then(Value::as_array) else {
        return false;
    };
    let mut matching = devices.iter().filter(|device| {
        device
            .get("device_id")
            .and_then(Value::as_str)
            .and_then(|value| crate::config::normalize_device_id(value).ok())
            .as_deref()
            == Some(device_id)
    });
    matching.next().is_some() && matching.next().is_none()
}

fn render_device_inventory(
    mut payload: Value,
    now_ms: u64,
    current_configured_device_id: Option<&str>,
) -> Value {
    strip_untrusted_local_device_annotations(&mut payload);
    if let Some(devices) = payload.get_mut("devices").and_then(Value::as_array_mut) {
        for device in devices {
            let created = device.get("enrolled_at_ms").and_then(Value::as_u64);
            let last_used = device.get("last_seen_at_ms").and_then(Value::as_u64);
            annotate_inventory_entry(device, created, last_used, now_ms, false);
        }
    }
    // `true` only when the inventory contains exactly one row with the locally
    // configured device id. Anything ambiguous or unproven stays `null`.
    let current_configured_device = match current_configured_device_id {
        Some(device_id) if unique_device_row_matches(&payload, device_id) => Value::Bool(true),
        _ => Value::Null,
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "current_configured_device".to_owned(),
            current_configured_device,
        );
        object.insert(
            "current_configured_device_scope".to_owned(),
            Value::String(CURRENT_CONFIGURED_DEVICE_SCOPE.to_owned()),
        );
    }
    payload
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn connector_platform_key(connector: &Value) -> String {
    connector
        .get("connector_name")
        .and_then(Value::as_str)
        .or_else(|| connector.get("client_name").and_then(Value::as_str))
        .or_else(|| connector.get("client_id").and_then(Value::as_str))
        .unwrap_or("unknown")
        .trim()
        .to_lowercase()
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn plan_stale_connector_prune(payload: &Value, now_ms: u64, idle_days: u64) -> Vec<Value> {
    let idle_threshold_ms = idle_days.saturating_mul(24 * 60 * 60 * 1_000);
    let Some(connectors) = payload.get("connectors").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut active_by_platform: std::collections::BTreeMap<String, Vec<&Value>> =
        std::collections::BTreeMap::new();
    for conn in connectors {
        if conn.get("status").and_then(Value::as_str) == Some("active") {
            active_by_platform
                .entry(connector_platform_key(conn))
                .or_default()
                .push(conn);
        }
    }

    let mut candidates = Vec::new();
    for (platform, mut group) in active_by_platform {
        if group.len() <= 1 {
            continue;
        }
        // Sort so the primary active connector is first: highest last_used_at_ms, then highest created_at_ms.
        group.sort_by(|a, b| {
            let a_used = a
                .get("last_used_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let b_used = b
                .get("last_used_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let a_created = a.get("created_at_ms").and_then(Value::as_u64).unwrap_or(0);
            let b_created = b.get("created_at_ms").and_then(Value::as_u64).unwrap_or(0);
            b_used.cmp(&a_used).then_with(|| b_created.cmp(&a_created))
        });
        let primary_id = group[0]
            .get("connector_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for conn in group.into_iter().skip(1) {
            let Some(conn_id) = conn.get("connector_id").and_then(Value::as_str) else {
                continue;
            };
            let has_label = conn
                .get("platform_account")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if has_label {
                continue;
            }
            let created_ms = conn
                .get("created_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(now_ms);
            let last_used_ms = conn.get("last_used_at_ms").and_then(Value::as_u64);
            let reference_ms = last_used_ms.unwrap_or(created_ms);
            let idle_ms = now_ms.saturating_sub(reference_ms);
            if idle_ms >= idle_threshold_ms {
                candidates.push(json!({
                    "connector_id": conn_id,
                    "platform": platform,
                    "primary_connector_id": primary_id,
                    "usage_state": if last_used_ms.is_some() { "stale_duplicate" } else { "never_used_duplicate" },
                    "idle_days": idle_ms / (24 * 60 * 60 * 1_000),
                    "revoke_command": format!("herdr-mcp connector revoke {conn_id} --confirm"),
                }));
            }
        }
    }
    candidates
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn render_connector_inventory(mut payload: Value, now_ms: u64, include_all: bool) -> Value {
    let stale_candidates = plan_stale_connector_prune(&payload, now_ms, 14);
    let stale_ids: std::collections::BTreeSet<String> = stale_candidates
        .iter()
        .filter_map(|c| {
            c.get("connector_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();

    let mut platform_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut primary_by_platform: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    if let Some(connectors) = payload.get("connectors").and_then(Value::as_array) {
        let mut grouped: std::collections::BTreeMap<String, Vec<&Value>> =
            std::collections::BTreeMap::new();
        for conn in connectors {
            if conn.get("status").and_then(Value::as_str) == Some("active") {
                grouped
                    .entry(connector_platform_key(conn))
                    .or_default()
                    .push(conn);
            }
        }
        for (platform, mut group) in grouped {
            platform_counts.insert(platform.clone(), group.len());
            group.sort_by(|a, b| {
                let a_used = a
                    .get("last_used_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let b_used = b
                    .get("last_used_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let a_created = a.get("created_at_ms").and_then(Value::as_u64).unwrap_or(0);
                let b_created = b.get("created_at_ms").and_then(Value::as_u64).unwrap_or(0);
                b_used.cmp(&a_used).then_with(|| b_created.cmp(&a_created))
            });
            if let Some(primary_id) = group
                .first()
                .and_then(|c| c.get("connector_id"))
                .and_then(Value::as_str)
            {
                primary_by_platform.insert(platform, primary_id.to_owned());
            }
        }
    }

    if let Some(connectors) = payload.get_mut("connectors").and_then(Value::as_array_mut) {
        if !include_all {
            connectors.retain(|connector| {
                connector.get("status").and_then(Value::as_str) != Some("revoked")
            });
        }
        for connector in connectors {
            let created = connector.get("created_at_ms").and_then(Value::as_u64);
            let last_used = connector.get("last_used_at_ms").and_then(Value::as_u64);
            annotate_inventory_entry(connector, created, last_used, now_ms, false);
            if connector.get("status").and_then(Value::as_str) == Some("active") {
                let platform = connector_platform_key(connector);
                let count = platform_counts.get(&platform).copied().unwrap_or(1);
                let conn_id = connector
                    .get("connector_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let is_primary = primary_by_platform
                    .get(&platform)
                    .is_some_and(|p| p == &conn_id);
                let is_stale_candidate = stale_ids.contains(&conn_id);
                let hygiene_status = if count <= 1 {
                    "single_active"
                } else if is_primary {
                    "primary_active"
                } else if is_stale_candidate {
                    "stale_duplicate_candidate"
                } else {
                    "active_sibling"
                };
                if let Some(obj) = connector.as_object_mut() {
                    obj.insert(
                        "routing_hygiene".to_owned(),
                        json!({
                            "status": hygiene_status,
                            "platform_active_count": count,
                            "prune_recommended": is_stale_candidate,
                            "cleanup_hint": if is_stale_candidate {
                                Value::String(format!("herdr-mcp connector revoke {conn_id} --confirm"))
                            } else if count > 1 && !is_primary {
                                Value::String(format!("herdr-mcp connector label {conn_id} <platform>-<account>"))
                            } else {
                                Value::Null
                            }
                        }),
                    );
                }
            }
        }
    }
    if let Some(legacy) = payload
        .get_mut("legacy_clients")
        .and_then(Value::as_array_mut)
    {
        if !include_all {
            legacy.retain(|client| {
                client.get("registration_state").and_then(Value::as_str) != Some("revoked")
            });
        }
        for client in legacy {
            let created = client.get("created_at_ms").and_then(Value::as_u64);
            let last_used = client.get("last_used_at_ms").and_then(Value::as_u64);
            annotate_inventory_entry(client, created, last_used, now_ms, true);
        }
    }

    let duplicate_groups: Vec<Value> = platform_counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(platform, count)| {
            json!({
                "platform": platform,
                "active_count": count,
                "primary_connector_id": primary_by_platform.get(platform).cloned().unwrap_or_default(),
            })
        })
        .collect();

    let listed_counts = displayed_connector_token_counts(&payload);
    if let Some(object) = payload.as_object_mut() {
        // Preserve the Edge aggregate for backward compatibility, but make its
        // scope explicit because the default CLI view intentionally hides
        // revoked/history rows. The displayed-record aggregate is always
        // directly reconcilable with the rows the operator can see.
        object.insert(
            "inventory_filter".to_owned(),
            json!(if include_all { "all" } else { "actionable" }),
        );
        if object.contains_key("token_counts") {
            object.insert("token_counts_scope".to_owned(), json!("all_stored"));
        }
        object.insert("listed_token_counts".to_owned(), listed_counts);
        object.insert(
            "listed_token_counts_scope".to_owned(),
            json!("displayed_records"),
        );
        object.insert(
            "routing_hygiene_summary".to_owned(),
            json!({
                "duplicate_platform_groups": duplicate_groups,
                "stale_connector_candidates": stale_candidates,
                "prune_command": "herdr-mcp connector prune-stale --dry-run",
            }),
        );
    }
    payload
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn displayed_connector_token_counts(payload: &Value) -> Value {
    let mut active_access = 0_u64;
    let mut active_refresh = 0_u64;
    for key in ["connectors", "legacy_clients"] {
        if let Some(entries) = payload.get(key).and_then(Value::as_array) {
            for entry in entries {
                active_access = active_access.saturating_add(
                    entry
                        .get("active_access_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                active_refresh = active_refresh.saturating_add(
                    entry
                        .get("active_refresh_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
            }
        }
    }
    json!({"active_access": active_access, "active_refresh": active_refresh})
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn render_automation_inventory(mut payload: Value, now_ms: u64) -> Value {
    if let Some(automations) = payload.get_mut("automations").and_then(Value::as_array_mut) {
        for automation in automations {
            let created = automation.get("created_at_ms").and_then(Value::as_u64);
            let last_used = automation.get("last_used_at_ms").and_then(Value::as_u64);
            annotate_inventory_entry(automation, created, last_used, now_ms, false);
        }
    }
    payload
}

#[cfg(any(target_os = "linux", test))]
fn worker_command_requires_supported_workstation(command: &WorkerCommand) -> bool {
    !matches!(
        command,
        WorkerCommand::List
            | WorkerCommand::ConnectorList { .. }
            | WorkerCommand::ConnectorInspect { .. }
            | WorkerCommand::ConnectorClientList { .. }
            | WorkerCommand::ConnectorClientInspect { .. }
            | WorkerCommand::ConnectorPruneStale { confirm: false, .. }
            | WorkerCommand::AutomationList
    )
}

fn worker_command_allows_named_instance(command: &WorkerCommand) -> bool {
    matches!(
        command,
        WorkerCommand::Connect {
            isolated_config_dir: Some(_),
            ..
        } | WorkerCommand::Revoke {
            isolated_config_dir: Some(_),
            ..
        }
    )
}

pub fn run(command: WorkerCommand, language: Locale) -> Result<ExitCode, String> {
    let paths = RuntimePaths::discover()?;
    if paths.instance.is_named() && !worker_command_allows_named_instance(&command) {
        return Err(language
            .text(
                "Worker pairing is available only on the default Herdr instance",
                "Worker 配对仅可用于默认 Herdr 实例",
                "Worker pairing は既定の Herdr instance でのみ利用できます",
            )
            .to_owned());
    }
    #[cfg(target_os = "linux")]
    if worker_command_requires_supported_workstation(&command) {
        crate::linux_service_manager::ensure_supported_linux_workstation("Worker mutation")?;
    }
    match command {
        WorkerCommand::List => list_devices(&paths),
        WorkerCommand::Bootstrap => crate::worker_bootstrap::run(&paths, language),
        WorkerCommand::Update => {
            let result = crate::worker_bootstrap::update_current_worker(&paths)?;
            print_json(&result)?;
            Ok(ExitCode::SUCCESS)
        }
        WorkerCommand::Pair {
            ttl_seconds,
            name,
            recover_device_id,
            direct_only,
        } => create_pairing(
            &paths,
            ttl_seconds,
            name.as_deref(),
            recover_device_id.as_deref(),
            direct_only,
            language,
        ),
        WorkerCommand::Enroll {
            machine,
            ttl_seconds,
            name,
            recover_device_id,
            pairing_via_relay,
            direct_only,
            isolated_config_dir,
            remote_binary,
        } => enroll_worker_on_machine(
            &paths,
            &machine,
            ttl_seconds,
            name.as_deref(),
            recover_device_id.as_deref(),
            pairing_via_relay,
            direct_only,
            isolated_config_dir.as_deref(),
            remote_binary.as_deref(),
            language,
        ),
        WorkerCommand::Connect {
            pairing_address,
            pairing_stdin,
            name,
            pairing_via_relay,
            direct_only,
            isolated_config_dir,
        } => {
            let name = name.or_else(crate::device_name::system_device_display_name);
            let pairing_via_relay = pairing_via_relay_enabled(
                pairing_via_relay,
                env::var(PAIRING_VIA_RELAY_ENV).ok().as_deref(),
            );
            if direct_only && pairing_via_relay {
                return Err(
                    "direct-only pairing cannot be combined with --pairing-via-relay or HERDR_MCP_PAIRING_VIA_RELAY=1"
                        .to_owned(),
                );
            }
            run_connect_command(
                &paths,
                pairing_address.as_deref(),
                pairing_stdin,
                name.as_deref(),
                pairing_via_relay,
                direct_only,
                isolated_config_dir.as_deref(),
                language,
            )
        }
        WorkerCommand::SelfClaim { json } => run_self_claim(&paths, json),
        WorkerCommand::Rename { name } => rename_current_device(&paths, &name),
        WorkerCommand::Revoke {
            device_id,
            isolated_config_dir,
        } => {
            if let Some(isolated_dir) = isolated_config_dir {
                revoke_isolated_device(&paths, &isolated_dir, &device_id)
            } else {
                revoke_device(&paths, &device_id)
            }
        }
        WorkerCommand::CredentialRepairPrepare => prepare_device_credential_repair(&paths),
        WorkerCommand::CredentialRepairApply {
            device_id,
            credential_verifier_sha256,
        } => apply_device_credential_repair(&paths, &device_id, &credential_verifier_sha256),
        WorkerCommand::CredentialRepairFinalize => finalize_device_credential_repair(&paths),
        WorkerCommand::ConnectorApprove { request_id } => {
            approve_connector(&paths, &request_id, language)
        }
        WorkerCommand::ConnectorCancel { request_id } => cancel_connector(&paths, &request_id),
        WorkerCommand::ConnectorList { include_all } => list_connectors(&paths, include_all),
        WorkerCommand::ConnectorInspect { target_id, json } => {
            inspect_connector_stage(&paths, &target_id, json)
        }
        WorkerCommand::ConnectorClientCreate {
            name,
            redirect_uris,
            token_auth,
            json,
        } => create_managed_oauth_client(&paths, &name, &redirect_uris, &token_auth, json),
        WorkerCommand::ConnectorClientList { include_all, json } => {
            list_managed_oauth_clients(&paths, include_all, json)
        }
        WorkerCommand::ConnectorClientInspect { client_id, json } => {
            inspect_managed_oauth_client(&paths, &client_id, json)
        }
        WorkerCommand::ConnectorClientRotate { client_id, json } => {
            rotate_managed_oauth_client(&paths, &client_id, json)
        }
        WorkerCommand::ConnectorClientRevokeManaged { client_id, json } => {
            revoke_managed_oauth_client(&paths, &client_id, json)
        }
        WorkerCommand::ConnectorRevoke { connector_id } => revoke_connector(&paths, &connector_id),
        WorkerCommand::ConnectorPruneStale { confirm, idle_days } => {
            prune_stale_connectors(&paths, confirm, idle_days)
        }
        WorkerCommand::ConnectorClientRevoke { client_id } => {
            revoke_connector_client(&paths, &client_id)
        }
        WorkerCommand::ConnectorLabel {
            connector_id,
            platform_account,
        } => label_connector(&paths, &connector_id, platform_account.as_deref()),
        WorkerCommand::ConnectorPlannerControl { action, request_id } => {
            connector_planner_control(&paths, &action, request_id.as_deref())
        }
        WorkerCommand::ConnectorWebChatControl {
            connector_id,
            device_id,
            endpoint_ref,
            provider,
            account_ref,
            allowed,
            device_wide,
        } => set_connector_webchat_control(
            &paths,
            &WebChatControlRequest {
                selector: &connector_id,
                device_id: &device_id,
                endpoint_ref: &endpoint_ref,
                provider: &provider,
                account_ref: &account_ref,
                allowed,
                device_wide,
            },
        ),
        WorkerCommand::ConnectorPageAssistOrphans {
            from,
            to,
            device_id,
        } => connector_page_assist_orphans(
            &paths,
            from.as_deref(),
            to.as_deref(),
            device_id.as_deref(),
        ),
        WorkerCommand::ConnectorPageAssistMigrate {
            from,
            to,
            idempotency_key,
            plan_digest,
        } => connector_page_assist_migrate(
            &paths,
            &from,
            &to,
            idempotency_key.as_deref(),
            plan_digest.as_deref(),
        ),
        WorkerCommand::ConnectorPageAssist {
            connector_id,
            device_id,
            endpoint_ref,
            allowed,
        } => set_connector_page_assist(&paths, &connector_id, &device_id, &endpoint_ref, allowed),
        WorkerCommand::AutomationCreate { name, device } => {
            create_automation(&paths, &name, &device)
        }
        WorkerCommand::AutomationList => list_automations(&paths),
        WorkerCommand::AutomationRotate { client_id } => rotate_automation(&paths, &client_id),
        WorkerCommand::AutomationRevoke { client_id } => revoke_automation(&paths, &client_id),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn prepare_device_credential_repair(_paths: &RuntimePaths) -> Result<ExitCode, String> {
    Err("credential repair is supported on macOS and Linux enrolled devices".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn prepare_device_credential_repair(paths: &RuntimePaths) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "credential repair requires an enrolled device_id".to_owned())?;
    let device_id = crate::config::normalize_device_id(device_id)?;
    let account = current_account()?;
    let staging_service = crate::device_auth::recovery_credential_service(&device_id);
    let auth = crate::device_auth::DeviceAuthMaterial::generate_canonical_bearer()?;
    auth.validate_canonical_enrolled_material()?;
    crate::device_auth::DeviceCredentialStore::store_default(&staging_service, &account, &auth)?;
    let verifier = auth.verifier_sha256();
    print_json(&json!({
        "ok": true,
        "action": "credential_repair_prepare",
        "device_id": device_id,
        "credential_verifier_sha256": verifier,
        "staged": true,
        "secret_printed": false,
        "next": "run worker credential-repair apply from another enrolled fleet-admin device before finalize, or use worker pair --recover-device for exact-device recovery",
    }))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn apply_device_credential_repair(
    _paths: &RuntimePaths,
    _device_id: &str,
    _verifier: &str,
) -> Result<ExitCode, String> {
    Err("credential repair is supported on macOS and Linux enrolled devices".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn rebind_device_credential_verifier(
    identity: &FleetLinkIdentity,
    device_id: &str,
    verifier: &str,
) -> Result<Value, String> {
    let device_id = crate::config::normalize_device_id(device_id)?;
    if verifier.len() != 64
        || !verifier
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(
            "credential repair verifier must be exactly 64 lowercase hexadecimal characters"
                .to_owned(),
        );
    }
    let client = client_for_origin(&identity.edge_origin)?;
    let url = endpoint(&identity.edge_origin, "/devices/credential-rebind")?;
    let response = send_identity_post(
        &client,
        identity,
        url,
        &json!({
            "device_id": device_id,
            "credential_verifier_sha256": verifier,
        }),
    )
    .map_err(|error| format!("cannot apply device credential repair: {error}"))?;
    parse_device_json_response(response, "device credential repair")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn apply_device_credential_repair(
    paths: &RuntimePaths,
    device_id: &str,
    verifier: &str,
) -> Result<ExitCode, String> {
    let device_id = crate::config::normalize_device_id(device_id)?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let payload = rebind_device_credential_verifier(&identity, &device_id, verifier)?;
    print_json(&json!({
        "ok": true,
        "action": "credential_repair_apply",
        "device_id": payload.get("device_id").and_then(Value::as_str).unwrap_or(&device_id),
        "updated_at_ms": payload.get("updated_at_ms").and_then(Value::as_u64),
        "secret_printed": false,
        "next": "run worker credential-repair finalize on the repaired device",
    }))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn finalize_device_credential_repair(_paths: &RuntimePaths) -> Result<ExitCode, String> {
    Err("credential repair is supported on macOS and Linux enrolled devices".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn finalize_device_credential_repair(paths: &RuntimePaths) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "credential repair requires an enrolled device_id".to_owned())?;
    let device_id = crate::config::normalize_device_id(device_id)?;
    let target_service = config.edge_link_keychain_service().ok_or_else(|| {
        "credential repair requires a device-specific credential service".to_owned()
    })?;
    let expected_service = crate::device_auth::device_credential_service(&device_id);
    if target_service != expected_service {
        return Err("configured credential service does not match the enrolled device".to_owned());
    }
    let account = current_account()?;
    let staging_service = crate::device_auth::recovery_credential_service(&device_id);
    let auth = crate::device_auth::DeviceCredentialStore::load_default(&staging_service, &account)
        .map_err(|error| format!("cannot load staged credential repair secret: {error}"))?;
    auth.validate_canonical_enrolled_material()?;

    crate::device_auth::DeviceCredentialStore::store_default(&target_service, &account, &auth)
        .map_err(|error| {
            format!("cannot commit repaired credential to the device service: {error}")
        })?;

    #[cfg(target_os = "macos")]
    crate::link::switch_prod_link_credential_service(paths, &device_id, &target_service)?;
    #[cfg(target_os = "linux")]
    crate::linux_service_manager::reconcile_link()?;

    crate::device_auth::DeviceCredentialStore::delete_default(&staging_service, &account).map_err(
        |error| format!("credential repair succeeded but staging cleanup failed: {error}"),
    )?;
    print_json(&json!({
        "ok": true,
        "action": "credential_repair_finalize",
        "device_id": device_id,
        "credential_service": target_service,
        "staging_deleted": true,
        "secret_printed": false,
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn list_devices(paths: &RuntimePaths) -> Result<ExitCode, String> {
    let (payload, current_configured_device_id) = cli_device_inventory(paths)?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("device_inventory_unavailable");
        return Err(format!("device inventory unavailable: {code}"));
    }
    let payload = render_device_inventory(
        payload,
        inventory_now_ms(),
        current_configured_device_id.as_deref(),
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode device inventory: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn cli_device_inventory(paths: &RuntimePaths) -> Result<(Value, Option<String>), String> {
    Ok((extension_fleet_snapshot(paths)?, None))
}

/// Fetch the device inventory for `device list` while keeping the exact local
/// identity that authenticated the request. The annotation is derived from that
/// same config/identity load, never from a second config read after HTTP.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn cli_device_inventory(paths: &RuntimePaths) -> Result<(Value, Option<String>), String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let owner = resolve_fleet_link_identity(paths, &config)?;
    let configured_device_id = configured_enrollment_device_id(&config, &owner);
    let client = client_for_origin(&owner.edge_origin)?;
    let fetch = fetch_device_inventory(&owner, &client)?;
    let configured_device_id = fetch.confirmed_configured_device_id(configured_device_id);
    if !fetch.ok {
        return Ok((fetch.failure_payload(), None));
    }
    let local = local_inventory_context(paths, &config, &owner)?;
    Ok((fetch.into_snapshot(local), configured_device_id))
}

/// Canonical local enrollment loaded from the same config that produced the
/// authenticated request. Missing, invalid, legacy, shared, or non-canonical
/// values intentionally yield `None` instead of a best-effort guess.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn configured_enrollment_device_id(
    config: &Config,
    identity: &FleetLinkIdentity,
) -> Option<String> {
    let device_id = crate::config::normalize_device_id(config.edge_device_id.as_deref()?).ok()?;
    let edge_origin = normalize_edge_origin(config.edge_public_origin.as_deref()?).ok()?;
    let identity_origin = normalize_edge_origin(&identity.edge_origin).ok()?;
    if identity_origin != edge_origin || identity.workstation_id != device_id {
        return None;
    }
    Some(device_id)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct DeviceInventoryFetch {
    payload: Value,
    ok: bool,
    http_status: u16,
    requested_origin: String,
    final_origin: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl DeviceInventoryFetch {
    /// A cross-origin redirect (or an unparseable final URL) means the CLI
    /// cannot prove the inventory came from the configured Worker origin.
    fn requested_origin_matches_response(&self) -> bool {
        self.final_origin.as_deref() == Some(self.requested_origin.as_str())
    }

    /// The locally derived configured-device indicator is publishable only when
    /// the inventory call actually succeeded and provably answered from the
    /// requested Worker origin. A redirect, an unparseable final URL, or a
    /// failed fetch leaves it unproven even when the local config carries an
    /// explicit device id.
    fn confirmed_configured_device_id(
        &self,
        configured_device_id: Option<String>,
    ) -> Option<String> {
        if self.ok && self.requested_origin_matches_response() {
            configured_device_id
        } else {
            None
        }
    }

    fn failure_payload(&self) -> Value {
        let code = self
            .payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("device_inventory_unavailable");
        json!({
            "ok": false,
            "code": code,
            "http_status": self.http_status,
        })
    }

    fn into_snapshot(self, local: Value) -> Value {
        assemble_fleet_snapshot(&self.payload, local)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn fetch_device_inventory(
    owner: &FleetLinkIdentity,
    client: &Client,
) -> Result<DeviceInventoryFetch, String> {
    let request_url = endpoint(&owner.edge_origin, "/devices")?;
    let requested_origin = canonical_origin(&request_url)
        .ok_or_else(|| "cannot canonicalize the Worker device inventory origin".to_owned())?;
    let response = send_identity_get(client, owner, request_url)
        .map_err(|error| format!("cannot read Worker device inventory: {error}"))?;
    let status = response.status;
    let final_origin = canonical_origin(&response.url);
    let payload: Value = serde_json::from_slice(&response.body)
        .map_err(|_| format!("Worker device inventory returned non-JSON HTTP {status}"))?;
    let ok = status.is_success() && payload.get("ok").and_then(Value::as_bool) == Some(true);
    Ok(DeviceInventoryFetch {
        payload,
        ok,
        http_status: status.as_u16(),
        requested_origin,
        final_origin,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn canonical_origin(url: &Url) -> Option<String> {
    normalize_edge_origin(url.origin().ascii_serialization().as_str()).ok()
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn assemble_fleet_snapshot(payload: &Value, local: Value) -> Value {
    json!({
        "ok": true,
        "devices": payload.get("devices").cloned().unwrap_or_else(|| json!([])),
        "observed_at_ms": payload.get("observed_at_ms").cloned().unwrap_or(Value::Null),
        "local": local,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn fleet_snapshot_with_identity(
    paths: &RuntimePaths,
    config: &Config,
    owner: &FleetLinkIdentity,
    client: &Client,
) -> Result<Value, String> {
    let fetch = fetch_device_inventory(owner, client)?;
    if !fetch.ok {
        return Ok(fetch.failure_payload());
    }
    let local = local_inventory_context(paths, config, owner)?;
    Ok(fetch.into_snapshot(local))
}

#[cfg(target_os = "macos")]
fn local_inventory_context(
    paths: &RuntimePaths,
    config: &Config,
    owner: &FleetLinkIdentity,
) -> Result<Value, String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is required to inspect the production Link".to_owned())?;
    let link = crate::link::ownership::collect_status_report(&home, &paths.config_dir);
    let alignment = link
        .get("production_runtime_alignment")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let local_device_id = config.edge_device_id.clone().or_else(|| {
        owner
            .workstation_id
            .starts_with("dev_")
            .then(|| owner.workstation_id.clone())
    });
    Ok(json!({
        "device_id": local_device_id,
        "runtime_version": crate::runtime_meta::runtime_version(),
        "runtime_generation": alignment.get("current_generation").cloned().unwrap_or(Value::Null),
        "link_active_generation": alignment.get("active_generation").cloned().unwrap_or(Value::Null),
        "link_loaded_generation": alignment.get("loaded_launchd_generation").cloned().unwrap_or(Value::Null),
        "link_generation_stale": alignment.get("loaded_environment_stale").cloned().unwrap_or(Value::Null),
        "link_owner": link.get("production_owner").cloned().unwrap_or(Value::Null),
    }))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn local_inventory_context(
    _paths: &RuntimePaths,
    config: &Config,
    _owner: &FleetLinkIdentity,
) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    let service = crate::linux_service_manager::doctor_status().unwrap_or_else(|_| json!({}));
    #[cfg(target_os = "windows")]
    let service = crate::windows_service_manager::doctor_status().unwrap_or_else(|_| json!({}));
    Ok(json!({
        "device_id": config.edge_device_id.clone(),
        "runtime_version": crate::runtime_meta::runtime_version(),
        "runtime_generation": service.get("generation").cloned().unwrap_or(Value::Null),
        "link_loaded": service.get("link_loaded").cloned().unwrap_or(Value::Null),
        "service_healthy": service.get("healthy").cloned().unwrap_or(Value::Null),
    }))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(crate) fn extension_fleet_snapshot(_paths: &RuntimePaths) -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({
        "ok": false,
        "code": "device_inventory_platform_unsupported",
    }))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn extension_fleet_snapshot(paths: &RuntimePaths) -> Result<Value, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let owner = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&owner.edge_origin)?;
    extension_fleet_snapshot_with_client(paths, &client)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn extension_fleet_snapshot_with_client(
    paths: &RuntimePaths,
    client: &Client,
) -> Result<Value, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let owner = resolve_fleet_link_identity(paths, &config)?;
    fleet_snapshot_with_identity(paths, &config, &owner, client)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn create_pairing(
    _paths: &RuntimePaths,
    _ttl_seconds: u64,
    _name: Option<&str>,
    _recover_device_id: Option<&str>,
    language: Locale,
) -> Result<ExitCode, String> {
    Err(language.text(
        "worker pair is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend",
        "worker pair 支持 macOS、Linux 和 Windows 已登记设备；当前平台没有受支持的设备凭据后端",
        "worker pair は macOS、Linux、Windows の登録済みデバイスで利用できます。このプラットフォームには対応するデバイス資格情報 backend がありません",
    ).to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pairing_created_text(
    language: Locale,
    pairing_address: &str,
    code: &str,
    expires_at: Option<&str>,
    ttl_seconds: u64,
) -> String {
    let docs_locale = match language {
        Locale::En => "en",
        Locale::ZhCn => "zh-CN",
        Locale::Ja => "ja",
    };
    let docs_url = format!(
        "https://github.com/whshang/herdr-mcp/blob/main/docs/i18n/{docs_locale}/existing-worker-connect.md"
    );
    // The verification code is never part of either copyable line.
    let connect_command = format!("herdr-mcp worker connect \"{pairing_address}\"");
    // Round up so a sub-minute TTL still reads as a usable window.
    let remaining_minutes = ttl_seconds.max(1).saturating_add(59) / 60;
    let expires_clock = expires_at
        .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
        .map(|value| format!("{:02}:{:02} UTC", value.hour(), value.minute()));
    let heading = match language {
        Locale::En => match expires_clock.as_deref() {
            Some(clock) => format!("Pairing ready · expires in {remaining_minutes} min ({clock})"),
            None => format!("Pairing ready · expires in {remaining_minutes} min"),
        },
        Locale::ZhCn => match expires_clock.as_deref() {
            Some(clock) => format!("配对就绪 · {remaining_minutes} 分钟内有效（{clock}）"),
            None => format!("配对就绪 · {remaining_minutes} 分钟内有效"),
        },
        Locale::Ja => match expires_clock.as_deref() {
            Some(clock) => format!("pairing 準備完了 · {remaining_minutes} 分で失効（{clock}）"),
            None => format!("pairing 準備完了 · {remaining_minutes} 分で失効"),
        },
    };
    let agent_prompt = match language {
        Locale::En => format!(
            "Follow {docs_url} and run: {connect_command} — then type the verification code I read out."
        ),
        Locale::ZhCn => {
            format!("按照 {docs_url} 执行：{connect_command}，然后输入我口述的验证码。")
        }
        Locale::Ja => format!(
            "{docs_url} に従って {connect_command} を実行し、私が読み上げる確認コードを入力してください。"
        ),
    };
    format!(
        "{heading}\n\n  {}: {}\n\n{}\n  {connect_command}\n\n{}\n  {agent_prompt}\n",
        language.text("Verification code", "验证码", "確認コード"),
        format_pairing_code(code),
        language.text(
            "Run on the new computer:",
            "在新电脑上运行：",
            "新しいコンピュータで実行:"
        ),
        language.text(
            "Or give its coding agent:",
            "或交给它的 Coding Agent：",
            "またはその Coding Agent に渡す:"
        ),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
struct CreatedPairing {
    edge_origin: String,
    pairing_id: String,
    code: String,
    expires_at_ms: u64,
    direct_only: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
impl fmt::Debug for CreatedPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedPairing")
            .field("edge_origin", &self.edge_origin)
            .field("pairing_id", &"[REDACTED]")
            .field("code", &"[REDACTED]")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
impl CreatedPairing {
    fn pairing_address(&self) -> String {
        format!("{}/pair#{}", self.edge_origin, self.pairing_id)
    }

    fn stdin_payload(&self) -> Vec<u8> {
        format!("{}\n{}\n", self.pairing_address(), self.code).into_bytes()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn request_pairing_creation(
    owner: &FleetLinkIdentity,
    client: &Client,
    ttl_seconds: u64,
    name: Option<&str>,
    recover_device_id: Option<&str>,
    direct_only: bool,
) -> Result<CreatedPairing, String> {
    if direct_only && !(60..=600).contains(&ttl_seconds) {
        return Err("direct-only pairing ttl_seconds must be between 60 and 600".to_owned());
    }
    let endpoint = endpoint(&owner.edge_origin, "/devices/pairings")?;
    let response = send_identity_post(
        client,
        owner,
        endpoint,
        &pairing_create_request_body(ttl_seconds, name, recover_device_id, direct_only),
    )
    .map_err(|error| format!("cannot create device pairing: {error}"))?;
    let payload = parse_device_json_response(response, "device pairing creation")?;
    if direct_only && payload.get("transport_policy").and_then(Value::as_str) != Some("direct_only")
    {
        return Err(
            "Edge Worker did not confirm transport_policy=direct_only (update Edge Worker before using --direct-only)"
                .to_owned(),
        );
    }
    let pairing_id = payload
        .get("pairing_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "device pairing creation returned no pairing id".to_owned())?;
    validate_pairing_id(pairing_id)?;
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| "device pairing creation returned no code".to_owned())?;
    validate_pairing_code(code)?;
    let expires_at_ms = payload
        .get("expires_at_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| "device pairing creation returned no expiry".to_owned())?;
    Ok(CreatedPairing {
        edge_origin: owner.edge_origin.clone(),
        pairing_id: pairing_id.to_owned(),
        code: code.to_owned(),
        expires_at_ms,
        direct_only,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn create_pairing(
    paths: &RuntimePaths,
    ttl_seconds: u64,
    name: Option<&str>,
    recover_device_id: Option<&str>,
    direct_only: bool,
    language: Locale,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let owner = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&owner.edge_origin)?;
    let pairing = request_pairing_creation(
        &owner,
        &client,
        ttl_seconds,
        name,
        recover_device_id,
        direct_only,
    )?;
    let pairing_address = pairing.pairing_address();
    let expires_at = format_pairing_expiry(pairing.expires_at_ms);
    if pairing.direct_only {
        println!(
            "Direct-only Ed25519 window (max 10 min, no relay/devsec_ fallback): herdr-mcp worker connect --direct-only \"{pairing_address}\""
        );
    }
    print!(
        "{}",
        pairing_created_text(
            language,
            &pairing_address,
            &pairing.code,
            expires_at.as_deref(),
            ttl_seconds,
        )
    );
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn validate_remote_binary_path(value: &str) -> Result<&str, String> {
    if value.is_empty() || value.len() > 4096 || value.trim() != value {
        return Err(
            "--remote-binary requires a non-empty absolute path without leading or trailing whitespace"
                .to_owned(),
        );
    }
    if value.chars().any(char::is_control) {
        return Err("--remote-binary must not contain control characters".to_owned());
    }
    if value.chars().any(|ch| {
        matches!(
            ch,
            ';' | '|'
                | '&'
                | '$'
                | '`'
                | '('
                | ')'
                | '<'
                | '>'
                | '\''
                | '"'
                | '*'
                | '?'
                | '{'
                | '}'
                | '!'
        )
    }) {
        return Err("--remote-binary must not contain shell metacharacters".to_owned());
    }
    let bytes = value.as_bytes();
    let is_unix_abs = bytes.first() == Some(&b'/');
    let is_windows_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !is_unix_abs && !is_windows_abs {
        return Err(
            "--remote-binary requires an absolute path (for example /path/to/herdr-mcp)".to_owned(),
        );
    }
    if value.ends_with('/') || value.ends_with('\\') {
        return Err("--remote-binary must name an executable file, not a directory".to_owned());
    }
    let remainder = if is_unix_abs {
        &value[1..]
    } else {
        &value[3..]
    };
    if remainder.is_empty() {
        return Err("--remote-binary must name an executable file, not a root path".to_owned());
    }
    for segment in remainder.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(
                "--remote-binary must be a normalized absolute path without empty, '.', or '..' segments"
                    .to_owned(),
            );
        }
    }
    Ok(value)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
const PAIRING_CANCEL_LOCKOUT_ATTEMPTS: usize = 5;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const HC_MACHINE_LIST_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const HC_REMOTE_PROBE_TIMEOUT_SECS: u64 = 15;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const HC_REMOTE_CONNECT_TIMEOUT_SECS: u64 = 120;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const HC_OUTPUT_MAX_BYTES: usize = 512 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const ENROLL_LOCK_FILE: &str = "worker-enroll.lock";

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct EnrollSerialLock(fs::File);

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl EnrollSerialLock {
    fn acquire(lock_path: &Path) -> Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot prepare worker enroll lock directory: {error}"))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .map_err(|error| format!("cannot open worker enroll lock: {error}"))?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(fs::TryLockError::WouldBlock) => Err(
                "another worker enroll is already in progress; enrollments must run serially (one active pairing per Worker)"
                    .to_owned(),
            ),
            Err(fs::TryLockError::Error(error)) => {
                Err(format!("cannot acquire worker enroll lock: {error}"))
            }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl Drop for EnrollSerialLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteMachineStatus {
    name: String,
    id: Option<String>,
    state: String,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct RemoteExecRequest {
    machine: String,
    argv: Vec<String>,
    stdin: Vec<u8>,
    timeout_secs: u64,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone)]
struct RemoteExecResponse {
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
trait RemoteEnrollChannel {
    fn list_machines(&self) -> Result<Vec<RemoteMachineStatus>, String>;
    fn exec_remote(&self, request: &RemoteExecRequest) -> Result<RemoteExecResponse, String>;
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
struct HcRemoteEnrollChannel {
    hc_binary: PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl HcRemoteEnrollChannel {
    fn discover() -> Result<Self, String> {
        let hc_binary = crate::herdr_core::find_hc_binary().ok_or_else(|| {
            "hc CLI not found on PATH or standard install locations; worker enroll --on requires hc"
                .to_owned()
        })?;
        Ok(Self { hc_binary })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl RemoteEnrollChannel for HcRemoteEnrollChannel {
    fn list_machines(&self) -> Result<Vec<RemoteMachineStatus>, String> {
        let mut cmd = std::process::Command::new(&self.hc_binary);
        cmd.args(["machine", "ls", "--json"]);
        let output = crate::child_process::run_bounded_output(
            &mut cmd,
            HC_MACHINE_LIST_TIMEOUT,
            HC_OUTPUT_MAX_BYTES,
        )
        .map_err(|error| format!("cannot run `hc machine ls --json`: {error}"))?
        .ok_or_else(|| "timed out running `hc machine ls --json`".to_owned())?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!(
                    "`hc machine ls --json` exited with status {}",
                    output.status
                )
            } else {
                format!("`hc machine ls --json` failed: {detail}")
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_hc_machine_list(&stdout)
    }

    fn exec_remote(&self, request: &RemoteExecRequest) -> Result<RemoteExecResponse, String> {
        let mut cmd = std::process::Command::new(&self.hc_binary);
        cmd.arg("exec").arg("--on").arg(&request.machine);
        if !request.stdin.is_empty() {
            cmd.arg("--stdin");
        }
        cmd.arg("--timeout")
            .arg(request.timeout_secs.to_string())
            .arg("--")
            .args(&request.argv);
        let outer_timeout = Duration::from_secs(request.timeout_secs.saturating_add(15));
        let output = if request.stdin.is_empty() {
            crate::child_process::run_bounded_output(&mut cmd, outer_timeout, HC_OUTPUT_MAX_BYTES)
        } else {
            crate::child_process::run_bounded_output_with_stdin(
                &mut cmd,
                &request.stdin,
                outer_timeout,
                HC_OUTPUT_MAX_BYTES,
            )
        }
        .map_err(|error| format!("cannot execute `hc exec --on {}`: {error}", request.machine))?;
        let Some(output) = output else {
            return Ok(RemoteExecResponse {
                exit_code: None,
                timed_out: true,
                stdout: String::new(),
                stderr: format!(
                    "remote command on '{}' timed out after {}s",
                    request.machine, request.timeout_secs
                ),
            });
        };
        Ok(RemoteExecResponse {
            exit_code: output.status.code(),
            timed_out: false,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_hc_machine_list(stdout: &str) -> Result<Vec<RemoteMachineStatus>, String> {
    let payload: Value = serde_json::from_str(stdout)
        .map_err(|error| format!("invalid JSON from `hc machine ls --json`: {error}"))?;
    let entries = payload
        .get("machines")
        .and_then(Value::as_array)
        .ok_or_else(|| "`hc machine ls --json` response missing machines array".to_owned())?;
    let mut machines = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_owned();
        machines.push(RemoteMachineStatus {
            name: name.to_owned(),
            id,
            state,
        });
    }
    Ok(machines)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn resolve_online_hc_machine(
    machines: &[RemoteMachineStatus],
    requested: &str,
) -> Result<RemoteMachineStatus, String> {
    let by_name: Vec<&RemoteMachineStatus> = machines
        .iter()
        .filter(|entry| entry.name == requested)
        .collect();
    let resolved = if by_name.len() == 1 {
        by_name[0]
    } else if by_name.len() > 1 {
        return Err(format!(
            "hc machine '{requested}' matched multiple entries; refusing ambiguous target"
        ));
    } else {
        let by_id: Vec<&RemoteMachineStatus> = machines
            .iter()
            .filter(|entry| entry.id.as_deref() == Some(requested))
            .collect();
        match by_id.as_slice() {
            [only] => *only,
            [] => {
                return Err(format!(
                    "hc machine '{requested}' was not found (run `hc machine ls` to inspect available machines)"
                ));
            }
            _ => {
                return Err(format!(
                    "hc machine id '{requested}' matched multiple entries; refusing ambiguous target"
                ));
            }
        }
    };
    if resolved.state != "connected" {
        return Err(format!(
            "hc machine '{}' is offline or unavailable (state={}); refusing to create a pairing",
            resolved.name, resolved.state
        ));
    }
    Ok(resolved.clone())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn redact_prefixed_tokens(input: &str, prefix: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        out.push_str(replacement);
        let after = &rest[pos + prefix.len()..];
        let token_len = after
            .bytes()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'#')
            })
            .count();
        rest = &after[token_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn redact_pairing_secrets(text: &str, pairing: &CreatedPairing) -> String {
    let address = pairing.pairing_address();
    let formatted_code = format_pairing_code(&pairing.code);
    let mut redacted = text.replace(&address, "[REDACTED_PAIRING_ADDRESS]");
    redacted = redacted.replace(&pairing.pairing_id, "[REDACTED_PAIRING_ID]");
    redacted = redacted.replace(&pairing.code, "[REDACTED_PAIRING_CODE]");
    redacted = redacted.replace(&formatted_code, "[REDACTED_PAIRING_CODE]");
    redacted = redact_prefixed_tokens(&redacted, "/pair#", "/pair#[REDACTED_PAIRING_ID]");
    redacted = redact_prefixed_tokens(&redacted, "pair_", "[REDACTED_PAIRING_ID]");
    crate::device_auth::redact_device_secrets(&redacted)
}

/// Invalidates the exact pending pairing on Edge without requiring any Edge
/// protocol changes by exhausting `MAX_PAIRING_ATTEMPTS` (5) with a guaranteed
/// wrong 6-digit code. Safe and idempotent if the pairing was already consumed
/// or replaced (Edge returns 401 `pairing_rejected` in every case).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn cancel_pairing_session(client: &Client, pairing: &CreatedPairing) -> Result<(), String> {
    let endpoint = endpoint(&pairing.edge_origin, "/devices/pairings/consume")?;
    let wrong_code = if pairing.code == "000000" {
        "999999"
    } else {
        "000000"
    };
    let body = json!({
        "pairing_id": pairing.pairing_id,
        "code": wrong_code,
    });
    for _ in 0..PAIRING_CANCEL_LOCKOUT_ATTEMPTS {
        let response = client
            .post(endpoint.clone())
            .json(&body)
            .send()
            .map_err(|error| {
                redact_pairing_secrets(&format!("cannot cancel device pairing: {error}"), pairing)
            })?;
        let status = response.status();
        let bytes = read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES)
            .map_err(|error| {
                redact_pairing_secrets(
                    &format!("cannot read pairing cancellation response: {error}"),
                    pairing,
                )
            })?;
        if status.is_success() {
            return Err("Worker unexpectedly accepted a pairing cancellation probe".to_owned());
        }
        let code = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned));
        if status == reqwest::StatusCode::UNAUTHORIZED
            && code.as_deref() == Some("pairing_rejected")
        {
            continue;
        }
        return Err(redact_pairing_secrets(
            &format!(
                "unexpected response while cancelling device pairing (HTTP {} code={})",
                status.as_u16(),
                code.as_deref().unwrap_or("unknown")
            ),
            pairing,
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedRemoteBinary {
    argv0: String,
    show_path_in_errors: bool,
    cached_version: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_remote_home(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.contains(['\r', '\n']) {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let is_unix_abs = bytes.first() == Some(&b'/');
    let is_windows_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !is_unix_abs && !is_windows_abs {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Canonical install locations matching `user_cli::user_cli_path` and
/// `RuntimePaths` (`runtime/current/herdr-mcp`), falling back to `PATH`.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn default_remote_binary_candidates(remote_home: Option<&str>) -> Vec<String> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(home) = remote_home {
        let bytes = home.as_bytes();
        let is_unix_abs = bytes.first() == Some(&b'/');
        let is_windows_abs = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        if is_unix_abs {
            let base = home.trim_end_matches('/');
            for rel in [
                ".local/bin/herdr-mcp",
                ".config/herdr-mcp/runtime/current/herdr-mcp",
            ] {
                let candidate = format!("{base}/{rel}");
                if validate_remote_binary_path(&candidate).is_ok() {
                    candidates.push(candidate);
                }
            }
        } else if is_windows_abs {
            let base = home.trim_end_matches(['\\', '/']);
            for rel in [
                r".config\herdr-mcp\runtime\current\herdr-mcp.exe",
                r".local\bin\herdr-mcp.cmd",
            ] {
                let candidate = format!(r"{base}\{rel}");
                if validate_remote_binary_path(&candidate).is_ok() {
                    candidates.push(candidate);
                }
            }
        }
    }
    candidates.push("herdr-mcp".to_owned());
    candidates
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn remote_exec_error_detail(response: &RemoteExecResponse) -> &str {
    if !response.stderr.trim().is_empty() {
        response.stderr.trim()
    } else if !response.stdout.trim().is_empty() {
        response.stdout.trim()
    } else {
        "no diagnostic output"
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn is_missing_remote_binary_response(response: &RemoteExecResponse) -> bool {
    let combined = format!("{}\n{}", response.stderr, response.stdout).to_ascii_lowercase();
    if combined.contains("permission denied")
        || combined.contains("os error 13")
        || combined.contains("eacces")
        || combined.contains("exec format error")
        || combined.contains("os error 8")
        || combined.contains("enoexec")
        || combined.contains("is a directory")
        || combined.contains("os error 21")
    {
        return false;
    }
    response.exit_code == Some(127)
        || combined.contains("no such file or directory")
        || combined.contains("os error 2")
        || combined.contains("enoent")
        || combined.contains("cannot find the file")
        || combined.contains("cannot find the path")
        || combined.contains("not found")
        || combined.contains("spawn_failed")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn resolve_default_remote_binary(
    channel: &dyn RemoteEnrollChannel,
    machine: &str,
) -> Result<ResolvedRemoteBinary, String> {
    let home_request = RemoteExecRequest {
        machine: machine.to_owned(),
        argv: vec!["printenv".to_owned(), "HOME".to_owned()],
        stdin: Vec::new(),
        timeout_secs: HC_REMOTE_PROBE_TIMEOUT_SECS,
    };
    let home_response = channel.exec_remote(&home_request).map_err(|error| {
        format!("cannot resolve remote HOME on '{machine}': {error} (no pairing was created)")
    })?;
    if home_response.timed_out {
        return Err(format!(
            "timed out resolving remote HOME on '{machine}' after {HC_REMOTE_PROBE_TIMEOUT_SECS}s (no pairing was created)"
        ));
    }
    let remote_home = if home_response.exit_code == Some(0) {
        parse_remote_home(&home_response.stdout)
    } else {
        None
    };

    let candidates = default_remote_binary_candidates(remote_home.as_deref());
    let mut first_exec_error: Option<(String, String)> = None;
    for candidate in &candidates {
        let request = RemoteExecRequest {
            machine: machine.to_owned(),
            argv: build_remote_version_probe_argv(candidate),
            stdin: Vec::new(),
            timeout_secs: HC_REMOTE_PROBE_TIMEOUT_SECS,
        };
        let response = channel.exec_remote(&request).map_err(|error| {
            format!(
                "cannot probe remote '{candidate}' on '{machine}': {error} (no pairing was created)"
            )
        })?;
        if response.timed_out {
            return Err(format!(
                "timed out probing remote '{candidate}' on '{machine}' after {HC_REMOTE_PROBE_TIMEOUT_SECS}s (no pairing was created)"
            ));
        }
        if response.exit_code == Some(0) {
            return Ok(ResolvedRemoteBinary {
                argv0: candidate.clone(),
                show_path_in_errors: candidate != "herdr-mcp",
                cached_version: parse_remote_version(&response.stdout),
            });
        }
        if !is_missing_remote_binary_response(&response) && first_exec_error.is_none() {
            let detail = remote_exec_error_detail(&response);
            let code = response
                .exit_code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "signal".to_owned());
            first_exec_error = Some((
                candidate.clone(),
                format!("exited with code {code}: {detail}"),
            ));
        }
    }

    if let Some((candidate, detail)) = first_exec_error {
        return Err(format!(
            "cannot execute remote '{candidate}' on '{machine}' ({detail}) (no pairing was created)"
        ));
    }

    let checked = candidates
        .iter()
        .map(|candidate| {
            if candidate == "herdr-mcp" {
                "PATH (`herdr-mcp`)".to_owned()
            } else {
                candidate.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "herdr-mcp not installed on '{machine}' (checked {checked}; install herdr-mcp on '{machine}' or pass --remote-binary <ABS_PATH>) (no pairing was created)"
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn build_remote_capability_probe_argv(remote_binary: &str) -> Vec<String> {
    vec![
        remote_binary.to_owned(),
        "--lang".to_owned(),
        "en".to_owned(),
        "worker".to_owned(),
        "--help".to_owned(),
    ]
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn build_remote_version_probe_argv(remote_binary: &str) -> Vec<String> {
    vec![remote_binary.to_owned(), "--version".to_owned()]
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn remote_help_supports_pairing_stdin(stdout: &str) -> bool {
    stdout.contains("--pairing-stdin")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_remote_version(stdout: &str) -> Option<String> {
    let first_line = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let after_prefix = first_line.strip_prefix("herdr-mcp ")?;
    let token = after_prefix.split_whitespace().next()?;
    if token.is_empty() || token.len() > 64 || token.chars().any(char::is_control) {
        return None;
    }
    Some(token.to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn format_unsupported_remote_error(
    machine: &str,
    remote_binary: Option<&str>,
    version: &str,
) -> String {
    match remote_binary {
        Some(binary) => format!(
            "remote binary '{binary}' on '{machine}' (version {version}) does not support `worker connect --pairing-stdin`; update it on '{machine}' with `herdr-mcp update apply` (no pairing was created)"
        ),
        None => format!(
            "remote herdr-mcp on '{machine}' (version {version}) does not support `worker connect --pairing-stdin`; update it on '{machine}' with `herdr-mcp update apply` (no pairing was created)"
        ),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn probe_remote_version(
    channel: &dyn RemoteEnrollChannel,
    machine: &str,
    remote_binary: &str,
) -> Option<String> {
    let request = RemoteExecRequest {
        machine: machine.to_owned(),
        argv: build_remote_version_probe_argv(remote_binary),
        stdin: Vec::new(),
        timeout_secs: HC_REMOTE_PROBE_TIMEOUT_SECS,
    };
    let response = channel.exec_remote(&request).ok()?;
    if response.timed_out || response.exit_code != Some(0) {
        return None;
    }
    parse_remote_version(&response.stdout)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn probe_remote_connect_capability(
    channel: &dyn RemoteEnrollChannel,
    machine: &str,
    resolved: &ResolvedRemoteBinary,
    direct_only: bool,
) -> Result<(), String> {
    let binary_label = resolved.argv0.as_str();
    let binary_for_error = resolved
        .show_path_in_errors
        .then_some(resolved.argv0.as_str());
    let request = RemoteExecRequest {
        machine: machine.to_owned(),
        argv: build_remote_capability_probe_argv(binary_label),
        stdin: Vec::new(),
        timeout_secs: HC_REMOTE_PROBE_TIMEOUT_SECS,
    };
    let response = channel.exec_remote(&request).map_err(|error| {
        format!(
            "cannot probe remote '{binary_label}' capability on '{machine}': {error} (no pairing was created)"
        )
    })?;
    if response.timed_out {
        return Err(format!(
            "timed out probing remote '{binary_label}' capability on '{machine}' after {HC_REMOTE_PROBE_TIMEOUT_SECS}s (no pairing was created)"
        ));
    }
    if response.exit_code == Some(0) {
        let supports_stdin = remote_help_supports_pairing_stdin(&response.stdout);
        let supports_direct = !direct_only || response.stdout.contains("--direct-only");
        if supports_stdin && supports_direct {
            return Ok(());
        }
        let version = resolved
            .cached_version
            .clone()
            .or_else(|| probe_remote_version(channel, machine, binary_label))
            .unwrap_or_else(|| "unknown".to_owned());
        if !supports_direct {
            return Err(format!(
                "remote binary '{binary_label}' on '{machine}' (version {version}) does not support `worker connect --direct-only`; update it on '{machine}' with `herdr-mcp update apply` (no pairing was created)"
            ));
        }
        return Err(format_unsupported_remote_error(
            machine,
            binary_for_error,
            &version,
        ));
    }
    if let Some(version) = resolved
        .cached_version
        .clone()
        .or_else(|| probe_remote_version(channel, machine, binary_label))
    {
        return Err(format_unsupported_remote_error(
            machine,
            binary_for_error,
            &version,
        ));
    }
    let detail = remote_exec_error_detail(&response);
    Err(format!(
        "remote capability probe for '{binary_label}' on '{machine}' exited with code {}: {detail} (no pairing was created)",
        response
            .exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_owned())
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn build_remote_connect_argv(
    remote_binary: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    isolated_config_dir: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        remote_binary.to_owned(),
        "worker".to_owned(),
        "connect".to_owned(),
        "--pairing-stdin".to_owned(),
    ];
    if let Some(name) = name {
        argv.push("--name".to_owned());
        argv.push(name.to_owned());
    }
    if pairing_via_relay {
        argv.push("--pairing-via-relay".to_owned());
    }
    if direct_only {
        argv.push("--direct-only".to_owned());
    }
    if let Some(dir) = isolated_config_dir {
        argv.push("--isolated-config-dir".to_owned());
        argv.push(dir.display().to_string());
    }
    argv
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_remote_connect_json(stdout: &str) -> Result<Value, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("remote worker connect produced empty stdout".to_owned());
    }
    let payload: Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("remote worker connect returned invalid JSON: {error}"))?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true)
        || payload.get("action").and_then(Value::as_str) != Some("worker_connect")
    {
        return Err("remote worker connect did not return an ok worker_connect result".to_owned());
    }
    Ok(payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn enroll_worker_on_machine_with<ResolveOwner, MakeClient>(
    paths: &RuntimePaths,
    machine: &str,
    ttl_seconds: u64,
    name: Option<&str>,
    recover_device_id: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    isolated_config_dir: Option<&Path>,
    remote_binary: Option<&Path>,
    resolve_owner: ResolveOwner,
    make_client: MakeClient,
    channel: &dyn RemoteEnrollChannel,
) -> Result<Value, String>
where
    ResolveOwner: FnOnce(&RuntimePaths) -> Result<FleetLinkIdentity, String>,
    MakeClient: FnOnce(&str) -> Result<Client, String>,
{
    if direct_only && pairing_via_relay {
        return Err(
            "worker enroll --direct-only cannot be combined with --pairing-via-relay".to_owned(),
        );
    }
    let machine = machine.trim();
    if machine.is_empty()
        || machine.len() > 128
        || machine.starts_with('-')
        || machine.contains('/')
        || machine.contains(':')
        || machine
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("invalid target hc machine name".to_owned());
    }
    let remote_binary = remote_binary
        .map(|path| {
            path.to_str()
                .ok_or_else(|| "--remote-binary must be valid UTF-8".to_owned())
                .and_then(validate_remote_binary_path)
        })
        .transpose()?;

    // Check owner enrollment + serial lock + target machine health + remote binary + capability BEFORE creating any pairing.
    let owner = resolve_owner(paths)?;
    let client = make_client(&owner.edge_origin)?;
    let _serial_lock = EnrollSerialLock::acquire(&paths.config_dir.join(ENROLL_LOCK_FILE))?;
    let machines = channel.list_machines()?;
    let target = resolve_online_hc_machine(&machines, machine)?;
    let resolved_binary = match remote_binary {
        Some(explicit) => ResolvedRemoteBinary {
            argv0: explicit.to_owned(),
            show_path_in_errors: true,
            cached_version: None,
        },
        None => resolve_default_remote_binary(channel, &target.name)?,
    };
    probe_remote_connect_capability(channel, &target.name, &resolved_binary, direct_only)?;

    let pairing = request_pairing_creation(
        &owner,
        &client,
        ttl_seconds,
        name,
        recover_device_id,
        direct_only,
    )?;
    let argv = build_remote_connect_argv(
        &resolved_binary.argv0,
        name,
        pairing_via_relay,
        direct_only,
        isolated_config_dir,
    );
    let mut request = RemoteExecRequest {
        machine: target.name.clone(),
        argv,
        stdin: pairing.stdin_payload(),
        timeout_secs: HC_REMOTE_CONNECT_TIMEOUT_SECS,
    };

    let exec_result = channel.exec_remote(&request);
    request.stdin.fill(0);

    let failure_reason: Option<String> = match &exec_result {
        Err(error) => Some(redact_pairing_secrets(error, &pairing)),
        Ok(response) if response.timed_out => Some(redact_pairing_secrets(
            if response.stderr.trim().is_empty() {
                "remote worker connect timed out"
            } else {
                response.stderr.trim()
            },
            &pairing,
        )),
        Ok(response) if response.exit_code != Some(0) => {
            let detail = if !response.stderr.trim().is_empty() {
                response.stderr.trim()
            } else if !response.stdout.trim().is_empty() {
                response.stdout.trim()
            } else {
                "no diagnostic output"
            };
            Some(redact_pairing_secrets(
                &format!(
                    "remote worker connect on '{}' exited with code {}: {}",
                    target.name,
                    response
                        .exit_code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "signal".to_owned()),
                    detail
                ),
                &pairing,
            ))
        }
        Ok(response) => match parse_remote_connect_json(&response.stdout) {
            Ok(connect_json) => {
                let pairing_consumed = connect_json
                    .get("pairing_consumed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reused_existing = connect_json
                    .get("reused_existing_enrollment")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut pairing_cancelled = false;
                if !pairing_consumed || reused_existing {
                    cancel_pairing_session(&client, &pairing)?;
                    pairing_cancelled = true;
                }
                let device_id = required_string(&connect_json, "device_id")?;
                let workstation_id = connect_json
                    .get("workstation_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&device_id)
                    .to_owned();
                let mode = connect_json
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or(if isolated_config_dir.is_some() {
                        "isolated"
                    } else {
                        "standard"
                    })
                    .to_owned();
                let mut summary = json!({
                    "ok": true,
                    "action": "worker_enroll",
                    "machine": target.name,
                    "edge_origin": pairing.edge_origin,
                    "device_id": device_id,
                    "workstation_id": workstation_id,
                    "mode": mode,
                    "pairing_consumed": pairing_consumed,
                    "reused_existing_enrollment": reused_existing,
                    "recovered_existing": connect_json
                        .get("recovered_existing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    "secret_printed": false,
                });
                if let Some(object) = summary.as_object_mut() {
                    if let Some(dir) = connect_json
                        .get("isolated_config_dir")
                        .and_then(Value::as_str)
                    {
                        object.insert(
                            "isolated_config_dir".to_owned(),
                            Value::String(dir.to_owned()),
                        );
                    }
                    if let Some(transport) = connect_json
                        .get("pairing_transport")
                        .and_then(Value::as_str)
                    {
                        object.insert(
                            "pairing_transport".to_owned(),
                            Value::String(transport.to_owned()),
                        );
                    }
                    if let Some(relay_id) =
                        connect_json.get("pairing_relay_id").and_then(Value::as_str)
                    {
                        object.insert(
                            "pairing_relay_id".to_owned(),
                            Value::String(relay_id.to_owned()),
                        );
                    }
                    for flag_key in ["service_ready", "link_ready", "link_reconciled"] {
                        if let Some(flag) = connect_json.get(flag_key).and_then(Value::as_bool) {
                            object.insert(flag_key.to_owned(), Value::Bool(flag));
                        }
                    }
                    if pairing_cancelled {
                        object.insert("pairing_cancelled".to_owned(), Value::Bool(true));
                    }
                }
                return Ok(summary);
            }
            Err(parse_error) => Some(redact_pairing_secrets(&parse_error, &pairing)),
        },
    };

    let reason = failure_reason.unwrap_or_else(|| "remote worker connect failed".to_owned());
    let cancel_note = match cancel_pairing_session(&client, &pairing) {
        Ok(()) => "pairing_cancelled=true".to_owned(),
        Err(cancel_error) => format!(
            "pairing_cancelled=false ({})",
            redact_pairing_secrets(&cancel_error, &pairing)
        ),
    };
    Err(redact_pairing_secrets(
        &format!(
            "worker enroll on '{}' failed: {reason} ({cancel_note})",
            target.name
        ),
        &pairing,
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
#[allow(clippy::too_many_arguments)]
fn enroll_worker_on_machine(
    _paths: &RuntimePaths,
    _machine: &str,
    _ttl_seconds: u64,
    _name: Option<&str>,
    _recover_device_id: Option<&str>,
    _pairing_via_relay: bool,
    _direct_only: bool,
    _isolated_config_dir: Option<&Path>,
    _remote_binary: Option<&Path>,
    language: Locale,
) -> Result<ExitCode, String> {
    Err(language
        .text(
            "worker enroll is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend",
            "worker enroll 支持 macOS、Linux 和 Windows 已登记设备；当前平台没有受支持的设备凭据后端",
            "worker enroll は macOS、Linux、Windows の登録済みデバイスで利用できます。このプラットフォームには対応するデバイス資格情報 backend がありません",
        )
        .to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn enroll_worker_on_machine(
    paths: &RuntimePaths,
    machine: &str,
    ttl_seconds: u64,
    name: Option<&str>,
    recover_device_id: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    isolated_config_dir: Option<&Path>,
    remote_binary: Option<&Path>,
    _language: Locale,
) -> Result<ExitCode, String> {
    let channel = HcRemoteEnrollChannel::discover()?;
    let output = enroll_worker_on_machine_with(
        paths,
        machine,
        ttl_seconds,
        name,
        recover_device_id,
        pairing_via_relay,
        direct_only,
        isolated_config_dir,
        remote_binary,
        |paths| {
            let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
            resolve_fleet_link_identity(paths, &config)
        },
        client_for_origin,
        &channel,
    )?;
    print_json(&output)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
#[allow(clippy::too_many_arguments)]
fn run_connect_command(
    _paths: &RuntimePaths,
    _pairing_address: Option<&str>,
    _pairing_stdin: bool,
    _name: Option<&str>,
    _pairing_via_relay: bool,
    _direct_only: bool,
    _isolated_config_dir: Option<&Path>,
    language: Locale,
) -> Result<ExitCode, String> {
    Err(language
        .text(
            "worker connect is unsupported on this platform",
            "当前平台不支持 worker connect",
            "このプラットフォームでは worker connect を利用できません",
        )
        .to_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn run_self_claim(_paths: &RuntimePaths, _json_output: bool) -> Result<ExitCode, String> {
    Err("worker self-claim is unsupported on this platform".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn run_self_claim(paths: &RuntimePaths, json_output: bool) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "worker self-claim requires an enrolled edge.device_id".to_owned())
        .and_then(crate::config::normalize_device_id)?;
    let edge_origin = config
        .edge_public_origin
        .as_deref()
        .ok_or_else(|| "worker self-claim requires edge.public_origin".to_owned())
        .and_then(normalize_edge_origin)?;
    let account = current_account()?;
    let service = crate::device_auth::device_credential_service(&device_id);
    let auth = crate::device_auth::DeviceCredentialStore::load_default(&service, &account)?;
    let bearer = auth.bearer_secret().ok_or_else(|| {
        "device has no bearer secret; already enrolled in pure Ed25519 mode".to_owned()
    })?;
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| format!("cannot build self-claim HTTP client: {error}"))?;
    let (outcome, _) = crate::device_auth::self_claim_public_key_blocking(
        &client,
        &edge_origin,
        &device_id,
        bearer,
        &paths.config_dir,
        &account,
        false,
    )?;
    match outcome {
        crate::device_auth::SelfClaimOutcome::Claimed {
            device_id,
            fingerprint,
            bound_at_ms,
            already_bound,
            idempotent_replay,
        } => {
            if json_output {
                print_json(&json!({
                    "ok": true,
                    "action": "worker_self_claim",
                    "status": "claimed",
                    "device_id": device_id,
                    "auth_mode": "bearer+ed25519",
                    "public_key_fingerprint": fingerprint,
                    "public_key_bound_at_ms": bound_at_ms,
                    "already_bound": already_bound,
                    "idempotent_replay": idempotent_replay,
                }))?;
            } else {
                println!(
                    "Self-claim succeeded for {device_id}: mode=bearer+ed25519 fingerprint={fingerprint}"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        crate::device_auth::SelfClaimOutcome::UnsupportedDowngradeToBearer { status, code } => {
            if json_output {
                print_json(&json!({
                    "ok": true,
                    "action": "worker_self_claim",
                    "status": "downgraded_to_bearer",
                    "device_id": device_id,
                    "auth_mode": "bearer",
                    "http_status": status.as_u16(),
                    "code": code,
                }))?;
            } else {
                println!(
                    "Edge does not support Ed25519 self-claim (HTTP {} code={}); continuing with bearer authentication",
                    status.as_u16(),
                    code.as_deref().unwrap_or("none")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        crate::device_auth::SelfClaimOutcome::HijackConflict {
            existing_key_fingerprint,
            attempted_key_fingerprint,
            alert_id,
        } => Err(format!(
            "self-claim rejected (409 public_key_already_bound): device {device_id} already has a different public key bound (existing_fingerprint={} attempted_fingerprint={} alert_id={}); refusing to overwrite local key and keeping bearer authentication intact",
            existing_key_fingerprint.as_deref().unwrap_or("unknown"),
            attempted_key_fingerprint.as_deref().unwrap_or("unknown"),
            alert_id.as_deref().unwrap_or("none"),
        )),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn run_connect_command(
    paths: &RuntimePaths,
    pairing_address: Option<&str>,
    pairing_stdin: bool,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    isolated_config_dir: Option<&Path>,
    language: Locale,
) -> Result<ExitCode, String> {
    if direct_only && pairing_via_relay {
        return Err(
            "direct-only pairing cannot be combined with --pairing-via-relay or HERDR_MCP_PAIRING_VIA_RELAY=1"
                .to_owned(),
        );
    }
    if pairing_stdin {
        let stdin = io::stdin();
        let mut reader = io::BufReader::new(stdin.lock());
        let address = read_pairing_address_from(&mut reader)?;
        if let Some(isolated_dir) = isolated_config_dir {
            connect_isolated_worker_with_code_reader(
                paths,
                isolated_dir,
                &address,
                name,
                pairing_via_relay,
                direct_only,
                || read_pairing_code_from(&mut reader),
            )
        } else {
            connect_existing_worker(
                paths,
                &address,
                name,
                pairing_via_relay,
                direct_only,
                || read_pairing_code_from(&mut reader),
            )
        }
    } else {
        let address = pairing_address
            .ok_or_else(|| "worker connect requires a pairing address".to_owned())?;
        if let Some(isolated_dir) = isolated_config_dir {
            connect_isolated_worker_with_code_reader(
                paths,
                isolated_dir,
                address,
                name,
                pairing_via_relay,
                direct_only,
                || read_pairing_code_tty(language),
            )
        } else {
            connect_existing_worker(paths, address, name, pairing_via_relay, direct_only, || {
                read_pairing_code_tty(language)
            })
        }
    }
}

#[cfg(target_os = "windows")]
fn connect_existing_worker<R>(
    paths: &RuntimePaths,
    pairing_address: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    read_code: R,
) -> Result<ExitCode, String>
where
    R: FnOnce() -> Result<String, String>,
{
    let (edge_origin, pairing_id) = parse_pairing_address(pairing_address)?;
    let _ = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let _ = preflight_local_connect(paths, &edge_origin, &ConnectMode::Standard)?;
    let code = read_code()?;
    connect_macos_inner(
        paths,
        &edge_origin,
        &pairing_id,
        &code,
        name,
        crate::device_auth::DeviceCredentialStore::store_default,
        Config::load_for_instance,
        write_config_atomic,
        revoke_self,
        crate::device_auth::DeviceCredentialStore::delete_default,
        activate_connected_runtime_after_pairing,
        |_paths| crate::windows_service_manager::reconcile_link(),
        move |origin, id, code, name| {
            consume_pairing_with_direct_only(origin, id, code, name, pairing_via_relay, direct_only)
        },
        false,
    )
}

#[cfg(target_os = "linux")]
fn connect_existing_worker<R>(
    paths: &RuntimePaths,
    pairing_address: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    read_code: R,
) -> Result<ExitCode, String>
where
    R: FnOnce() -> Result<String, String>,
{
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    connect_existing_worker_flow(
        paths,
        pairing_address,
        name,
        &config,
        || extension_fleet_snapshot(paths),
        read_code,
        move |paths, edge_origin, pairing_id, code, name| {
            connect_macos_inner(
                paths,
                edge_origin,
                pairing_id,
                code,
                name,
                crate::device_auth::DeviceCredentialStore::store_default,
                Config::load_for_instance,
                write_config_atomic,
                revoke_self,
                crate::device_auth::DeviceCredentialStore::delete_default,
                activate_connected_runtime_after_pairing,
                |_paths| crate::linux_service_manager::reconcile_link(),
                move |origin, id, code, name| {
                    consume_pairing_with_direct_only(
                        origin,
                        id,
                        code,
                        name,
                        pairing_via_relay,
                        direct_only,
                    )
                },
                false,
            )
        },
    )
}

#[cfg(target_os = "macos")]
fn connect_existing_worker<R>(
    paths: &RuntimePaths,
    pairing_address: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    read_code: R,
) -> Result<ExitCode, String>
where
    R: FnOnce() -> Result<String, String>,
{
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    connect_existing_worker_flow(
        paths,
        pairing_address,
        name,
        &config,
        || extension_fleet_snapshot(paths),
        read_code,
        move |paths, edge_origin, pairing_id, code, name| {
            connect_macos_inner(
                paths,
                edge_origin,
                pairing_id,
                code,
                name,
                crate::device_auth::DeviceCredentialStore::store_default,
                Config::load_for_instance,
                write_config_atomic,
                revoke_self,
                crate::device_auth::DeviceCredentialStore::delete_default,
                activate_connected_runtime_after_pairing,
                crate::link::reconcile_after_service_generation_change,
                move |origin, id, code, name| {
                    consume_pairing_with_direct_only(
                        origin,
                        id,
                        code,
                        name,
                        pairing_via_relay,
                        direct_only,
                    )
                },
                false,
            )
        },
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConnectMode {
    Standard,
    Isolated { config_dir: PathBuf },
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn production_config_dirs() -> Result<Vec<PathBuf>, String> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "cannot determine user home directory".to_owned())?;
    let mut dirs = vec![
        home.join(".config")
            .join(crate::instance::DEFAULT_CONFIG_LEAF),
    ];
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        let xdg_prod = PathBuf::from(xdg).join(crate::instance::DEFAULT_CONFIG_LEAF);
        if !dirs.contains(&xdg_prod) {
            dirs.push(xdg_prod);
        }
    }
    Ok(dirs)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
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

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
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

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn validate_isolated_config_dir(
    dir: &Path,
    prod_config_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    let raw = dir.as_os_str();
    if raw.is_empty() || dir.to_string_lossy().chars().any(char::is_control) {
        return Err("isolated config dir must be a non-empty valid path".to_owned());
    }
    // Strip trailing separators and trailing `/.` so `symlink_metadata` inspects
    // the leaf itself instead of following a directory symlink via trailing `/`.
    let trimmed: PathBuf = dir.components().collect();
    if trimmed.as_os_str().is_empty() {
        return Err("isolated config dir must be a non-empty valid path".to_owned());
    }
    let meta = fs::symlink_metadata(&trimmed).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            format!(
                "isolated config dir {} does not exist; create it first with mode 0700",
                trimmed.display()
            )
        } else {
            format!(
                "cannot inspect isolated config dir {}: {error}",
                trimmed.display()
            )
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "isolated config dir {} must not be a symlink",
            trimmed.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "isolated config dir {} must be an existing directory",
            trimmed.display()
        ));
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "isolated config dir {} must have mode 0700 (found {:04o})",
                trimmed.display(),
                mode
            ));
        }
    }

    let canon = fs::canonicalize(&trimmed).map_err(|error| {
        format!(
            "cannot canonicalize isolated config dir {}: {error}",
            trimmed.display()
        )
    })?;
    let canon_meta = fs::symlink_metadata(&canon).map_err(|error| {
        format!(
            "cannot re-inspect isolated config dir {}: {error}",
            canon.display()
        )
    })?;
    if canon_meta.file_type().is_symlink() || !canon_meta.is_dir() {
        return Err(format!(
            "isolated config dir {} must be a real non-symlink directory",
            canon.display()
        ));
    }
    #[cfg(unix)]
    {
        let mode = canon_meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "isolated config dir {} must have mode 0700 (found {:04o})",
                canon.display(),
                mode
            ));
        }
    }

    for prod_dir in prod_config_dirs {
        let lexical_prod = normalize_lexical(prod_dir);
        if canon == lexical_prod || canon.starts_with(&lexical_prod) {
            return Err(format!(
                "refusing isolated config dir {}: must not equal or be inside production config dir {}",
                canon.display(),
                prod_dir.display()
            ));
        }
        if let Some(canon_prod) = canonicalize_or_existing_ancestor(prod_dir)
            && (canon == canon_prod || canon.starts_with(&canon_prod))
        {
            return Err(format!(
                "refusing isolated config dir {}: must not equal or be inside production config dir {}",
                canon.display(),
                prod_dir.display()
            ));
        }
    }

    for file_name in ["config.json", "config.toml"] {
        let candidate = canon.join(file_name);
        match fs::symlink_metadata(&candidate) {
            Ok(file_meta) if file_meta.file_type().is_symlink() => {
                return Err(format!(
                    "isolated config file {} must not be a symlink",
                    candidate.display()
                ));
            }
            Ok(file_meta) if !file_meta.is_file() => {
                return Err(format!(
                    "isolated config path {} must be a regular file",
                    candidate.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect isolated config file {}: {error}",
                    candidate.display()
                ));
            }
        }
    }

    Ok(canon)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn write_isolated_config_atomic(paths: &RuntimePaths, config: &Config) -> Result<(), String> {
    let dir_meta = fs::symlink_metadata(&paths.config_dir).map_err(|error| {
        format!(
            "cannot inspect isolated config directory {}: {error}",
            paths.config_dir.display()
        )
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(format!(
            "isolated config directory {} must be a real non-symlink directory",
            paths.config_dir.display()
        ));
    }
    #[cfg(unix)]
    {
        let mode = dir_meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(format!(
                "isolated config directory {} must have mode 0700 (found {:04o})",
                paths.config_dir.display(),
                mode
            ));
        }
    }
    match fs::symlink_metadata(&paths.config_file) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(format!(
                "refusing to replace non-regular isolated config {}",
                paths.config_file.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect isolated config {}: {error}",
                paths.config_file.display()
            ));
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp = paths
        .config_dir
        .join(format!(".config.json.tmp-{}-{nanos}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temp).map_err(|error| {
        format!(
            "cannot create temporary isolated config {}: {error}",
            temp.display()
        )
    })?;
    if let Err(error) = file
        .write_all(config.render().as_bytes())
        .and_then(|_| file.sync_all())
    {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "cannot persist temporary isolated config {}: {error}",
            temp.display()
        ));
    }
    fs::rename(&temp, &paths.config_file).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!(
            "cannot replace isolated config {}: {error}",
            paths.config_file.display()
        )
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn resolve_isolated_device_identity<L>(
    config: &Config,
    load_auth: L,
) -> Result<FleetLinkIdentity, String>
where
    L: FnOnce(&str, &str) -> Result<crate::device_auth::DeviceAuthMaterial, String>,
{
    let raw_device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "isolated config has no enrolled edge.device_id".to_owned())?;
    let device_id = crate::config::normalize_device_id(raw_device_id)?;
    let raw_origin = config
        .edge_public_origin
        .as_deref()
        .ok_or_else(|| "isolated config has no edge.public_origin".to_owned())?;
    let edge_origin = normalize_edge_origin(raw_origin)?;
    let credential_service = crate::device_auth::device_credential_service(&device_id);
    let account = current_account()?;
    let auth = load_auth(&credential_service, &account).map_err(|error| {
        format!("isolated device credential ({credential_service}) is unavailable: {error}")
    })?;
    Ok(FleetLinkIdentity {
        edge_origin,
        workstation_id: device_id,
        auth,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn isolated_device_inventory_with<L, C>(
    config: &Config,
    load_auth: L,
    client_for: C,
) -> Result<Value, String>
where
    L: FnOnce(&str, &str) -> Result<crate::device_auth::DeviceAuthMaterial, String>,
    C: FnOnce(&str) -> Result<Client, String>,
{
    let owner = resolve_isolated_device_identity(config, load_auth)?;
    let client = client_for(&owner.edge_origin)?;
    let fetch = fetch_device_inventory(&owner, &client)?;
    if !fetch.ok {
        return Ok(fetch.failure_payload());
    }
    Ok(fetch.payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn connect_isolated_worker_with<Inv, R, Store, Rev, Del, Act, Rec, Cons>(
    paths: &RuntimePaths,
    isolated_dir: &Path,
    prod_config_dirs: &[PathBuf],
    pairing_address: &str,
    name: Option<&str>,
    inventory: Inv,
    read_code: R,
    store_secret: Store,
    revoke_fn: Rev,
    delete_secret: Del,
    activate: Act,
    reconcile_restore: Rec,
    consume: Cons,
) -> Result<Value, String>
where
    Inv: FnOnce(&RuntimePaths, &Config, &str) -> Result<Value, String>,
    R: FnOnce() -> Result<String, String>,
    Store: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<(), String>,
    Rev: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String>,
    Del: Fn(&str, &str) -> Result<(), String>,
    Act: Fn(&RuntimePaths, bool, &str, &str) -> Result<(), String>,
    Rec: Fn(&RuntimePaths) -> Result<(), String>,
    Cons: Fn(&str, &str, &str, Option<&str>) -> Result<EnrolledCredential, String>,
{
    let canon_dir = validate_isolated_config_dir(isolated_dir, prod_config_dirs)?;
    let isolated_paths = RuntimePaths {
        instance: paths.instance.clone(),
        config_dir: canon_dir.clone(),
        config_file: canon_dir.join("config.json"),
        dev_state_dir: paths.dev_state_dir.clone(),
        herdr_socket: paths.herdr_socket.clone(),
    };
    let mode = ConnectMode::Isolated {
        config_dir: canon_dir,
    };
    let config = Config::load_for_instance(&isolated_paths.config_file, &isolated_paths.instance)?;
    let (edge_origin, pairing_id) = parse_pairing_address(pairing_address)?;
    if let Some(device_id) = existing_enrollment_for_worker(&config, &edge_origin)? {
        let snapshot = inventory(&isolated_paths, &config, &device_id)?;
        if !inventory_has_active_device(&snapshot, &device_id) {
            return Err(format!(
                "existing enrollment {device_id} is not active on Worker {edge_origin}; refusing to create a second device identity"
            ));
        }
        return Ok(worker_connect_reused_json_for_mode(
            &device_id,
            &edge_origin,
            &mode,
        ));
    }
    let _ = preflight_local_connect(&isolated_paths, &edge_origin, &mode)?;
    let code = read_code()?;
    connect_macos_inner_with_mode(
        &isolated_paths,
        &edge_origin,
        &pairing_id,
        &code,
        name,
        store_secret,
        Config::load_for_instance,
        write_isolated_config_atomic,
        revoke_fn,
        delete_secret,
        activate,
        reconcile_restore,
        consume,
        false,
        &mode,
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn connect_isolated_worker_with_code_reader<R>(
    paths: &RuntimePaths,
    isolated_dir: &Path,
    pairing_address: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
    read_code: R,
) -> Result<ExitCode, String>
where
    R: FnOnce() -> Result<String, String>,
{
    let prod_dirs = production_config_dirs()?;
    let canon_dir = validate_isolated_config_dir(isolated_dir, &prod_dirs)?;
    let store_dir = canon_dir.clone();
    let delete_dir = canon_dir.clone();
    let output = connect_isolated_worker_with(
        paths,
        &canon_dir,
        &prod_dirs,
        pairing_address,
        name,
        |isolated_paths, config, _device_id| {
            let load_dir = isolated_paths.config_dir.clone();
            isolated_device_inventory_with(
                config,
                move |service, account| {
                    crate::device_auth::DeviceCredentialStore::load_in_config_dir(
                        &load_dir, service, account,
                    )
                },
                client_for_origin,
            )
        },
        read_code,
        move |service, account, auth| {
            crate::device_auth::DeviceCredentialStore::store_in_config_dir(
                &store_dir, service, account, auth,
            )
        },
        revoke_self,
        move |service, account| {
            crate::device_auth::DeviceCredentialStore::delete_in_config_dir(
                &delete_dir,
                service,
                account,
            )
        },
        |_, _, _, _| Ok(()),
        |_| Ok(()),
        move |origin, id, code, name| {
            consume_pairing_with_direct_only(origin, id, code, name, pairing_via_relay, direct_only)
        },
    )?;
    print_json(&output)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn existing_enrollment_for_worker(
    config: &Config,
    requested_origin: &str,
) -> Result<Option<String>, String> {
    let (Some(existing_origin), Some(device_id)) = (
        config.edge_public_origin.as_deref(),
        config.edge_device_id.as_deref(),
    ) else {
        return Ok(None);
    };
    if normalize_edge_origin(existing_origin)? != normalize_edge_origin(requested_origin)? {
        return Ok(None);
    }
    Ok(Some(crate::config::normalize_device_id(device_id)?))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn inventory_has_active_device(snapshot: &Value, device_id: &str) -> bool {
    snapshot.get("ok").and_then(Value::as_bool) == Some(true)
        && snapshot
            .get("devices")
            .and_then(Value::as_array)
            .is_some_and(|devices| {
                devices.iter().any(|device| {
                    device.get("device_id").and_then(Value::as_str) == Some(device_id)
                        && device.get("authorization").and_then(Value::as_str) == Some("active")
                })
            })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn worker_connect_reused_json_for_mode(
    device_id: &str,
    edge_origin: &str,
    mode: &ConnectMode,
) -> Value {
    let mut output = json!({
        "ok": true,
        "action": "worker_connect",
        "device_id": device_id,
        "workstation_id": device_id,
        "edge_origin": edge_origin,
        "pairing_consumed": false,
        "reused_existing_enrollment": true,
        "secret_printed": false,
    });
    if let ConnectMode::Isolated { config_dir } = mode
        && let Some(object) = output.as_object_mut()
    {
        object.insert("mode".to_owned(), Value::String("isolated".to_owned()));
        object.insert(
            "isolated_config_dir".to_owned(),
            Value::String(config_dir.display().to_string()),
        );
        object.insert("service_ready".to_owned(), Value::Bool(false));
        object.insert("link_ready".to_owned(), Value::Bool(false));
        object.insert("link_reconciled".to_owned(), Value::Bool(false));
    }
    output
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn connect_existing_worker_flow<I, R, C>(
    paths: &RuntimePaths,
    pairing_address: &str,
    name: Option<&str>,
    config: &Config,
    inventory: I,
    read_code: R,
    connect_new: C,
) -> Result<ExitCode, String>
where
    I: FnOnce() -> Result<Value, String>,
    R: FnOnce() -> Result<String, String>,
    C: FnOnce(&RuntimePaths, &str, &str, &str, Option<&str>) -> Result<ExitCode, String>,
{
    let (edge_origin, pairing_id) = parse_pairing_address(pairing_address)?;
    if let Some(device_id) = existing_enrollment_for_worker(config, &edge_origin)? {
        let snapshot = inventory()?;
        if !inventory_has_active_device(&snapshot, &device_id) {
            return Err(format!(
                "existing enrollment {device_id} is not active on Worker {edge_origin}; refusing to create a second device identity"
            ));
        }
        print_json(&worker_connect_reused_json_for_mode(
            &device_id,
            &edge_origin,
            &ConnectMode::Standard,
        ))?;
        return Ok(ExitCode::SUCCESS);
    }

    let _ = preflight_local_connect(paths, &edge_origin, &ConnectMode::Standard)?;
    let code = read_code()?;
    connect_new(paths, &edge_origin, &pairing_id, &code, name)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn stored_bootstrap_credential(
    paths: &RuntimePaths,
    expected_origin: &str,
    expected_device: &str,
) -> Result<EnrolledCredential, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    // An absent or partial local binding is the resumable hole left by a failed
    // first-Worker enrollment; only a *conflicting* device or origin must refuse.
    let device_conflict = config
        .edge_device_id
        .as_deref()
        .is_some_and(|local| local != expected_device);
    let device_id = crate::config::normalize_device_id(expected_device)?;
    let config_origin = config
        .edge_public_origin
        .as_deref()
        .map(normalize_edge_origin)
        .transpose()?;
    let expected = normalize_edge_origin(expected_origin)?;
    let origin_conflict = config_origin.is_some_and(|local| local != expected);
    if device_conflict || origin_conflict {
        return Err("bootstrap journal conflicts with the local device and origin".to_owned());
    }
    let account = current_account()?;
    let service = crate::device_auth::device_credential_service(&device_id);
    let auth = crate::device_auth::DeviceCredentialStore::load_default(&service, &account)
        .map_err(|_| {
            "bootstrap device credential is unavailable; refusing enrollment or activation"
                .to_owned()
        })?;
    auth.validate_canonical_enrolled_material()?;
    Ok(EnrolledCredential {
        workstation_id: device_id.clone(),
        device_id,
        auth,
        recovered_existing: false,
        credential_persisted: true,
        pairing_transport: None,
        link_upstream_origin: None,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(crate) fn stored_bootstrap_credential(
    _: &RuntimePaths,
    _: &str,
    _: &str,
) -> Result<EnrolledCredential, String> {
    Err("bootstrap recovery is unsupported on this platform".to_owned())
}

/// A failed first-Worker adopt. `device_revoked` is true only when the
/// compensation revoke targeted this enrollment's device and Edge confirmed it,
/// so the caller may release the journal binding; anything else stays bound.
#[derive(Debug)]
pub(crate) struct BootstrapAdoptFailure {
    pub(crate) message: String,
    pub(crate) device_revoked: bool,
}

/// Wraps a revoke function so a confirmed revoke of `device_id` is recorded.
/// A revoke of another identity, `Ok(false)` or a transport error is not proof.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn recording_revoke<'a, R>(
    device_id: String,
    revoked: &'a std::cell::Cell<bool>,
    revoke: R,
) -> impl Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String> + 'a
where
    R: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String> + 'a,
{
    move |origin, target, auth| {
        let outcome = revoke(origin, target, auth);
        if target == device_id && matches!(outcome, Ok(true)) {
            revoked.set(true);
        }
        outcome
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn adopt_bootstrap_enrollment_with<L>(
    paths: &RuntimePaths,
    edge_origin: &str,
    enrolled: EnrolledCredential,
    reconcile_restore: L,
) -> Result<ExitCode, BootstrapAdoptFailure>
where
    L: Fn(&RuntimePaths) -> Result<(), String>,
{
    let revoked = std::cell::Cell::new(false);
    let device_id = crate::config::normalize_device_id(&enrolled.device_id).map_err(|message| {
        BootstrapAdoptFailure {
            message,
            device_revoked: false,
        }
    })?;
    connect_macos_inner(
        paths,
        edge_origin,
        "bootstrap-enrollment",
        "000000",
        None,
        crate::device_auth::DeviceCredentialStore::store_default,
        Config::load_for_instance,
        write_config_atomic,
        recording_revoke(device_id, &revoked, revoke_self),
        crate::device_auth::DeviceCredentialStore::delete_default,
        activate_connected_runtime_after_pairing,
        reconcile_restore,
        move |_, _, _, _| Ok(enrolled.clone()),
        true,
    )
    .map_err(|message| BootstrapAdoptFailure {
        message,
        device_revoked: revoked.get(),
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn adopt_bootstrap_enrollment(
    paths: &RuntimePaths,
    edge_origin: &str,
    enrolled: EnrolledCredential,
) -> Result<ExitCode, BootstrapAdoptFailure> {
    adopt_bootstrap_enrollment_with(paths, edge_origin, enrolled, |_paths| {
        crate::linux_service_manager::reconcile_link()
    })
}

#[cfg(target_os = "windows")]
pub(crate) fn adopt_bootstrap_enrollment(
    paths: &RuntimePaths,
    edge_origin: &str,
    enrolled: EnrolledCredential,
) -> Result<ExitCode, BootstrapAdoptFailure> {
    adopt_bootstrap_enrollment_with(paths, edge_origin, enrolled, |_paths| {
        crate::windows_service_manager::reconcile_link()
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn adopt_bootstrap_enrollment(
    paths: &RuntimePaths,
    edge_origin: &str,
    enrolled: EnrolledCredential,
) -> Result<ExitCode, BootstrapAdoptFailure> {
    adopt_bootstrap_enrollment_with(
        paths,
        edge_origin,
        enrolled,
        crate::link::reconcile_after_service_generation_change,
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(crate) fn adopt_bootstrap_enrollment(
    _paths: &RuntimePaths,
    _edge_origin: &str,
    _enrolled: EnrolledCredential,
) -> Result<ExitCode, BootstrapAdoptFailure> {
    Err(BootstrapAdoptFailure {
        message: "first-Worker enrollment activation is unsupported on this platform".to_owned(),
        device_revoked: false,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_isolated_device(
    _paths: &RuntimePaths,
    _isolated_dir: &Path,
    _device_id: &str,
) -> Result<ExitCode, String> {
    Err(
        "worker revoke is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_isolated_device_with<L, C, D>(
    paths: &RuntimePaths,
    isolated_dir: &Path,
    prod_config_dirs: &[PathBuf],
    device_id: &str,
    load_auth: L,
    client_for: C,
    delete_secret: D,
) -> Result<Value, String>
where
    L: FnOnce(&str, &str) -> Result<crate::device_auth::DeviceAuthMaterial, String>,
    C: FnOnce(&str) -> Result<Client, String>,
    D: Fn(&str, &str) -> Result<(), String>,
{
    let device_id = crate::config::normalize_device_id(device_id)?;
    let canon_dir = validate_isolated_config_dir(isolated_dir, prod_config_dirs)?;
    let config_file = canon_dir.join("config.json");
    let config = Config::load_for_instance(&config_file, &paths.instance)?;
    let enrolled_device_id = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| {
            format!(
                "isolated config {} has no enrolled edge.device_id",
                config_file.display()
            )
        })
        .and_then(crate::config::normalize_device_id)?;
    if enrolled_device_id != device_id {
        return Err(format!(
            "refusing isolated revoke of {device_id}: isolated config {} is enrolled as {enrolled_device_id}",
            config_file.display()
        ));
    }
    let identity = resolve_isolated_device_identity(&config, load_auth)?;
    let keychain_service = crate::device_auth::device_credential_service(&device_id);
    let account = current_account()?;
    let client = client_for(&identity.edge_origin)?;
    let body_bytes = serde_json::to_vec(&json!({ "workstation_id": device_id }))
        .map_err(|error| format!("cannot encode isolated device revoke: {error}"))?;
    let response = crate::device_auth::send_blocking_device_request(
        &client,
        client
            .post(endpoint(&identity.edge_origin, "/devices/revoke-self")?)
            .body(body_bytes),
        &identity.auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&device_id),
            json_content_type: true,
        },
        crate::device_auth::DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
    )
    .map_err(|error| format!("cannot revoke isolated Worker device: {error}"))?;
    let payload = parse_device_json_response(response, "isolated device revoke")?;
    let revoked_device_id = required_string(&payload, "device_id")?;
    if crate::config::normalize_device_id(&revoked_device_id)? != device_id {
        return Err(format!(
            "Worker revoke-self returned unexpected device_id {revoked_device_id} (expected {device_id})"
        ));
    }
    let (local_credential_deleted, local_credential_delete_error) =
        match delete_secret(&keychain_service, &account) {
            Ok(()) => {
                let _ = delete_secret(
                    &crate::device_auth::device_ed25519_key_service(&device_id),
                    &account,
                );
                let _ = delete_secret(
                    &crate::device_auth::device_ed25519_pending_key_service(&device_id),
                    &account,
                );
                crate::device_auth::remove_device_auth_meta(&canon_dir);
                (true, Value::Null)
            }
            Err(error) => (false, Value::String(error)),
        };
    Ok(json!({
        "ok": true,
        "action": "worker_revoke",
        "mode": "isolated",
        "device_id": device_id,
        "isolated_config_dir": canon_dir.display().to_string(),
        "keychain_service": keychain_service,
        "local_credential_deleted": local_credential_deleted,
        "local_credential_delete_error": local_credential_delete_error,
    }))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_isolated_device(
    paths: &RuntimePaths,
    isolated_dir: &Path,
    device_id: &str,
) -> Result<ExitCode, String> {
    let prod_dirs = production_config_dirs()?;
    let canon_dir = validate_isolated_config_dir(isolated_dir, &prod_dirs)?;
    let load_dir = canon_dir.clone();
    let delete_dir = canon_dir.clone();
    let output = revoke_isolated_device_with(
        paths,
        &canon_dir,
        &prod_dirs,
        device_id,
        move |service, account| {
            crate::device_auth::DeviceCredentialStore::load_in_config_dir(
                &load_dir, service, account,
            )
        },
        client_for_origin,
        move |service, account| {
            crate::device_auth::DeviceCredentialStore::delete_in_config_dir(
                &delete_dir,
                service,
                account,
            )
        },
    )?;
    print_json(&output)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_device(_paths: &RuntimePaths, _device_id: &str) -> Result<ExitCode, String> {
    Err(
        "worker revoke is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_device(paths: &RuntimePaths, device_id: &str) -> Result<ExitCode, String> {
    let device_id = crate::config::normalize_device_id(device_id)?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/devices/revoke")?,
        &json!({ "device_id": device_id }),
    )
    .map_err(|error| format!("cannot revoke Worker device: {error}"))?;
    let payload = parse_device_json_response(response, "device revoke")?;
    let revoked_device_id = required_string(&payload, "device_id")?;
    if config.edge_device_id.as_deref() == Some(revoked_device_id.as_str()) {
        if let Ok(account) = current_account() {
            let _ = crate::device_auth::DeviceCredentialStore::delete_device_credentials_default(
                &revoked_device_id,
                &account,
            );
        }
        crate::device_auth::remove_device_auth_meta(&paths.config_dir);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "worker_revoke",
            "device_id": revoked_device_id,
            "revoked_at_ms": payload.get("revoked_at_ms").cloned().unwrap_or(Value::Null),
        }))
        .map_err(|error| format!("cannot encode device revoke result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", test))]
fn connector_service_ready(status: &Value) -> bool {
    status.get("ok").and_then(Value::as_bool) == Some(true)
        && status.get("loaded").and_then(Value::as_bool) == Some(true)
        && status.get("healthy").and_then(Value::as_bool) == Some(true)
}

#[cfg(any(target_os = "macos", test))]
fn connector_service_is_single_host(status: &Value) -> bool {
    status
        .get("layout")
        .and_then(Value::as_str)
        .and_then(crate::service_manager::ServiceLayout::parse)
        .is_some_and(crate::service_manager::ServiceLayout::is_single_host)
}

#[cfg(any(target_os = "macos", test))]
fn connector_herdr_not_ready_message(language: Locale, single_host: bool) -> String {
    if single_host {
        language.text(
            "local Herdr server is not ready; check `herdr-mcp doctor` and `herdr-mcp service status`, then retry this approval command",
            "本机 Herdr server 未就绪；请检查 `herdr-mcp doctor` 和 `herdr-mcp service status`，确认后再重试批准命令",
            "ローカル Herdr server が準備できていません。`herdr-mcp doctor` と `herdr-mcp service status` を確認してから承認コマンドを再試行してください",
        )
    } else {
        language.text(
            "local Herdr server is not ready; run `herdr-mcp herdr-supervisor start`, verify `herdr-mcp herdr-supervisor status`, then retry this approval command",
            "本机 Herdr server 未就绪；请运行 `herdr-mcp herdr-supervisor start`，用 `herdr-mcp herdr-supervisor status` 确认后再重试批准命令",
            "ローカル Herdr server が準備できていません。`herdr-mcp herdr-supervisor start` を実行し、`herdr-mcp herdr-supervisor status` で確認してから承認コマンドを再試行してください",
        )
    }
    .to_owned()
}

#[cfg(target_os = "macos")]
fn ensure_connector_local_runtime_ready(language: Locale) -> Result<(), String> {
    let service = crate::service_manager::doctor_status()?;
    if !connector_service_ready(&service) {
        return Err(language.text(
            "local herdr-mcp service is not ready; run `herdr-mcp service start`, verify `herdr-mcp service status`, then retry this approval command",
            "本机 herdr-mcp 服务未就绪；请运行 `herdr-mcp service start`，用 `herdr-mcp service status` 确认后再重试批准命令",
            "ローカル herdr-mcp サービスが準備できていません。`herdr-mcp service start` を実行し、`herdr-mcp service status` で確認してから承認コマンドを再試行してください",
        ).to_owned());
    }
    if !crate::herdr_supervisor::connector_ready(&service)? {
        return Err(connector_herdr_not_ready_message(
            language,
            connector_service_is_single_host(&service),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn ensure_connector_local_runtime_ready(_language: Locale) -> Result<(), String> {
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn approve_connector(
    _paths: &RuntimePaths,
    _request_id: &str,
    language: Locale,
) -> Result<ExitCode, String> {
    Err(language.text(
        "connector approval is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend",
        "Connector 批准支持 macOS、Linux 和 Windows 已登记设备；当前平台没有受支持的设备凭据后端",
        "Connector 承認は macOS、Linux、Windows の登録済みデバイスで利用できます。このプラットフォームには対応するデバイス資格情報 backend がありません",
    ).to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn approve_connector(
    paths: &RuntimePaths,
    request_id: &str,
    language: Locale,
) -> Result<ExitCode, String> {
    if request_id.trim().is_empty() || request_id.len() > 256 {
        return Err(language
            .text(
                "connector approval request id is invalid",
                "Connector 批准请求 ID 无效",
                "Connector 承認リクエスト ID が無効です",
            )
            .to_owned());
    }
    ensure_connector_local_runtime_ready(language)?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let inspect = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/inspect")?,
        &json!({ "request_id": request_id }),
    )
    .map_err(|error| format!("cannot inspect Connector approval: {error}"))?;
    let details = parse_device_json_response(inspect, "connector approval inspection")?;
    eprintln!(
        "{}",
        language.text(
            "Connector approval request:",
            "Connector 批准请求：",
            "Connector 承認リクエスト："
        )
    );
    eprintln!(
        "  {}: {} ({})",
        language.text("client", "客户端", "client"),
        details
            .get("client_name")
            .and_then(Value::as_str)
            .unwrap_or("unnamed client"),
        details
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    eprintln!(
        "  {}: {}",
        language.text("redirect", "回调地址", "redirect"),
        details
            .get("redirect_uri")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    eprintln!(
        "  {}: {} / {}",
        language.text("resource/scope", "资源/权限范围", "resource/scope"),
        details
            .get("resource")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        details
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    if let Some(expires_at_ms) = details.get("expires_at_ms").and_then(Value::as_u64)
        && let Some(expires_at) = format_pairing_expiry(expires_at_ms)
    {
        eprintln!(
            "  {}: {expires_at}",
            language.text("expires", "过期时间", "有効期限")
        );
    }
    let code = read_pairing_code_tty(language)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/approve")?,
        &json!({ "request_id": request_id, "code": code }),
    )
    .map_err(|error| format!("cannot approve Connector: {error}"))?;
    let payload = parse_device_json_response(response, "connector approval")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_approve",
            "client_id": payload.get("client_id").cloned().unwrap_or(Value::Null),
            "approved_at_ms": payload.get("approved_at_ms").cloned().unwrap_or(Value::Null),
        }))
        .map_err(|error| format!("cannot encode connector approval result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn cancel_connector(_paths: &RuntimePaths, _request_id: &str) -> Result<ExitCode, String> {
    Err(
        "connector approval cancel is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn cancel_connector(paths: &RuntimePaths, request_id: &str) -> Result<ExitCode, String> {
    let request_id = request_id.trim();
    if request_id.is_empty() || request_id.len() > 256 {
        return Err("connector approval request id is invalid".to_owned());
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/cancel")?,
        &json!({ "request_id": request_id }),
    )
    .map_err(|error| format!("cannot cancel Connector approval: {error}"))?;
    let payload = parse_device_json_response(response, "connector approval cancel")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_cancel",
            "request_id": request_id,
            "connector_deleted": payload.get("connector_deleted").cloned().unwrap_or(Value::Bool(false)),
        }))
        .map_err(|error| format!("cannot encode connector cancel result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_connector(_paths: &RuntimePaths, _connector_id: &str) -> Result<ExitCode, String> {
    Err(
        "connector revoke is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_connector(paths: &RuntimePaths, connector_id: &str) -> Result<ExitCode, String> {
    let connector_id = connector_id.trim();
    if !connector_id.starts_with("conn_") || connector_id.len() > 4096 {
        return Err("connector id must be a valid conn_ identifier".to_owned());
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/revoke")?,
        &connector_revoke_request_body(connector_id),
    )
    .map_err(|error| format!("cannot revoke Connector: {error}"))?;
    let payload = parse_device_json_response(response, "connector revoke")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_revoke",
            "connector_id": payload.get("connector_id").cloned().unwrap_or(Value::String(connector_id.to_owned())),
        }))
        .map_err(|error| format!("cannot encode connector revoke result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_connector_client(_paths: &RuntimePaths, _client_id: &str) -> Result<ExitCode, String> {
    Err(
        "connector client revoke is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_connector_client(paths: &RuntimePaths, client_id: &str) -> Result<ExitCode, String> {
    let client_id = client_id.trim();
    if client_id.is_empty() || client_id.len() > 4096 {
        return Err("connector client id must be non-empty and at most 4096 bytes".to_owned());
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/revoke")?,
        &connector_client_revoke_request_body(client_id),
    )
    .map_err(|error| format!("cannot revoke Connector client: {error}"))?;
    let payload = parse_device_json_response(response, "connector client revoke")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_client_revoke",
            "client_id": payload.get("client_id").cloned().unwrap_or(Value::String(client_id.to_owned())),
        }))
        .map_err(|error| format!("cannot encode connector client revoke result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn connector_planner_control(
    _paths: &RuntimePaths,
    _action: &str,
    _request_id: Option<&str>,
) -> Result<ExitCode, String> {
    Err("planner control requires a supported enrolled-owner credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn connector_planner_control(
    paths: &RuntimePaths,
    action: &str,
    request_id: Option<&str>,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_owner_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/planner-control")?,
        &json!({ "action": action, "request_id": request_id }),
    )
    .map_err(|error| format!("cannot manage planner control: {error}"))?;
    let payload = parse_device_json_response(response, "planner control")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode planner control result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn connector_page_assist_orphans(
    _paths: &RuntimePaths,
    _from: Option<&str>,
    _to: Option<&str>,
    _device_id: Option<&str>,
) -> Result<ExitCode, String> {
    Err(
        "connector Page Assist orphans requires a supported enrolled-owner credential backend"
            .to_owned(),
    )
}

/// #626: read-only. Lists orphan grant rows, or with `from`/`to` prints a migrate
/// dry-run plan. Uses the same owner-device authentication as `page-assist allow`.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn connector_page_assist_orphans(
    paths: &RuntimePaths,
    from: Option<&str>,
    to: Option<&str>,
    device_id: Option<&str>,
) -> Result<ExitCode, String> {
    let body = match (from, to, device_id) {
        (None, None, device_id) => crate::grant_migration::orphans_list_body(device_id)?,
        (_, _, None) => crate::grant_migration::orphans_request_body(from, to)?,
        _ => return Err("--device-id applies only to `connector page-assist orphans`".to_owned()),
    };
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_owner_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/page-assist/orphans")?,
        &body,
    )
    .map_err(|error| format!("cannot read Connector Page Assist orphans: {error}"))?;
    let mut payload = parse_device_json_response(response, "connector Page Assist orphans")?;
    if from.is_none() && to.is_none() {
        let mut active_ids = std::collections::BTreeSet::new();
        if let Ok(inv_url) = endpoint(&identity.edge_origin, "/connectors")
            && let Ok(inv_resp) = send_identity_get(&client, &identity, inv_url)
            && let Ok(inv_json) = parse_device_json_response(inv_resp, "connector inventory")
            && let Some(conns) = inv_json.get("connectors").and_then(Value::as_array)
        {
            for conn in conns {
                if conn.get("status").and_then(Value::as_str) == Some("active")
                    && let Some(id) = conn.get("connector_id").and_then(Value::as_str)
                {
                    active_ids.insert(id.to_owned());
                }
            }
        }
        payload = crate::grant_migration::reconcile_orphan_list_response(payload, &active_ids);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).map_err(|error| format!(
            "cannot encode Connector Page Assist orphans result: {error}"
        ))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn connector_page_assist_migrate(
    _paths: &RuntimePaths,
    _from: &str,
    _to: &str,
    _idempotency_key: Option<&str>,
    _plan_digest: Option<&str>,
) -> Result<ExitCode, String> {
    Err(
        "connector page-assist migrate requires a supported enrolled-owner credential backend"
            .to_owned(),
    )
}

/// #630 `--confirm`: fetch the device-scoped dry-run plan, print it with the
/// generated (or caller-supplied) idempotency key, then confirm it by digest.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn connector_page_assist_migrate(
    paths: &RuntimePaths,
    from: &str,
    to: &str,
    idempotency_key: Option<&str>,
    plan_digest: Option<&str>,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_owner_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;

    // 1. Device-scoped dry run: the plan and its digest cover only this device.
    //    A supplied plan digest replaces it: re-planning after the rows were
    //    already moved yields an empty plan (HTTP 409
    //    migrate_no_matching_rows), which would abort before the request
    //    reaches the Edge idempotency branch. Replaying the original digest
    //    with the original idempotency key is what that branch expects.
    let plan_digest = match plan_digest {
        Some(digest) => {
            if !crate::grant_migration::valid_plan_digest(digest) {
                return Err(
                    "connector page-assist migrate: --plan-digest requires 64 lowercase hex chars"
                        .to_owned(),
                );
            }
            println!("plan_digest: {digest}");
            digest.to_owned()
        }
        None => {
            let plan_body = crate::grant_migration::orphans_request_body(Some(from), Some(to))?;
            let plan_response = send_identity_post(
                &client,
                &identity,
                endpoint(&identity.edge_origin, "/connectors/page-assist/orphans")?,
                &plan_body,
            )
            .map_err(|error| format!("cannot read migrate dry-run plan: {error}"))?;
            let plan = parse_device_json_response(plan_response, "migrate dry-run plan")?;
            println!(
                "{}",
                serde_json::to_string_pretty(&plan)
                    .map_err(|error| format!("cannot encode migrate dry-run plan: {error}"))?
            );
            if plan.get("ok") != Some(&serde_json::Value::Bool(true)) {
                return Ok(ExitCode::FAILURE);
            }
            plan.get("plan_digest")
                .and_then(serde_json::Value::as_str)
                .ok_or("migrate dry-run plan returned no plan_digest")?
                .to_owned()
        }
    };

    // 2. Confirm: same key replays to the stored result; the key is printed so
    // a retry after an interrupted run can reuse it deliberately.
    let key = idempotency_key
        .map(str::to_owned)
        .unwrap_or_else(generate_idempotency_key);
    println!("idempotency_key: {key}");
    let confirm_body = serde_json::json!({
        "from": from,
        "to": to,
        "plan_digest": plan_digest,
        "idempotency_key": key,
    });
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/page-assist/migrate")?,
        &confirm_body,
    )
    .map_err(|error| format!("cannot apply connector Page Assist migrate: {error}"))?;
    let payload = parse_device_json_response(response, "connector Page Assist migrate")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode migrate result: {error}"))?
    );
    Ok(
        if payload.get("ok") == Some(&serde_json::Value::Bool(true)) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    )
}

/// Random idempotency key from time + pid (hex subset of the allowed charset,
/// at least 16 chars). No new dependency; uniqueness within a CLI invocation
/// stream is sufficient for the 24h server TTL.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn generate_idempotency_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let pid = std::process::id();
    format!("m{nanos:x}{pid:x}")
}

struct WebChatControlRequest<'a> {
    selector: &'a str,
    device_id: &'a str,
    endpoint_ref: &'a str,
    provider: &'a str,
    account_ref: &'a str,
    allowed: bool,
    device_wide: bool,
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn set_connector_webchat_control(
    _paths: &RuntimePaths,
    _request: &WebChatControlRequest<'_>,
) -> Result<ExitCode, String> {
    Err(
        "connector WebChat Control requires a supported enrolled-owner credential backend"
            .to_owned(),
    )
}

fn explicit_connector_id(connector_id: &str) -> bool {
    connector_id.starts_with("conn_")
        && (13..=133).contains(&connector_id.len())
        && connector_id
            .chars()
            .skip(5)
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

/// Resolve a grant selector. An explicit `conn_` id is not looked up. A
/// platform-account label must match exactly one active connector.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn select_active_connector_id(selector: &str, inventory: &Value) -> Result<String, String> {
    if explicit_connector_id(selector) {
        return Ok(selector.to_owned());
    }
    let Some(label) = crate::mcp::normalize_platform_account(selector) else {
        return Err("connector selector must be a conn_ id or a platform-account label".to_owned());
    };
    let connectors = inventory
        .get("connectors")
        .and_then(Value::as_array)
        .ok_or_else(|| "connector inventory is invalid".to_owned())?;
    let mut ids = Vec::new();
    for connector in connectors {
        if connector.get("status").and_then(Value::as_str) != Some("active") {
            continue;
        }
        if connector.get("platform_account").and_then(Value::as_str) != Some(label.as_str()) {
            continue;
        }
        if let Some(id) = connector.get("connector_id").and_then(Value::as_str) {
            ids.push(id.to_owned());
        }
    }
    match ids.len() {
        1 => Ok(ids.remove(0)),
        0 => Err(format!("no active connector is labeled {label}")),
        _ => Err(format!(
            "platform account {label} matches multiple active connectors ({}); pass a conn_ id",
            ids.join(", ")
        )),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn resolve_connector_selector(
    identity: &FleetLinkIdentity,
    selector: &str,
) -> Result<String, String> {
    if explicit_connector_id(selector) {
        return Ok(selector.to_owned());
    }
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_get(
        &client,
        identity,
        endpoint(&identity.edge_origin, "/connectors")?,
    )
    .map_err(|error| format!("cannot resolve platform account {selector}: {error}"))?;
    let inventory = parse_device_json_response(response, "connector inventory")?;
    select_active_connector_id(selector, &inventory)
}

/// A device-wide (`allow-device` / `deny-device`) grant and the connector label
/// route both ship with the Edge slice. Against a Worker that predates them the
/// write cannot happen, and reporting a generic grant failure would leave the
/// operator believing it did. These fixed codes name the real cause.
const DEVICE_GRANT_REQUIRES_EDGE_SUPPORT: &str = "device_grant_requires_edge_support";
const CONNECTOR_LABEL_REQUIRES_EDGE_SUPPORT: &str = "connector_label_requires_edge_support";
const OAUTH_CLIENT_MANAGEMENT_REQUIRES_EDGE_SUPPORT: &str =
    "oauth_client_management_requires_edge_support";
const CONNECTOR_INSPECT_REQUIRES_EDGE_SUPPORT: &str = "connector_inspect_requires_edge_support";

/// Statuses a Worker uses when it does not implement the requested route or
/// request body: 400 for an unknown body key (`scope`, `platform_account`),
/// 404 for a missing path, 405 for a missing method, 501 for an explicit stub.
/// A 401/403 stays an authorization failure and 409/5xx stay real failures, so
/// neither is ever reported as "the Edge is too old".
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn edge_feature_unsupported(status: u16) -> bool {
    matches!(status, 400 | 404 | 405 | 501)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_edge_feature_response(
    response: crate::device_auth::DeviceHttpResponse,
    operation: &str,
    unsupported: &str,
) -> Result<Value, String> {
    if edge_feature_unsupported(response.status.as_u16()) {
        return Err(unsupported.to_owned());
    }
    parse_device_json_response(response, operation)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn valid_webchat_control_scope(
    endpoint_ref: &str,
    provider: &str,
    account_ref: &str,
    device_wide: bool,
) -> bool {
    // A wildcard endpoint is only meaningful as the complete `*/*/*` tuple of an
    // explicit device-wide request. A per-endpoint grant must name a concrete
    // endpoint: a wildcard Page Assist row would otherwise derive device-wide
    // WebChat control at forward time on a pre-#713 Edge, and a partial wildcard
    // record is never authority either way.
    if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT
        && (!device_wide
            || provider != crate::mcp::WEBCHAT_CONTROL_ANY_PROVIDER
            || account_ref != crate::mcp::WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT)
    {
        return false;
    }
    provider == crate::mcp::WEBCHAT_CONTROL_ANY_PROVIDER
        || (!provider.is_empty()
            && provider.len() <= 32
            && provider.chars().enumerate().all(|(index, ch)| {
                if index == 0 {
                    ch.is_ascii_lowercase() || ch.is_ascii_digit()
                } else {
                    ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
                }
            }))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn set_connector_webchat_control(
    paths: &RuntimePaths,
    request: &WebChatControlRequest<'_>,
) -> Result<ExitCode, String> {
    let connector_selector = request.selector;
    let endpoint_ref = request.endpoint_ref.trim();
    let provider = request.provider.trim();
    let account_ref = request.account_ref.trim();
    let allowed = request.allowed;
    let device_wide = request.device_wide;
    let device_id = crate::config::normalize_device_id(request.device_id)?;
    if !device_wide {
        if endpoint_ref.is_empty()
            || endpoint_ref.len() > 96
            || endpoint_ref.chars().any(char::is_control)
        {
            return Err("browser endpoint ref is invalid".to_owned());
        }
        if account_ref.is_empty()
            || account_ref.len() > 96
            || account_ref.chars().any(char::is_control)
        {
            return Err("browser account ref is invalid".to_owned());
        }
    }
    if !valid_webchat_control_scope(endpoint_ref, provider, account_ref, device_wide) {
        return Err("browser endpoint ref or grant scope is invalid".to_owned());
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_owner_link_identity(paths, &config)?;
    let connector_id = resolve_connector_selector(&identity, connector_selector.trim())?;
    if !explicit_connector_id(&connector_id) {
        return Err("connector id is invalid".to_owned());
    }
    let body = if device_wide {
        json!({
            "connector_id": connector_id,
            "device_id": device_id,
            "scope": "device",
            "allowed": allowed,
        })
    } else {
        json!({
            "connector_id": connector_id,
            "device_id": device_id,
            "endpoint_ref": endpoint_ref,
            "provider": provider,
            "account_ref": account_ref,
            "allowed": allowed,
        })
    };
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/webchat-control")?,
        &body,
    )
    .map_err(|error| format!("cannot change Connector WebChat Control grant: {error}"))?;
    let payload = if device_wide {
        // Device scope needs an Edge that understands `scope: "device"`.
        parse_edge_feature_response(
            response,
            "connector WebChat Control",
            DEVICE_GRANT_REQUIRES_EDGE_SUPPORT,
        )?
    } else {
        parse_device_json_response(response, "connector WebChat Control")?
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_webchat_control_set",
            "connector_id": connector_id,
            "device_id": device_id,
            "endpoint_ref": payload.get("endpoint_ref").cloned().unwrap_or(Value::String(endpoint_ref.to_owned())),
            "provider": payload.get("provider").cloned().unwrap_or(Value::String(provider.to_owned())),
            "account_ref": payload.get("account_ref").cloned().unwrap_or(Value::String(account_ref.to_owned())),
            "scope": payload.get("scope").cloned().unwrap_or(Value::String(if device_wide { "device" } else { "endpoint" }.to_owned())),
            "allowed": payload.get("allowed").cloned().unwrap_or(Value::Bool(allowed)),
        }))
        .map_err(|error| format!("cannot encode Connector WebChat Control result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn label_connector(
    _paths: &RuntimePaths,
    _connector_id: &str,
    _platform_account: Option<&str>,
) -> Result<ExitCode, String> {
    Err("connector label requires a supported enrolled-device credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn label_connector(
    paths: &RuntimePaths,
    connector_id: &str,
    platform_account: Option<&str>,
) -> Result<ExitCode, String> {
    let connector_id = connector_id.trim();
    if !explicit_connector_id(connector_id) {
        return Err("connector id is invalid".to_owned());
    }
    if let Some(label) = platform_account
        && crate::mcp::normalize_platform_account(label).as_deref() != Some(label)
    {
        return Err("platform account label is invalid".to_owned());
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/label")?,
        &json!({
            "connector_id": connector_id,
            "platform_account": platform_account,
        }),
    )
    .map_err(|error| format!("cannot label connector: {error}"))?;
    let payload = parse_edge_feature_response(
        response,
        "connector label",
        CONNECTOR_LABEL_REQUIRES_EDGE_SUPPORT,
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode connector label result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn set_connector_page_assist(
    _paths: &RuntimePaths,
    _connector_id: &str,
    _device_id: &str,
    _endpoint_ref: &str,
    _allowed: bool,
) -> Result<ExitCode, String> {
    Err("connector Page Assist requires a supported enrolled-owner credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn set_connector_page_assist(
    paths: &RuntimePaths,
    connector_id: &str,
    device_id: &str,
    endpoint_ref: &str,
    allowed: bool,
) -> Result<ExitCode, String> {
    let connector_selector = connector_id.trim();
    let device_id = crate::config::normalize_device_id(device_id)?;
    let endpoint_ref = endpoint_ref.trim();
    if endpoint_ref.is_empty()
        || endpoint_ref.len() > 96
        || endpoint_ref.chars().any(char::is_control)
    {
        return Err("browser endpoint ref is invalid".to_owned());
    }
    // Page Assist is per-endpoint authority only. A pre-#713 Edge accepts and
    // stores a wildcard endpoint and then derives device-wide WebChat control
    // from it at forward time, so the wildcard is refused before it is stored.
    if endpoint_ref == crate::mcp::WEBCHAT_CONTROL_DEVICE_SCOPE_ENDPOINT {
        return Err(
            "browser endpoint ref is invalid: Page Assist requires a concrete endpoint".to_owned(),
        );
    }
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_owner_link_identity(paths, &config)?;
    let connector_id = resolve_connector_selector(&identity, connector_selector)?;
    if !explicit_connector_id(&connector_id) {
        return Err("connector id is invalid".to_owned());
    }
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/page-assist")?,
        &json!({
            "connector_id": connector_id,
            "device_id": device_id,
            "endpoint_ref": endpoint_ref,
            "allowed": allowed,
        }),
    )
    .map_err(|error| format!("cannot change Connector Page Assist grant: {error}"))?;
    let payload = parse_device_json_response(response, "connector Page Assist")?;
    let effective_allowed = payload
        .get("allowed")
        .and_then(Value::as_bool)
        .unwrap_or(allowed);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_page_assist_set",
            "connector_id": connector_id,
            "device_id": device_id,
            "endpoint_ref": endpoint_ref,
            "allowed": effective_allowed,
            "derived_webchat_control": {
                "device_id": device_id,
                "endpoint_ref": endpoint_ref,
                "provider": "*",
                "account_ref": "*",
                "effective_on_forward": effective_allowed,
                "note": if effective_allowed {
                    "Page Assist allow also derives endpoint-scoped WebChat control for provider '*' and account '*' at forward time (PR #595)."
                } else {
                    "Page Assist deny also revokes the derived endpoint-scoped WebChat control for provider '*' and account '*'."
                }
            }
        }))
        .map_err(|error| format!("cannot encode Connector Page Assist result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn list_connectors(_paths: &RuntimePaths, _include_all: bool) -> Result<ExitCode, String> {
    Err(
        "connector inventory is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn list_connectors(paths: &RuntimePaths, include_all: bool) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_get(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors")?,
    )
    .map_err(|error| format!("cannot list Connectors: {error}"))?;
    let payload = render_connector_inventory(
        parse_device_json_response(response, "connector inventory")?,
        inventory_now_ms(),
        include_all,
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode connector inventory: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn prune_stale_connectors(
    _paths: &RuntimePaths,
    _confirm: bool,
    _idle_days: u64,
) -> Result<ExitCode, String> {
    Err(
        "connector prune-stale is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn prune_stale_connectors(
    paths: &RuntimePaths,
    confirm: bool,
    idle_days: u64,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_get(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors")?,
    )
    .map_err(|error| format!("cannot list Connectors: {error}"))?;
    let inventory = parse_device_json_response(response, "connector inventory")?;
    let candidates = plan_stale_connector_prune(&inventory, inventory_now_ms(), idle_days);
    if !confirm {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "action": "connector_prune_stale_dry_run",
                "dry_run": true,
                "idle_days": idle_days,
                "candidate_count": candidates.len(),
                "candidates": candidates,
                "confirm_command": format!("herdr-mcp connector prune-stale --confirm --idle-days {idle_days}"),
            }))
            .map_err(|error| format!("cannot encode connector prune-stale plan: {error}"))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let mut revoked = Vec::new();
    for candidate in &candidates {
        let Some(conn_id) = candidate.get("connector_id").and_then(Value::as_str) else {
            continue;
        };
        let revoke_resp = send_identity_post(
            &client,
            &identity,
            endpoint(&identity.edge_origin, "/connectors/revoke")?,
            &connector_revoke_request_body(conn_id),
        )
        .map_err(|error| format!("cannot revoke stale Connector {conn_id}: {error}"))?;
        let _ = parse_device_json_response(revoke_resp, "connector revoke")?;
        revoked.push(conn_id.to_owned());
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "connector_prune_stale",
            "dry_run": false,
            "idle_days": idle_days,
            "revoked_count": revoked.len(),
            "revoked": revoked,
        }))
        .map_err(|error| format!("cannot encode connector prune-stale result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn oauth_client_route_missing_on_edge(status: u16, code: Option<&str>) -> bool {
    matches!(status, 405 | 501) || (status == 404 && code == Some("not_found"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn connector_inspect_unsupported_on_edge(status: u16, code: Option<&str>, target_id: &str) -> bool {
    matches!(status, 405 | 501)
        || (status == 404 && code == Some("not_found"))
        || (status == 400 && code == Some("bad_request") && target_id.starts_with("conn_"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_oauth_client_management_response(
    response: crate::device_auth::DeviceHttpResponse,
    operation: &str,
) -> Result<Value, String> {
    let status = response.status;
    let payload: Value = serde_json::from_slice(&response.body)
        .map_err(|_| format!("{operation} returned non-JSON HTTP {status}"))?;
    let code = payload.get("code").and_then(Value::as_str);
    if oauth_client_route_missing_on_edge(status.as_u16(), code) {
        return Err(OAUTH_CLIENT_MANAGEMENT_REQUIRES_EDGE_SUPPORT.to_owned());
    }
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let resolved_code = code.unwrap_or("remote_error");
        return Err(format!(
            "{operation} failed with HTTP {status} code={resolved_code}"
        ));
    }
    Ok(payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_connector_inspect_response(
    response: crate::device_auth::DeviceHttpResponse,
    operation: &str,
    target_id: &str,
) -> Result<Value, String> {
    let status = response.status;
    let payload: Value = serde_json::from_slice(&response.body)
        .map_err(|_| format!("{operation} returned non-JSON HTTP {status}"))?;
    let code = payload.get("code").and_then(Value::as_str);
    if connector_inspect_unsupported_on_edge(status.as_u16(), code, target_id) {
        return Err(CONNECTOR_INSPECT_REQUIRES_EDGE_SUPPORT.to_owned());
    }
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let resolved_code = code.unwrap_or("remote_error");
        return Err(format!(
            "{operation} failed with HTTP {status} code={resolved_code}"
        ));
    }
    Ok(payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_client_create_json(payload: &Value) -> Result<Value, String> {
    let client_id = required_string(payload, "client_id")?;
    let client_secret = required_string(payload, "client_secret")?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&client_id)
        .to_owned();
    let token_auth = payload
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("client_secret_post")
        .to_owned();
    let authorization_url = required_string(payload, "authorization_endpoint")?;
    let token_url = required_string(payload, "token_endpoint")?;
    let server_url = required_string(payload, "mcp_url")?;
    let redirect_uris = payload
        .get("redirect_uris")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let use_basic = token_auth == "client_secret_basic";
    Ok(json!({
        "ok": true,
        "action": "connector_client_create",
        "client_name": name,
        "client_id": client_id,
        "client_secret": client_secret,
        "secret_display": "one_time",
        "server_url": server_url,
        "authorization_url": authorization_url,
        "authorization_url_parameters": "",
        "token_url": token_url,
        "scope": "mcp",
        "pkce_required": "S256",
        "enable_pkce_support": true,
        "token_endpoint_auth_method": token_auth,
        "use_http_basic_authentication": use_basic,
        "grant_types": ["authorization_code", "refresh_token"],
        "redirect_uris": redirect_uris,
        "next_steps": [
            "Configure your MCP client using the fields above without committing client_secret to files or Git.",
            "Click Verify or Connect in the client admin console.",
            "Approve the request from an enrolled workstation with: herdr-mcp connector approve <approval-request-id>",
        ],
        "commands": {
            "inspect_client": format!("herdr-mcp connector client inspect {client_id}"),
            "inspect_connector": "herdr-mcp connector inspect <connector-id-or-request-id>",
            "rotate_secret": format!("herdr-mcp connector client rotate {client_id} --confirm"),
            "revoke_client": format!("herdr-mcp connector client revoke {client_id} --confirm"),
        }
    }))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_client_create_human(payload: &Value) -> Result<String, String> {
    let normalized = format_connector_client_create_json(payload)?;
    let name = required_string(&normalized, "client_name")?;
    let client_id = required_string(&normalized, "client_id")?;
    let client_secret = required_string(&normalized, "client_secret")?;
    let server_url = required_string(&normalized, "server_url")?;
    let authorization_url = required_string(&normalized, "authorization_url")?;
    let token_url = required_string(&normalized, "token_url")?;
    let token_auth = required_string(&normalized, "token_endpoint_auth_method")?;
    let use_basic = if normalized
        .get("use_http_basic_authentication")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "Yes"
    } else {
        "No"
    };
    let mut lines = vec![
        format!("Client name: {name}"),
        format!("Client ID: {client_id}"),
        format!("Client secret: {client_secret}"),
        "Secret policy: shown once (never stored in logs, files, or inspect output)".to_owned(),
        String::new(),
        format!("Server URL: {server_url}"),
        format!("Authorization URL: {authorization_url}"),
        "Authorization URL Parameters: leave empty".to_owned(),
        format!("Token URL: {token_url}"),
        "Scopes: mcp".to_owned(),
        "Enable PKCE Support: Yes (S256 required)".to_owned(),
        format!("Token Authentication Method: {token_auth}"),
        format!("Use HTTP Basic Authentication: {use_basic}"),
        String::new(),
        "Redirect URI:".to_owned(),
    ];
    if let Some(items) = normalized.get("redirect_uris").and_then(Value::as_array) {
        for uri in items.iter().filter_map(Value::as_str) {
            lines.push(format!("  {uri}"));
        }
    }
    lines.extend([
        String::new(),
        "Next:".to_owned(),
        "1. Configure your MCP client with the fields above.".to_owned(),
        "2. Click Verify or Connect to start OAuth authorization.".to_owned(),
        "3. Approve the request from an enrolled device: herdr-mcp connector approve <approval-request-id>".to_owned(),
        "4. Inspect stage progress: herdr-mcp connector inspect <connector-id-or-request-id>".to_owned(),
        "5. Rotate or revoke when needed:".to_owned(),
        format!("   herdr-mcp connector client rotate {client_id} --confirm"),
        format!("   herdr-mcp connector client revoke {client_id} --confirm"),
    ]);
    Ok(lines.join("\n"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_client_list_human(payload: &Value) -> String {
    let Some(clients) = payload.get("clients").and_then(Value::as_array) else {
        return "Managed OAuth clients: 0".to_owned();
    };
    if clients.is_empty() {
        return "Managed OAuth clients: 0".to_owned();
    }
    let mut lines = vec![format!("Managed OAuth clients: {}", clients.len())];
    for item in clients {
        let client_id = item
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(client_id);
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let auth_method = item
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str)
            .unwrap_or("client_secret_post");
        let active_connectors = item
            .get("active_connectors")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let redirects = item
            .get("redirect_uris")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        lines.push(format!(
            "- {name} ({client_id}) status={status} auth={auth_method} active_connectors={active_connectors} redirect_uris=[{redirects}]"
        ));
    }
    lines.join("\n")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_client_inspect_human(payload: &Value) -> String {
    let client = payload.get("client").unwrap_or(payload);
    let client_id = client
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = client
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(client_id);
    let kind = client
        .get("client_kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let status = client
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let auth_method = client
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let scope = client.get("scope").and_then(Value::as_str).unwrap_or("mcp");
    let rotatable = if client
        .get("secret_rotatable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "yes"
    } else {
        "no"
    };
    let active_connectors = client
        .get("active_connectors")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let active_access = client
        .get("active_access_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let active_refresh = client
        .get("active_refresh_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let redirects = client
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let mut lines = vec![
        format!("Client name: {name}"),
        format!("Client ID: {client_id}"),
        format!("Client kind: {kind}"),
        format!("Status: {status}"),
        format!("Secret rotatable: {rotatable}"),
        format!("Token authentication: {auth_method}"),
        format!("Scope: {scope}"),
        format!("Redirect URIs: {redirects}"),
        format!(
            "Active connectors: {active_connectors} (access_tokens={active_access}, refresh_tokens={active_refresh})"
        ),
    ];
    if let Some(connectors) = payload.get("connectors").and_then(Value::as_array)
        && !connectors.is_empty()
    {
        lines.push("Attributed connectors:".to_owned());
        for conn in connectors {
            let conn_id = conn
                .get("connector_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let conn_status = conn
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let issued = conn
                .get("token_issue_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let failure = conn
                .get("last_failure")
                .and_then(|f| f.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("none");
            lines.push(format!(
                    "  - {conn_id} status={conn_status} token_issue_count={issued} last_failure={failure}"
                ));
        }
    }
    lines.join("\n")
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_client_rotate_human(payload: &Value) -> Result<String, String> {
    let client_id = required_string(payload, "client_id")?;
    let secret = required_string(payload, "client_secret")?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&client_id);
    let auth_method = payload
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("client_secret_post");
    let use_basic = if auth_method == "client_secret_basic" {
        "Yes"
    } else {
        "No"
    };
    Ok([
        format!("Client name: {name}"),
        format!("Client ID: {client_id}"),
        format!("New client secret: {secret}"),
        "Secret policy: shown once (previous client secret invalidated immediately)".to_owned(),
        format!("Token Authentication Method: {auth_method}"),
        format!("Use HTTP Basic Authentication: {use_basic}"),
    ]
    .join("\n"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn format_connector_inspect_human(payload: &Value) -> String {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("connector");
    let client_id = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let client_label = payload
        .get("client_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(client_id);
    let connector_id = payload
        .get("connector_id")
        .and_then(Value::as_str)
        .unwrap_or("not_created");
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let stages = payload.get("stages");
    let stage = |name: &str| -> &str {
        stages
            .and_then(|obj| obj.get(name))
            .and_then(Value::as_str)
            .unwrap_or("not_observed")
    };
    let approval_display = if stage("approved") == "observed" {
        "approved"
    } else if kind == "approval_request" && status == "pending" {
        "pending"
    } else if kind == "approval_request" {
        status
    } else {
        stage("approved")
    };
    let code_display = if stage("authorization_code_issued") == "observed" {
        "issued"
    } else {
        "not_observed"
    };
    let exchange_display = if stage("token_exchange_received") == "observed" {
        "received"
    } else {
        "not_observed"
    };
    let token_count = payload
        .get("token_issue_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let token_issued_display = if stage("token_issued") == "observed" {
        format!("yes (count={token_count})")
    } else {
        "no".to_owned()
    };
    let mcp_init_display = if stage("mcp_initialized") == "observed" {
        "yes"
    } else {
        "not_observed"
    };
    let first_tool_display = stage("first_tool_call");
    let failure_display = match payload.get("last_failure").and_then(Value::as_object) {
        Some(f) => {
            let reason = f.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            let fail_stage = f
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or("token_exchange");
            format!("{reason} (stage={fail_stage})")
        }
        None => "none_observed".to_owned(),
    };
    let next_action = payload
        .get("recommended_next_action")
        .and_then(Value::as_str)
        .unwrap_or("none");
    [
        format!("Client: {client_label} ({client_id})"),
        format!("Connector ID: {connector_id}"),
        format!("Approval request ID: {request_id}"),
        format!("Status: {status}"),
        format!("Client registered: {}", stage("client_registered")),
        format!("Approval: {approval_display}"),
        format!("Authorization code: {code_display}"),
        format!("Token exchange: {exchange_display}"),
        format!("Token issued: {token_issued_display}"),
        format!("Last failure: {failure_display}"),
        format!("MCP initialized: {mcp_init_display}"),
        format!("First tool call: {first_tool_display}"),
        format!("Next action: {next_action}"),
    ]
    .join("\n")
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn inspect_connector_stage(
    _paths: &RuntimePaths,
    _target_id: &str,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "connector inspection is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn inspect_connector_stage(
    paths: &RuntimePaths,
    target_id: &str,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let body = if target_id.starts_with("conn_") {
        json!({ "target_id": target_id, "connector_id": target_id })
    } else {
        json!({ "target_id": target_id, "request_id": target_id })
    };
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/inspect")?,
        &body,
    )
    .map_err(|error| format!("cannot inspect Connector: {error}"))?;
    let payload = parse_connector_inspect_response(response, "connector inspect", target_id)?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|error| format!("cannot encode connector inspect result: {error}"))?
        );
    } else {
        println!("{}", format_connector_inspect_human(&payload));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn create_managed_oauth_client(
    _paths: &RuntimePaths,
    _name: &str,
    _redirect_uris: &[String],
    _token_auth: &str,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "OAuth client registration is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn create_managed_oauth_client(
    paths: &RuntimePaths,
    name: &str,
    redirect_uris: &[String],
    token_auth: &str,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/clients")?,
        &json!({
            "name": name,
            "redirect_uris": redirect_uris,
            "token_endpoint_auth_method": token_auth,
        }),
    )
    .map_err(|error| format!("cannot create managed OAuth client: {error}"))?;
    let payload =
        parse_oauth_client_management_response(response, "managed OAuth client creation")?;
    if json_output {
        let formatted = format_connector_client_create_json(&payload)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&formatted)
                .map_err(|error| format!("cannot encode managed OAuth client result: {error}"))?
        );
    } else {
        println!("{}", format_connector_client_create_human(&payload)?);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn list_managed_oauth_clients(
    _paths: &RuntimePaths,
    _include_all: bool,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "OAuth client inventory is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn list_managed_oauth_clients(
    paths: &RuntimePaths,
    include_all: bool,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let mut url = endpoint(&identity.edge_origin, "/connectors/clients")?;
    if include_all {
        url.set_query(Some("all=1"));
    }
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_get(&client, &identity, url)
        .map_err(|error| format!("cannot list managed OAuth clients: {error}"))?;
    let payload =
        parse_oauth_client_management_response(response, "managed OAuth client inventory")?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|error| format!(
                "cannot encode managed OAuth client inventory: {error}"
            ))?
        );
    } else {
        println!("{}", format_connector_client_list_human(&payload));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn inspect_managed_oauth_client(
    _paths: &RuntimePaths,
    _client_id: &str,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "OAuth client inspection is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn inspect_managed_oauth_client(
    paths: &RuntimePaths,
    client_id: &str,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/clients/inspect")?,
        &json!({ "client_id": client_id }),
    )
    .map_err(|error| format!("cannot inspect managed OAuth client: {error}"))?;
    let payload =
        parse_oauth_client_management_response(response, "managed OAuth client inspection")?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|error| format!(
                "cannot encode managed OAuth client inspection: {error}"
            ))?
        );
    } else {
        println!("{}", format_connector_client_inspect_human(&payload));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn rotate_managed_oauth_client(
    _paths: &RuntimePaths,
    _client_id: &str,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "OAuth client rotation is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn rotate_managed_oauth_client(
    paths: &RuntimePaths,
    client_id: &str,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/clients/rotate")?,
        &json!({ "client_id": client_id }),
    )
    .map_err(|error| format!("cannot rotate managed OAuth client: {error}"))?;
    let payload =
        parse_oauth_client_management_response(response, "managed OAuth client secret rotation")?;
    let client_id_out = required_string(&payload, "client_id")?;
    let client_secret_out = required_string(&payload, "client_secret")?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "action": "connector_client_rotate",
                "client_id": client_id_out,
                "client_name": payload.get("name").cloned().unwrap_or(Value::Null),
                "client_secret": client_secret_out,
                "token_endpoint_auth_method": payload.get("token_endpoint_auth_method").cloned().unwrap_or(Value::String("client_secret_post".to_owned())),
                "rotated_at_ms": payload.get("rotated_at_ms").cloned().unwrap_or(Value::Null),
                "secret_display": "one_time",
            }))
            .map_err(|error| format!("cannot encode managed OAuth client rotation: {error}"))?
        );
    } else {
        println!("{}", format_connector_client_rotate_human(&payload)?);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_managed_oauth_client(
    _paths: &RuntimePaths,
    _client_id: &str,
    _json_output: bool,
) -> Result<ExitCode, String> {
    Err(
        "OAuth client revocation is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_managed_oauth_client(
    paths: &RuntimePaths,
    client_id: &str,
    json_output: bool,
) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/connectors/clients/revoke")?,
        &json!({ "client_id": client_id }),
    )
    .map_err(|error| format!("cannot revoke managed OAuth client: {error}"))?;
    let payload =
        parse_oauth_client_management_response(response, "managed OAuth client revocation")?;
    let resolved_id = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(client_id);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|error| format!(
                "cannot encode managed OAuth client revocation: {error}"
            ))?
        );
    } else {
        let connectors_revoked = payload
            .get("connectors_revoked")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        println!(
            "Revoked OAuth client {resolved_id} (attributed_connectors_revoked={connectors_revoked})"
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn create_automation(
    _paths: &RuntimePaths,
    _name: &str,
    _device: &str,
) -> Result<ExitCode, String> {
    Err("automation credential provisioning is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn create_automation(paths: &RuntimePaths, name: &str, device: &str) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/automations")?,
        &automation_create_request_body(name, device),
    )
    .map_err(|error| format!("cannot create automation credential: {error}"))?;
    let payload = parse_device_json_response(response, "automation credential creation")?;
    let client_id = required_string(&payload, "client_id")?;
    let client_secret = required_string(&payload, "client_secret")?;
    let token_endpoint = required_string(&payload, "token_endpoint")?;
    let mcp_url = endpoint(&identity.edge_origin, "/mcp")?.to_string();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "automation_create",
            "name": name,
            "device": device,
            "device_id": payload.get("device_id").cloned().unwrap_or(Value::Null),
            "client_id": client_id,
            "client_secret": client_secret,
            "token_endpoint": token_endpoint,
            "mcp_url": mcp_url,
            "scope": "mcp",
            "gitlab_variables": {
                "HERDR_MCP_URL": mcp_url,
                "HERDR_MCP_CLIENT_ID": client_id,
                "HERDR_MCP_CLIENT_SECRET": client_secret,
            },
            "secret_display": "one_time",
        }))
        .map_err(|error| format!("cannot encode automation credential result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn list_automations(_paths: &RuntimePaths) -> Result<ExitCode, String> {
    Err("automation credential inventory is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn list_automations(paths: &RuntimePaths) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_get(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/automations")?,
    )
    .map_err(|error| format!("cannot list automation credentials: {error}"))?;
    let payload = render_automation_inventory(
        parse_device_json_response(response, "automation credential inventory")?,
        inventory_now_ms(),
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&payload)
            .map_err(|error| format!("cannot encode automation credential inventory: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn rotate_automation(_paths: &RuntimePaths, _client_id: &str) -> Result<ExitCode, String> {
    Err("automation credential rotation is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn rotate_automation(paths: &RuntimePaths, client_id: &str) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/automations/rotate")?,
        &json!({ "client_id": client_id }),
    )
    .map_err(|error| format!("cannot rotate automation credential: {error}"))?;
    let payload = parse_device_json_response(response, "automation credential rotation")?;
    let secret = required_string(&payload, "client_secret")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "automation_rotate",
            "client_id": client_id,
            "client_secret": secret,
            "gitlab_variable": { "HERDR_MCP_CLIENT_SECRET": secret },
            "secret_display": "one_time",
        }))
        .map_err(|error| format!("cannot encode automation rotation result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn revoke_automation(_paths: &RuntimePaths, _client_id: &str) -> Result<ExitCode, String> {
    Err("automation credential revoke is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_automation(paths: &RuntimePaths, client_id: &str) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_fleet_link_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/automations/revoke")?,
        &json!({ "client_id": client_id }),
    )
    .map_err(|error| format!("cannot revoke automation credential: {error}"))?;
    let payload = parse_device_json_response(response, "automation credential revoke")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "automation_revoke",
            "client_id": payload.get("client_id").cloned().unwrap_or(Value::String(client_id.to_owned())),
        }))
        .map_err(|error| format!("cannot encode automation revoke result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn rename_current_device(_paths: &RuntimePaths, _name: &str) -> Result<ExitCode, String> {
    Err(
        "worker rename is supported on macOS, Linux, and Windows enrolled devices; this platform has no supported enrolled-device credential backend"
            .to_owned(),
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn rename_current_device(paths: &RuntimePaths, name: &str) -> Result<ExitCode, String> {
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_enrolled_device_identity(paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let response = send_identity_post(
        &client,
        &identity,
        endpoint(&identity.edge_origin, "/devices/rename-self")?,
        &json!({
            "workstation_id": identity.workstation_id,
            "name": name,
        }),
    )
    .map_err(|error| format!("cannot rename current device: {error}"))?;
    let payload = parse_device_json_response(response, "device rename")?;
    let device_id = required_string(&payload, "device_id")?;
    let renamed = required_string(&payload, "name")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "action": "worker_rename",
            "device_id": device_id,
            "name": renamed,
        }))
        .map_err(|error| format!("cannot encode device rename result: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "linux")]
fn activate_connected_runtime_after_pairing(
    paths: &RuntimePaths,
    _recovered_existing: bool,
    _device_id: &str,
    _keychain_service: &str,
) -> Result<(), String> {
    activate_connected_runtime(paths)
}

#[cfg(target_os = "macos")]
fn activate_connected_runtime_after_pairing(
    paths: &RuntimePaths,
    recovered_existing: bool,
    device_id: &str,
    keychain_service: &str,
) -> Result<(), String> {
    // Ordinary generation refresh deliberately preserves the current Link
    // credential owner. Exact-device recovery is an explicit enrollment
    // transition, so only this path may switch an existing owner Link to the
    // freshly recovered device credential before normal activation checks.
    if recovered_existing {
        crate::link::switch_prod_link_credential_service(paths, device_id, keychain_service)?;
    }
    activate_connected_runtime(paths)
}

#[cfg(target_os = "linux")]
fn activate_connected_runtime(_paths: &RuntimePaths) -> Result<(), String> {
    let code = crate::service_lifecycle::run(ServiceCommand::Install { adopt_node: false })?;
    if code != ExitCode::SUCCESS {
        return Err(format!(
            "Linux service install returned a non-success exit code: {code:?}"
        ));
    }
    let service = crate::linux_service_manager::doctor_status()?;
    if service.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(
            "herdr-mcp Linux service is not healthy after worker connect activation".to_owned(),
        );
    }
    crate::linux_service_manager::ensure_link_installed()?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn activate_connected_runtime_after_pairing(
    paths: &RuntimePaths,
    _recovered_existing: bool,
    _device_id: &str,
    _keychain_service: &str,
) -> Result<(), String> {
    // Windows Link resolves the device-specific Credential Manager service from
    // the freshly persisted config each time it starts. Unlike the macOS plist,
    // there is no embedded credential-service field to rewrite during exact-
    // device recovery, so normal activation is the complete recovery action.
    activate_connected_runtime(paths)
}

#[cfg(target_os = "windows")]
fn activate_connected_runtime(_paths: &RuntimePaths) -> Result<(), String> {
    let code = crate::service_lifecycle::run(ServiceCommand::Install { adopt_node: false })?;
    if code != ExitCode::SUCCESS {
        return Err(format!(
            "Windows service install returned a non-success exit code: {code:?}"
        ));
    }
    let service = crate::windows_service_manager::doctor_status()?;
    if service.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(
            "herdr-mcp Windows service is not healthy after worker connect activation".to_owned(),
        );
    }
    crate::windows_service_manager::reconcile_link()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn activate_connected_runtime(paths: &RuntimePaths) -> Result<(), String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is required to activate the connected runtime".to_owned())?;
    let prod_plist = home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LINK_PROD_LABEL}.plist"));
    let prod_plist_existed_before = prod_plist.exists();

    match activate_connected_runtime_inner(paths, &home) {
        Ok(()) => Ok(()),
        Err(error) if !prod_plist_existed_before => {
            match crate::link::remove_fresh_owned_prod_link_after_failed_activation(&home) {
                Ok(_) => Err(error),
                Err(cleanup_error) => Err(format!(
                    "{error}; failed to clean up the fresh production Link after activation failure: {cleanup_error}"
                )),
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn activate_connected_runtime_inner(paths: &RuntimePaths, home: &Path) -> Result<(), String> {
    let code = crate::service_lifecycle::run(ServiceCommand::Install { adopt_node: false })?;
    if code != ExitCode::SUCCESS {
        return Err(format!(
            "service install returned a non-success exit code: {code:?}"
        ));
    }

    let service = crate::service_manager::doctor_status()?;
    if service.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("herdr-mcp service is not healthy after worker connect activation".to_owned());
    }

    let link = crate::link::ownership::collect_status_report(home, &paths.config_dir);
    let prod = link
        .get("agents")
        .and_then(Value::as_array)
        .and_then(|agents| {
            agents
                .iter()
                .find(|agent| agent.get("label").and_then(Value::as_str) == Some(LINK_PROD_LABEL))
        })
        .ok_or_else(|| "production Link status is missing link-prod evidence".to_owned())?;
    if prod.get("loaded").and_then(Value::as_bool) != Some(true)
        || prod.get("implementation").and_then(Value::as_str) != Some("rust")
        || prod
            .get("points_at_managed_runtime")
            .and_then(Value::as_bool)
            != Some(true)
    {
        return Err(
            "production Link is not loaded as an owned Rust managed-runtime process after worker connect activation"
                .to_owned(),
        );
    }

    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let expected_device = config
        .edge_device_id
        .as_deref()
        .ok_or_else(|| "worker connect config is missing device_id after activation".to_owned())?;
    if prod.get("workstation_id").and_then(Value::as_str) != Some(expected_device) {
        return Err(
            "production Link identity does not match the newly paired device after activation"
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn delete_all_device_slots(
    device_id: &str,
    keychain_service: &str,
    account: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    delete: &dyn Fn(&str, &str) -> Result<(), String>,
) -> bool {
    match device_auth {
        crate::device_auth::DeviceAuthMaterial::Ed25519(_) => {
            let _ = delete(
                &crate::device_auth::device_ed25519_pending_key_service(device_id),
                account,
            );
            delete(
                &crate::device_auth::device_ed25519_key_service(device_id),
                account,
            )
            .is_ok()
        }
        crate::device_auth::DeviceAuthMaterial::BearerSecret(_) => {
            delete(keychain_service, account).is_ok()
        }
        crate::device_auth::DeviceAuthMaterial::BearerAndEd25519 { .. } => {
            let bearer_deleted = delete(keychain_service, account).is_ok();
            let ed_deleted = delete(
                &crate::device_auth::device_ed25519_key_service(device_id),
                account,
            )
            .is_ok();
            let _ = delete(
                &crate::device_auth::device_ed25519_pending_key_service(device_id),
                account,
            );
            bearer_deleted && ed_deleted
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn compensate_after_store(
    edge_origin: &str,
    device_id: &str,
    keychain_service: &str,
    account: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    revoke: &dyn Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String>,
    delete: &dyn Fn(&str, &str) -> Result<(), String>,
) -> (bool, bool) {
    let revoked = revoke(edge_origin, device_id, device_auth).unwrap_or(false);
    let deleted =
        delete_all_device_slots(device_id, keychain_service, account, device_auth, delete);
    (revoked, deleted)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct ReconcileRollbackEvidence {
    revoked: bool,
    keychain_deleted: bool,
    config_restored: bool,
    link_reconciled: bool,
    restore_error: Option<String>,
    reconcile_error: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn rollback_after_reconcile_failure<H, I, J, K>(
    edge_origin: &str,
    device_id: &str,
    keychain_service: &str,
    account: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    paths: &RuntimePaths,
    previous_config: &Config,
    write_config: &H,
    revoke_fn: &I,
    delete_secret: &J,
    reconcile: &K,
) -> ReconcileRollbackEvidence
where
    H: Fn(&RuntimePaths, &Config) -> Result<(), String>,
    I: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String>,
    J: Fn(&str, &str) -> Result<(), String>,
    K: Fn(&RuntimePaths) -> Result<(), String>,
{
    let (revoked, keychain_deleted) = compensate_after_store(
        edge_origin,
        device_id,
        keychain_service,
        account,
        device_auth,
        revoke_fn,
        delete_secret,
    );
    crate::device_auth::remove_device_auth_meta(&paths.config_dir);
    let (config_restored, restore_error) = match write_config(paths, previous_config) {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error)),
    };
    let (link_reconciled, reconcile_error) = if config_restored {
        match reconcile(paths) {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error)),
        }
    } else {
        (false, None)
    };
    ReconcileRollbackEvidence {
        revoked,
        keychain_deleted,
        config_restored,
        link_reconciled,
        restore_error,
        reconcile_error,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn relay_local_failure_guidance(edge_origin: &str, device_id: &str) -> String {
    format!(
        "delivery_state=remote_registered_local_not_ready; remote device {device_id} is registered on {edge_origin}, and the built-in pairing relay cannot call /devices/revoke-self (revoked=false); do not assume revocation succeeded; from a machine that can reach {edge_origin}, inspect `herdr-mcp device list`, revoke unwanted device with `herdr-mcp device revoke {device_id} --confirm`, and create a fresh pairing with `herdr-mcp worker pair`"
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pairing_consume_unknown_error(
    edge_origin: &str,
    relay_id: Option<&str>,
    detail: &str,
) -> String {
    let via = match relay_id {
        Some(id) => format!(" via built-in relay '{id}'"),
        None => String::new(),
    };
    format!(
        "device pairing consumption delivery state is unknown{via} (delivery_state=unknown): {detail}; Edge ({edge_origin}) may have already consumed the one-time pairing code and registered a device. Do not retry automatically or assume the pairing code is still valid; from a reachable machine check `herdr-mcp device list`, revoke any unintended device, and issue a fresh pairing with `herdr-mcp worker pair`"
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn connect_macos_inner<F, G, H, I, J, K, L, M>(
    paths: &RuntimePaths,
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    store_secret: F,
    load_config: G,
    write_config: H,
    revoke_fn: I,
    delete_secret: J,
    activate: K,
    reconcile_restore: L,
    consume: M,
    preserve_bootstrap_binding: bool,
) -> Result<ExitCode, String>
where
    F: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<(), String>,
    G: Fn(&Path, &InstanceId) -> Result<Config, String>,
    H: Fn(&RuntimePaths, &Config) -> Result<(), String>,
    I: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String>,
    J: Fn(&str, &str) -> Result<(), String>,
    K: Fn(&RuntimePaths, bool, &str, &str) -> Result<(), String>,
    L: Fn(&RuntimePaths) -> Result<(), String>,
    M: Fn(&str, &str, &str, Option<&str>) -> Result<EnrolledCredential, String>,
{
    let output = connect_macos_inner_with_mode(
        paths,
        edge_origin,
        pairing_id,
        code,
        name,
        store_secret,
        load_config,
        write_config,
        revoke_fn,
        delete_secret,
        activate,
        reconcile_restore,
        consume,
        preserve_bootstrap_binding,
        &ConnectMode::Standard,
    )?;
    print_json(&output)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn connect_macos_inner_with_mode<F, G, H, I, J, K, L, M>(
    paths: &RuntimePaths,
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    store_secret: F,
    load_config: G,
    write_config: H,
    revoke_fn: I,
    delete_secret: J,
    activate: K,
    reconcile_restore: L,
    consume: M,
    preserve_bootstrap_binding: bool,
    mode: &ConnectMode,
) -> Result<Value, String>
where
    F: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<(), String>,
    G: Fn(&Path, &InstanceId) -> Result<Config, String>,
    H: Fn(&RuntimePaths, &Config) -> Result<(), String>,
    I: Fn(&str, &str, &crate::device_auth::DeviceAuthMaterial) -> Result<bool, String>,
    J: Fn(&str, &str) -> Result<(), String>,
    K: Fn(&RuntimePaths, bool, &str, &str) -> Result<(), String>,
    L: Fn(&RuntimePaths) -> Result<(), String>,
    M: Fn(&str, &str, &str, Option<&str>) -> Result<EnrolledCredential, String>,
{
    // Finish every cheap, deterministic local precondition before consuming the
    // one-time pairing remotely: readable/valid config, valid edge origin,
    // resolved account identity, writable config dir, and usable credential store.
    // Retaining `previous_config` also provides the mixed-version same-device
    // safety fence and rollback snapshot.
    let previous_config = load_config(&paths.config_file, &paths.instance)?;
    let mut config = previous_config.clone();
    config.set_edge_public_origin(edge_origin)?;
    let account = preflight_local_connect(paths, edge_origin, mode)?;

    let enrolled = consume(edge_origin, pairing_id, code, name)?;
    let device_id = crate::config::normalize_device_id(&enrolled.device_id)?;
    let recovered_existing = enrolled.recovered_existing
        || previous_config.edge_device_id.as_deref() == Some(device_id.as_str());
    let via_relay = matches!(enrolled.pairing_transport, Some(PairingTransport::Relay(_)));
    if enrolled.workstation_id != device_id {
        if !recovered_existing && !via_relay {
            let _ = revoke_fn(edge_origin, &enrolled.workstation_id, &enrolled.auth);
        }
        let base =
            "Worker returned a workstation identity that does not match the immutable device_id";
        if via_relay {
            return Err(format!(
                "{base}; {}",
                relay_local_failure_guidance(edge_origin, &device_id)
            ));
        }
        return Err(base.to_owned());
    }
    if let Err(error) = enrolled.auth.validate_canonical_enrolled_material() {
        if !recovered_existing && !via_relay {
            let _ = revoke_fn(edge_origin, &device_id, &enrolled.auth);
        }
        if via_relay {
            return Err(format!(
                "{error}; {}",
                relay_local_failure_guidance(edge_origin, &device_id)
            ));
        }
        return Err(error);
    }
    let validated_link_upstream_origin = match enrolled.link_upstream_origin.as_deref() {
        Some(raw) => match validate_workers_dev_link_upstream_origin(raw) {
            Ok(origin) => Some(origin),
            Err(error) => {
                if !recovered_existing && !via_relay {
                    let _ = revoke_fn(edge_origin, &device_id, &enrolled.auth);
                }
                if via_relay {
                    return Err(format!(
                        "{error}; {}",
                        relay_local_failure_guidance(edge_origin, &device_id)
                    ));
                }
                return Err(error);
            }
        },
        None => None,
    };

    let keychain_service = crate::device_auth::device_credential_service(&device_id);
    // Bootstrap enrollment must never destroy its own recovery state: the
    // credential and journal are what the resume path completes from. Only the
    // pair flow compensates failed post-store stages with revoke+delete.
    let bootstrap_preservation_error = |stage: &str, error: &str, device_id: &str| -> String {
        format!(
            "first-Worker device {device_id} enrollment is incomplete at {stage}: {error}; credential was preserved and no remote mutation was attempted; retry worker bootstrap on this device"
        )
    };
    let post_store_failure = |stage: &str, error: &str| -> String {
        if via_relay {
            let deleted = delete_all_device_slots(
                &device_id,
                &keychain_service,
                &account,
                &enrolled.auth,
                &delete_secret,
            );
            crate::device_auth::remove_device_auth_meta(&paths.config_dir);
            return format!(
                "{stage} for {device_id}: {error}; compensation revoked=false keychain_deleted={deleted}; {}",
                relay_local_failure_guidance(edge_origin, &device_id)
            );
        }
        let (revoked, deleted) = compensate_after_store(
            edge_origin,
            &device_id,
            &keychain_service,
            &account,
            &enrolled.auth,
            &revoke_fn,
            &delete_secret,
        );
        crate::device_auth::remove_device_auth_meta(&paths.config_dir);
        format!(
            "{stage} for {device_id}: {error}; compensation revoked={revoked} keychain_deleted={deleted}"
        )
    };
    if let Err(error) = store_secret(&keychain_service, &account, &enrolled.auth) {
        if recovered_existing {
            let suffix = if via_relay {
                "; delivery_state=remote_registered_local_not_ready"
            } else {
                ""
            };
            return Err(format!(
                "cannot persist the recovered credential for existing device {device_id}; the device was not revoked, but its Worker verifier has rotated, so create another recovery pairing{suffix}: {error}"
            ));
        }
        // A bootstrap resume adopts a credential already held in the local
        // store: revoking its device would strand every later rerun (#942), so
        // keep the binding and let the next run re-adopt it. A freshly minted
        // secret exists only in memory and still revokes below.
        if preserve_bootstrap_binding && enrolled.credential_persisted {
            return Err(format!(
                "first-Worker device {device_id} enrollment is incomplete at credential store: {error}; the device was not revoked and the bootstrap journal binding was kept; retry worker bootstrap on this device"
            ));
        }
        if via_relay {
            return Err(format!(
                "cannot persist the new device credential for {device_id}: {error}; {}",
                relay_local_failure_guidance(edge_origin, &device_id)
            ));
        }
        let revoked = revoke_fn(edge_origin, &device_id, &enrolled.auth).unwrap_or(false);
        return Err(format!(
            "cannot persist the new device credential; remote compensation revoked={revoked}: {error}"
        ));
    }

    match &enrolled.auth {
        crate::device_auth::DeviceAuthMaterial::Ed25519(kp) => {
            let _ = delete_secret(
                &crate::device_auth::device_ed25519_pending_key_service(&device_id),
                &account,
            );
            if recovered_existing {
                let _ = delete_secret(&keychain_service, &account);
            }
            let now = crate::device_auth::unix_now_ms();
            let _ = crate::device_auth::write_device_auth_meta(
                &paths.config_dir,
                &crate::device_auth::DeviceAuthMeta {
                    schema_version: 1,
                    device_id: device_id.clone(),
                    auth_mode: "ed25519".to_owned(),
                    public_key_b64u: Some(kp.public_key_b64u()),
                    public_key_fingerprint: Some(kp.public_key_fingerprint()),
                    public_key_bound_at_ms: Some(now),
                    updated_at_ms: now,
                },
            );
        }
        crate::device_auth::DeviceAuthMaterial::BearerSecret(_) => {
            // Switching or reconnecting to standard Bearer clears any stale Ed25519 sidecar
            // (without invoking `delete_secret` during bootstrap/recovery flows).
            crate::device_auth::remove_device_auth_meta(&paths.config_dir);
        }
        crate::device_auth::DeviceAuthMaterial::BearerAndEd25519 { ed25519, .. } => {
            let _ = delete_secret(
                &crate::device_auth::device_ed25519_pending_key_service(&device_id),
                &account,
            );
            let now = crate::device_auth::unix_now_ms();
            let _ = crate::device_auth::write_device_auth_meta(
                &paths.config_dir,
                &crate::device_auth::DeviceAuthMeta {
                    schema_version: 1,
                    device_id: device_id.clone(),
                    auth_mode: "bearer+ed25519".to_owned(),
                    public_key_b64u: Some(ed25519.public_key_b64u()),
                    public_key_fingerprint: Some(ed25519.public_key_fingerprint()),
                    public_key_bound_at_ms: Some(now),
                    updated_at_ms: now,
                },
            );
        }
    }

    // New-device enrollment failures after durable secret storage revoke the
    // newly-created remote device and remove its local credential. Existing-
    // device recovery is different: the remote identity predates this attempt,
    // so failures preserve the rotated credential and never revoke the device.
    // Any failure after the secret is durably stored must revoke the remote device
    // and delete the local Keychain credential to avoid orphans. No secret is ever
    // printed in the error.
    // Retain the previous local binding so a post-write failure can roll the
    // transaction back instead of leaving config/plist bound to a revoked device.
    if let Err(error) = config.set_edge_device_id(&device_id) {
        if recovered_existing {
            let suffix = if via_relay {
                "; delivery_state=remote_registered_local_not_ready"
            } else {
                ""
            };
            return Err(format!(
                "config device update failed after credential recovery for existing device {device_id}; the device was not revoked and the recovered credential was preserved{suffix}: {error}"
            ));
        }
        if preserve_bootstrap_binding {
            return Err(bootstrap_preservation_error(
                "config set device failed",
                &error,
                &device_id,
            ));
        }
        return Err(post_store_failure("config set device failed", &error));
    }
    let normalized_edge_origin = normalize_edge_origin(edge_origin).ok();
    let same_public_origin = previous_config
        .edge_public_origin
        .as_deref()
        .and_then(|existing| normalize_edge_origin(existing).ok())
        .is_some_and(|existing| normalized_edge_origin.as_deref() == Some(existing.as_str()));
    if let Some(upstream) = validated_link_upstream_origin.as_deref() {
        if let Err(error) = config.set_edge_link_upstream_origin(upstream) {
            if recovered_existing {
                let suffix = if via_relay {
                    "; delivery_state=remote_registered_local_not_ready"
                } else {
                    ""
                };
                return Err(format!(
                    "config link_upstream_origin update failed after credential recovery for existing device {device_id}; the device was not revoked and the recovered credential was preserved{suffix}: {error}"
                ));
            }
            if preserve_bootstrap_binding {
                return Err(bootstrap_preservation_error(
                    "config set link_upstream_origin failed",
                    &error,
                    &device_id,
                ));
            }
            return Err(post_store_failure(
                "config set link_upstream_origin failed",
                &error,
            ));
        }
    } else if !same_public_origin {
        // Switching to a different Worker whose consume response does not
        // advertise a workers.dev upstream must never inherit the prior Worker's
        // link_upstream_origin. Re-connecting to the same Worker against an old
        // Edge keeps any existing value unchanged.
        config.edge_link_upstream_origin = None;
    }
    if let Err(error) = write_config(paths, &config) {
        if recovered_existing {
            let suffix = if via_relay {
                "; delivery_state=remote_registered_local_not_ready"
            } else {
                ""
            };
            return Err(format!(
                "config write failed after credential recovery for existing device {device_id}; the device was not revoked and the recovered credential was preserved{suffix}: {error}"
            ));
        }
        if preserve_bootstrap_binding {
            return Err(bootstrap_preservation_error(
                "config update failed",
                &error,
                &device_id,
            ));
        }
        return Err(post_store_failure("config update failed", &error));
    }

    if matches!(mode, ConnectMode::Standard)
        && let Err(error) = activate(paths, recovered_existing, &device_id, &keychain_service)
    {
        if preserve_bootstrap_binding {
            return Err(format!(
                "first-Worker device {device_id} was persisted, but local activation failed: {error}; credential and config were preserved; retry worker bootstrap on this device"
            ));
        }
        if recovered_existing {
            let suffix = if via_relay {
                "; delivery_state=remote_registered_local_not_ready"
            } else {
                ""
            };
            return Err(format!(
                "existing device {device_id} credential recovery was persisted, but the local runtime could not be activated: {error}; the device was not revoked and the recovered credential/config were preserved for repair{suffix}"
            ));
        }
        // The config is durably written, but the local runtime/production Link
        // could not be made ready. Roll the whole local transaction back: exact remote
        // revoke-self (skipped when consumed via relay, which cannot reach revoke-self),
        // local Keychain deletion, best-effort atomic restore of the previous config,
        // and best-effort reconcile of the previous Link identity from that config.
        // Rollback failures are reported, never hidden, and no secret is ever printed.
        // The pairing is already consumed server-side, so it is never reusable.
        let evidence = if via_relay {
            let no_revoke = |_: &str,
                             _: &str,
                             _: &crate::device_auth::DeviceAuthMaterial|
             -> Result<bool, String> { Ok(false) };
            rollback_after_reconcile_failure(
                edge_origin,
                &device_id,
                &keychain_service,
                &account,
                &enrolled.auth,
                paths,
                &previous_config,
                &write_config,
                &no_revoke,
                &delete_secret,
                &reconcile_restore,
            )
        } else {
            rollback_after_reconcile_failure(
                edge_origin,
                &device_id,
                &keychain_service,
                &account,
                &enrolled.auth,
                paths,
                &previous_config,
                &write_config,
                &revoke_fn,
                &delete_secret,
                &reconcile_restore,
            )
        };
        let guidance = if via_relay {
            format!(
                "; {}",
                relay_local_failure_guidance(edge_origin, &device_id)
            )
        } else {
            String::new()
        };
        return Err(format!(
            "device {device_id} is paired but the local runtime could not be activated: {error}; compensation revoked={} keychain_deleted={} config_restored={} link_reconciled={} restore_error={} reconcile_error={}{guidance}",
            evidence.revoked,
            evidence.keychain_deleted,
            evidence.config_restored,
            evidence.link_reconciled,
            evidence.restore_error.as_deref().unwrap_or("none"),
            evidence.reconcile_error.as_deref().unwrap_or("none"),
        ));
    }

    Ok(worker_connect_success_json_for_mode(
        &device_id,
        &enrolled.workstation_id,
        edge_origin,
        validated_link_upstream_origin.as_deref(),
        &keychain_service,
        recovered_existing,
        enrolled.pairing_transport.as_ref(),
        mode,
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
fn worker_connect_success_json_for_mode(
    device_id: &str,
    workstation_id: &str,
    edge_origin: &str,
    link_upstream_origin: Option<&str>,
    keychain_service: &str,
    recovered_existing: bool,
    pairing_transport: Option<&PairingTransport>,
    mode: &ConnectMode,
) -> Value {
    let mut output = worker_connect_success_json(
        device_id,
        workstation_id,
        edge_origin,
        keychain_service,
        recovered_existing,
        pairing_transport,
    );
    if let Some(upstream) = link_upstream_origin
        && let Some(object) = output.as_object_mut()
    {
        object.insert(
            "link_upstream_origin".to_owned(),
            Value::String(upstream.to_owned()),
        );
    }
    if let ConnectMode::Isolated { config_dir } = mode
        && let Some(object) = output.as_object_mut()
    {
        object.insert("mode".to_owned(), Value::String("isolated".to_owned()));
        object.insert(
            "isolated_config_dir".to_owned(),
            Value::String(config_dir.display().to_string()),
        );
        object.insert("service_ready".to_owned(), Value::Bool(false));
        object.insert("link_ready".to_owned(), Value::Bool(false));
        object.insert("link_reconciled".to_owned(), Value::Bool(false));
    }
    output
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn worker_connect_success_json(
    device_id: &str,
    workstation_id: &str,
    edge_origin: &str,
    keychain_service: &str,
    recovered_existing: bool,
    pairing_transport: Option<&PairingTransport>,
) -> Value {
    let mut output = json!({
        "ok": true,
        "action": "worker_connect",
        "device_id": device_id,
        "workstation_id": workstation_id,
        "edge_origin": edge_origin,
        "keychain_service": keychain_service,
        "pairing_consumed": true,
        "recovered_existing": recovered_existing,
        "secret_printed": false,
        "service_ready": true,
        "link_ready": true,
        "link_reconciled": true,
    });
    if let Some(transport) = pairing_transport
        && let Some(object) = output.as_object_mut()
    {
        match transport {
            PairingTransport::Direct => {
                object.insert(
                    "pairing_transport".to_owned(),
                    Value::String("direct".to_owned()),
                );
            }
            PairingTransport::Relay(relay_id) => {
                object.insert(
                    "pairing_transport".to_owned(),
                    Value::String("relay".to_owned()),
                );
                object.insert(
                    "pairing_relay_id".to_owned(),
                    Value::String(relay_id.clone()),
                );
            }
        }
    }
    output
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn relay_pairing_edge_host(edge_origin: &str) -> Result<String, String> {
    let url = Url::parse(&normalize_edge_origin(edge_origin)?)
        .map_err(|error| format!("invalid Worker origin: {error}"))?;
    if url.scheme() != "https" {
        return Err("built-in pairing relay requires an https:// Worker origin".to_owned());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Worker origin is missing a hostname".to_owned())?
        .to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || host.contains("..")
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return Err("Worker origin host is not a valid bare hostname for relay pairing".to_owned());
    }
    if url.port().is_some_and(|port| port != 443)
        && !crate::link::ladder::is_loopback_or_test_host(&host)
    {
        return Err(
            "built-in pairing relay only supports standard HTTPS port 443 for Edge origins"
                .to_owned(),
        );
    }
    Ok(host)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn relay_pairing_urls(
    relay: &crate::link::ladder::RelayEndpoint,
    edge_host: &str,
) -> Result<(Url, Url), String> {
    let mut base = Url::parse(&relay.url)
        .map_err(|error| format!("invalid built-in relay URL for '{}': {error}", relay.id))?;
    match base.scheme() {
        "wss" => {
            base.set_scheme("https")
                .map_err(|_| format!("cannot convert relay URL scheme for '{}'", relay.id))?;
        }
        "https" => {}
        scheme => {
            return Err(format!(
                "built-in relay '{}' has unsupported scheme '{scheme}'",
                relay.id
            ));
        }
    }
    if !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(format!(
            "built-in relay '{}' URL must not contain credentials, query, or fragment",
            relay.id
        ));
    }
    let trimmed_path = base.path().trim_end_matches('/');
    let prefix = trimmed_path
        .strip_suffix("/v1")
        .unwrap_or(trimmed_path)
        .trim_end_matches('/')
        .to_owned();

    let mut health_url = base.clone();
    health_url.set_path(&format!("{prefix}/health"));
    health_url.set_query(None);
    health_url.set_fragment(None);

    let mut consume_url = base;
    consume_url.set_path(&format!("{prefix}/v1/pairing/{edge_host}/consume"));
    consume_url.set_query(None);
    consume_url.set_fragment(None);

    Ok((health_url, consume_url))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn read_bounded_response_bytes(response: Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    response
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read HTTP response body: {error}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("HTTP response body exceeded {max_bytes} bytes"));
    }
    Ok(bytes)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn probe_relay_health(
    client: &Client,
    health_url: &Url,
) -> Result<(), crate::worker_bootstrap::EdgePreflightError> {
    let response = client.get(health_url.clone()).send().map_err(|error| {
        crate::worker_bootstrap::EdgePreflightError {
            kind: crate::worker_bootstrap::classify_reqwest_error(&error),
            message: format!("relay health preflight failed: {error}"),
        }
    })?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(crate::worker_bootstrap::EdgePreflightError {
            kind: crate::worker_bootstrap::EdgePreflightFailureKind::HttpOrValidation,
            message: format!(
                "relay health preflight returned HTTP {}",
                response.status().as_u16()
            ),
        });
    }
    let bytes = read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES).map_err(
        |message| crate::worker_bootstrap::EdgePreflightError {
            kind: crate::worker_bootstrap::EdgePreflightFailureKind::HttpOrValidation,
            message,
        },
    )?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| {
        crate::worker_bootstrap::EdgePreflightError {
            kind: crate::worker_bootstrap::EdgePreflightFailureKind::HttpOrValidation,
            message: "relay health preflight returned non-JSON".to_owned(),
        }
    })?;
    let status_ok = payload.get("status").and_then(Value::as_str) == Some("ok");
    let service_ok = payload
        .get("service")
        .and_then(Value::as_str)
        .is_some_and(|service| service.starts_with("herdr-relay-"));
    if !status_ok || !service_ok {
        return Err(crate::worker_bootstrap::EdgePreflightError {
            kind: crate::worker_bootstrap::EdgePreflightFailureKind::HttpOrValidation,
            message: "relay health preflight did not identify a Herdr relay".to_owned(),
        });
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(crate) fn validate_workers_dev_link_upstream_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Worker link_upstream_origin must not be empty".to_owned());
    }
    let url = Url::parse(trimmed)
        .map_err(|error| format!("Worker link_upstream_origin is invalid: {error}"))?;
    if url.scheme() != "https" {
        return Err("Worker link_upstream_origin must use https://".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Worker link_upstream_origin must not include credentials".to_owned());
    }
    if url.port().is_some() {
        return Err("Worker link_upstream_origin must not include a port".to_owned());
    }
    let authority = trimmed
        .get("https://".len()..)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    if authority.contains(':') {
        return Err("Worker link_upstream_origin must not include a port".to_owned());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Worker link_upstream_origin must not include query or fragment".to_owned());
    }
    if !url.path().is_empty() && url.path() != "/" {
        return Err("Worker link_upstream_origin must not include a path".to_owned());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Worker link_upstream_origin must include a host".to_owned())?;
    let valid_host = crate::link::ladder::validate_workers_dev_host(host).map_err(|_| {
        "Worker link_upstream_origin must use a valid *.workers.dev host".to_owned()
    })?;
    Ok(format!("https://{valid_host}"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(crate) fn parse_optional_link_upstream_origin(
    payload: &Value,
) -> Result<Option<String>, String> {
    match payload.get("link_upstream_origin") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => validate_workers_dev_link_upstream_origin(raw).map(Some),
        Some(_) => Err("Worker link_upstream_origin must be a string".to_owned()),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_enrolled_credential_from_payload(
    payload: &Value,
    pairing_transport: Option<PairingTransport>,
) -> Result<EnrolledCredential, String> {
    Ok(EnrolledCredential {
        device_id: required_string(payload, "device_id")?,
        workstation_id: required_string(payload, "workstation_id")?,
        auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(required_string(
            payload,
            "device_secret",
        )?),
        recovered_existing: payload
            .get("recovered_existing")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        credential_persisted: false,
        pairing_transport,
        link_upstream_origin: parse_optional_link_upstream_origin(payload)?,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn consume_pairing_with_direct_only(
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    direct_only: bool,
) -> Result<EnrolledCredential, String> {
    if direct_only {
        let env_relay = std::env::var("HERDR_MCP_PAIRING_VIA_RELAY").is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });
        if pairing_via_relay || env_relay {
            return Err(
                "--direct-only cannot be combined with --pairing-via-relay or HERDR_MCP_PAIRING_VIA_RELAY"
                    .to_owned(),
            );
        }
        let options = crate::worker_bootstrap::PairingClientOptions::production();
        let client =
            crate::worker_bootstrap::client_for_edge_origin_for_pairing(edge_origin, &options)
                .map_err(|error| {
                    format!(
                        "direct-only Edge preflight failed (relay fallback is forbidden under --direct-only): {}",
                        error.message
                    )
                })?;
        return consume_direct_only_pairing_with_client(
            &client,
            edge_origin,
            pairing_id,
            code,
            name,
            None,
        );
    }
    consume_pairing(edge_origin, pairing_id, code, name, pairing_via_relay).map_err(|error| {
        if error.contains("direct_only_pairing_required")
            || error.contains("direct_only_public_key_required")
        {
            format!("{error}; retry with `--direct-only` on a direct path to the Edge Worker")
        } else {
            error
        }
    })
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux", target_os = "windows"),
    not(test)
))]
fn normalize_direct_only_origin(value: &str) -> Result<String, String> {
    normalize_edge_origin(value)
}

#[cfg(test)]
fn normalize_direct_only_origin(value: &str) -> Result<String, String> {
    match normalize_edge_origin(value) {
        Ok(origin) => Ok(origin),
        Err(err) => {
            let parsed = Url::parse(value.trim()).map_err(|_| err.clone())?;
            if parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && (parsed.path().is_empty() || parsed.path() == "/")
            {
                return Ok(parsed.as_str().trim_end_matches('/').to_owned());
            }
            Err(err)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn extract_direct_only_worker_context(payload: &Value) -> Result<String, String> {
    let service = payload
        .get("service")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Worker /health is missing `service` for direct-only PoP".to_owned())?;
    let edge_env = ["edgeEnv", "stage", "edge_env"]
        .into_iter()
        .find_map(|key| {
            payload
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("dev");
    Ok(format!("{service}@{edge_env}"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn fetch_direct_only_worker_context(client: &Client, edge_origin: &str) -> Result<String, String> {
    let mut url = Url::parse(&normalize_direct_only_origin(edge_origin)?)
        .map_err(|error| format!("invalid Worker origin: {error}"))?;
    url.set_path("/health");
    url.set_query(None);
    url.set_fragment(None);
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("cannot fetch Worker /health for direct-only PoP: {error}"))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(format!(
            "Worker /health returned unexpected redirect HTTP {}",
            status.as_u16()
        ));
    }
    let bytes = read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES)
        .map_err(|error| format!("cannot read Worker /health response: {error}"))?;
    if !status.is_success() {
        return Err(format!("Worker /health returned HTTP {}", status.as_u16()));
    }
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("Worker /health returned non-JSON HTTP {status}"))?;
    extract_direct_only_worker_context(&payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn consume_direct_only_pairing_with_client(
    client: &Client,
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    worker_context_override: Option<&str>,
) -> Result<EnrolledCredential, String> {
    let normalized_origin = normalize_direct_only_origin(edge_origin)?;
    let parsed_origin = Url::parse(&normalized_origin)
        .map_err(|error| format!("invalid Worker origin: {error}"))?;
    let signing_host = parsed_origin
        .host_str()
        .ok_or_else(|| "Worker origin must include a host".to_owned())?
        .to_ascii_lowercase();

    let worker_context = match worker_context_override {
        Some(ctx) => ctx.trim().to_owned(),
        None => fetch_direct_only_worker_context(client, &normalized_origin)?,
    };
    if worker_context.is_empty() {
        return Err("Worker context for direct-only PoP must not be empty".to_owned());
    }

    let keypair = crate::device_auth::Ed25519Keypair::generate()?;
    let public_key_b64u = keypair.public_key_b64u();
    let expected_fingerprint = keypair.public_key_fingerprint();
    let pop_input = crate::device_auth::build_direct_pair_pop_signing_input(
        &signing_host,
        &worker_context,
        pairing_id,
        &public_key_b64u,
    );
    let pop_signature = keypair.sign_b64u(&pop_input);

    let mut body = pairing_consume_request_body(pairing_id, code, name);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("public_key".to_owned(), Value::String(public_key_b64u));
        obj.insert("public_key_proof".to_owned(), Value::String(pop_signature));
    }
    let body_bytes = serde_json::to_vec(&body)
        .map_err(|error| format!("cannot encode direct-only pairing consume request: {error}"))?;
    if body_bytes.len() > PAIRING_CONSUME_MAX_REQUEST_BYTES {
        return Err(format!(
            "pairing consume request exceeds {PAIRING_CONSUME_MAX_REQUEST_BYTES} bytes (delivery_state=not_sent)"
        ));
    }

    let mut consume_url = parsed_origin;
    consume_url.set_path("/devices/pairings/consume");
    consume_url.set_query(None);
    consume_url.set_fragment(None);
    let response = client
        .post(consume_url)
        .header(CONTENT_TYPE, "application/json")
        .body(body_bytes)
        .send()
        .map_err(|error| format!("cannot consume direct-only device pairing: {error}"))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(format!(
            "direct-only device pairing consumption returned unexpected redirect HTTP {}",
            status.as_u16()
        ));
    }
    let bytes = read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES)
        .map_err(|error| format!("cannot read direct-only pairing response: {error}"))?;
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("direct-only device pairing returned non-JSON HTTP {status}"))?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let code_label = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("remote_error");
        return Err(format!(
            "direct-only device pairing consumption failed with HTTP {status} code={code_label}"
        ));
    }

    if payload
        .get("credential_id")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "direct-only pairing response unexpectedly included credential_id; refusing enrollment"
                .to_owned(),
        );
    }
    if payload
        .get("device_secret")
        .is_some_and(|value| !value.is_null())
    {
        return Err(
            "direct-only pairing response unexpectedly included device_secret; refusing enrollment"
                .to_owned(),
        );
    }
    if payload.get("public_key_bound").and_then(Value::as_bool) != Some(true) {
        return Err(
            "direct-only pairing response did not confirm public_key_bound=true".to_owned(),
        );
    }
    if payload.get("transport_policy").and_then(Value::as_str) != Some("direct_only") {
        return Err(
            "direct-only pairing response did not confirm transport_policy=direct_only".to_owned(),
        );
    }
    let remote_fingerprint = payload
        .get("public_key_fingerprint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "direct-only pairing response is missing public_key_fingerprint".to_owned()
        })?;
    if !crate::device_auth::constant_time_str_eq(remote_fingerprint, &expected_fingerprint) {
        return Err(
            "direct-only pairing response public_key_fingerprint does not match local keypair"
                .to_owned(),
        );
    }

    Ok(EnrolledCredential {
        device_id: required_string(&payload, "device_id")?,
        workstation_id: required_string(&payload, "workstation_id")?,
        auth: crate::device_auth::DeviceAuthMaterial::Ed25519(keypair),
        recovered_existing: payload
            .get("recovered_existing")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        credential_persisted: false,
        pairing_transport: Some(PairingTransport::Direct),
        link_upstream_origin: parse_optional_link_upstream_origin(&payload)?,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn consume_pairing_legacy_with_client(
    client: &Client,
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
) -> Result<EnrolledCredential, String> {
    let response = client
        .post(endpoint(edge_origin, "/devices/pairings/consume")?)
        .header(CONTENT_TYPE, "application/json")
        .json(&pairing_consume_request_body(pairing_id, code, name))
        .send()
        .map_err(|error| format!("cannot consume device pairing: {error}"))?;
    let payload = parse_json_response(response, "device pairing consumption")?;
    parse_enrolled_credential_from_payload(&payload, None)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn consume_pairing(
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
) -> Result<EnrolledCredential, String> {
    if !pairing_via_relay {
        let client = client_for_origin(edge_origin)?;
        return consume_pairing_legacy_with_client(&client, edge_origin, pairing_id, code, name);
    }
    let options = crate::worker_bootstrap::PairingClientOptions::production();
    let relays = crate::link::ladder::default_embedded_relays();
    consume_pairing_with_options(edge_origin, pairing_id, code, name, true, &options, &relays)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn consume_pairing_with_options(
    edge_origin: &str,
    pairing_id: &str,
    code: &str,
    name: Option<&str>,
    pairing_via_relay: bool,
    options: &crate::worker_bootstrap::PairingClientOptions,
    relays: &[crate::link::ladder::RelayEndpoint],
) -> Result<EnrolledCredential, String> {
    if !pairing_via_relay {
        #[cfg(test)]
        let client =
            crate::worker_bootstrap::client_for_edge_origin_for_test(edge_origin, options)?;
        #[cfg(not(test))]
        let client = client_for_origin(edge_origin)?;
        return consume_pairing_legacy_with_client(&client, edge_origin, pairing_id, code, name);
    }

    let body_bytes = serde_json::to_vec(&pairing_consume_request_body(pairing_id, code, name))
        .map_err(|error| format!("cannot encode pairing consume request: {error}"))?;
    if body_bytes.len() > PAIRING_CONSUME_MAX_REQUEST_BYTES {
        return Err(format!(
            "pairing consume request exceeds {PAIRING_CONSUME_MAX_REQUEST_BYTES} bytes (delivery_state=not_sent)"
        ));
    }

    match crate::worker_bootstrap::client_for_edge_origin_for_pairing(edge_origin, options) {
        Ok(direct_client) => {
            let url = endpoint(edge_origin, "/devices/pairings/consume")?;
            let response = direct_client
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes)
                .send()
                .map_err(|error| {
                    if crate::worker_bootstrap::classify_reqwest_error(&error)
                        == crate::worker_bootstrap::EdgePreflightFailureKind::UnreachableBeforeSend
                    {
                        format!(
                            "cannot consume device pairing (delivery_state=not_sent; pairing code was not transmitted to Edge): {error}"
                        )
                    } else {
                        pairing_consume_unknown_error(
                            edge_origin,
                            None,
                            &format!("transport failure after sending consume request: {error}"),
                        )
                    }
                })?;
            let status = response.status();
            let bytes =
                read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES)
                    .map_err(|error| pairing_consume_unknown_error(edge_origin, None, &error))?;
            let payload = serde_json::from_slice::<Value>(&bytes).ok();
            if status.is_success() {
                let Some(payload) =
                    payload.filter(|value| value.get("ok").and_then(Value::as_bool) == Some(true))
                else {
                    return Err(pairing_consume_unknown_error(
                        edge_origin,
                        None,
                        &format!(
                            "HTTP {} returned malformed pairing response",
                            status.as_u16()
                        ),
                    ));
                };
                return parse_enrolled_credential_from_payload(
                    &payload,
                    Some(PairingTransport::Direct),
                )
                .map_err(|error| pairing_consume_unknown_error(edge_origin, None, &error));
            }
            if status.is_redirection() {
                return Err(pairing_consume_unknown_error(
                    edge_origin,
                    None,
                    &format!("unexpected HTTP redirect {}", status.as_u16()),
                ));
            }
            let code_label = payload
                .as_ref()
                .and_then(|value| value.get("code"))
                .and_then(Value::as_str);
            if status.is_server_error() && code_label.is_none() {
                return Err(pairing_consume_unknown_error(
                    edge_origin,
                    None,
                    &format!("HTTP {} returned no structured error", status.as_u16()),
                ));
            }
            Err(format!(
                "device pairing consumption failed with HTTP {status} code={}",
                code_label.unwrap_or("remote_error")
            ))
        }
        Err(preflight_error) => {
            if preflight_error.kind
                != crate::worker_bootstrap::EdgePreflightFailureKind::UnreachableBeforeSend
            {
                return Err(format!(
                    "direct Edge preflight failed and built-in relay fallback is forbidden for this error (delivery_state=not_sent; pairing code was not sent): {}",
                    preflight_error.message
                ));
            }

            let edge_host = relay_pairing_edge_host(edge_origin).map_err(|error| {
                format!("{error} (delivery_state=not_sent; pairing code was not sent)")
            })?;

            // Secret-free preflight across built-in relays in default_embedded_relays order.
            // Only after one relay passes health preflight do we send ONE consume POST total.
            let mut selected: Option<(String, Client, Url)> = None;
            let mut relay_errors: Vec<String> = Vec::new();
            for relay in relays.iter().filter(|relay| relay.enabled) {
                let (health_url, consume_url) = match relay_pairing_urls(relay, &edge_host) {
                    Ok(urls) => urls,
                    Err(error) => {
                        relay_errors.push(format!("{}: {error}", relay.id));
                        continue;
                    }
                };
                let relay_client = crate::worker_bootstrap::build_pairing_http_client(options)
                    .map_err(|error| {
                        format!("{error} (delivery_state=not_sent; pairing code was not sent)")
                    })?;
                match probe_relay_health(&relay_client, &health_url) {
                    Ok(()) => {
                        selected = Some((relay.id.clone(), relay_client, consume_url));
                        break;
                    }
                    Err(error)
                        if error.kind
                            == crate::worker_bootstrap::EdgePreflightFailureKind::TlsFailure =>
                    {
                        return Err(format!(
                            "built-in pairing relay '{}' failed TLS verification during preflight (delivery_state=not_sent; pairing code was not sent): {}",
                            relay.id, error.message
                        ));
                    }
                    Err(error) => {
                        relay_errors.push(format!("{}: {}", relay.id, error.message));
                    }
                }
            }

            let Some((relay_id, relay_client, consume_url)) = selected else {
                let detail = if relay_errors.is_empty() {
                    "no enabled built-in relays configured".to_owned()
                } else {
                    relay_errors.join("; ")
                };
                return Err(format!(
                    "direct Edge path is unreachable ({}) and no built-in pairing relay passed preflight (delivery_state=not_sent; pairing code was not sent): {detail}",
                    preflight_error.message
                ));
            };

            let response = relay_client
                .post(consume_url)
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes)
                .send()
                .map_err(|error| {
                    if crate::worker_bootstrap::classify_reqwest_error(&error)
                        == crate::worker_bootstrap::EdgePreflightFailureKind::UnreachableBeforeSend
                    {
                        format!(
                            "built-in pairing relay '{relay_id}' became unreachable before sending (delivery_state=not_sent; pairing code was not sent): {error}"
                        )
                    } else {
                        pairing_consume_unknown_error(
                            edge_origin,
                            Some(&relay_id),
                            &format!("transport failure after sending consume request to relay: {error}"),
                        )
                    }
                })?;

            let status = response.status();
            let has_relay_header = response
                .headers()
                .get(RELAY_PAIRING_PATH_HEADER)
                .and_then(|value| value.to_str().ok())
                == Some(RELAY_PAIRING_PATH_VALUE);
            let bytes = read_bounded_response_bytes(response, PAIRING_CONSUME_MAX_RESPONSE_BYTES)
                .map_err(|error| {
                pairing_consume_unknown_error(edge_origin, Some(&relay_id), &error)
            })?;
            let payload = serde_json::from_slice::<Value>(&bytes).ok();
            let code_label = payload
                .as_ref()
                .and_then(|value| value.get("code"))
                .and_then(Value::as_str);
            let delivery_state = payload
                .as_ref()
                .and_then(|value| value.get("delivery_state"))
                .and_then(Value::as_str);

            if status.is_success() {
                if !has_relay_header {
                    return Err(pairing_consume_unknown_error(
                        edge_origin,
                        Some(&relay_id),
                        "HTTP 2xx missing x-herdr-relay-path: pairing.v1 header",
                    ));
                }
                let Some(payload) =
                    payload.filter(|value| value.get("ok").and_then(Value::as_bool) == Some(true))
                else {
                    return Err(pairing_consume_unknown_error(
                        edge_origin,
                        Some(&relay_id),
                        &format!(
                            "HTTP {} returned malformed pairing response",
                            status.as_u16()
                        ),
                    ));
                };
                return parse_enrolled_credential_from_payload(
                    &payload,
                    Some(PairingTransport::Relay(relay_id.clone())),
                )
                .map_err(|error| {
                    pairing_consume_unknown_error(edge_origin, Some(&relay_id), &error)
                });
            }

            if status == reqwest::StatusCode::FORBIDDEN
                && code_label == Some("pairing_upstream_not_allowed")
            {
                return Err(format!(
                    "built-in pairing relay '{relay_id}' rejected Edge host '{edge_host}' (HTTP 403 code=pairing_upstream_not_allowed; delivery_state=not_sent; pairing code was not forwarded to Edge)"
                ));
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                && (code_label == Some("pairing_rate_limited")
                    || delivery_state == Some("not_delivered"))
            {
                return Err(format!(
                    "built-in pairing relay '{relay_id}' rate-limited the pairing request (HTTP 429 code={}; delivery_state=not_sent; pairing code was not forwarded to Edge)",
                    code_label.unwrap_or("pairing_rate_limited")
                ));
            }
            if status == reqwest::StatusCode::BAD_GATEWAY
                && has_relay_header
                && code_label == Some("relay_upstream_unreachable")
                && delivery_state == Some("not_delivered")
            {
                return Err(format!(
                    "built-in pairing relay '{relay_id}' could not connect to Edge before sending (HTTP 502 code=relay_upstream_unreachable; delivery_state=not_sent; pairing code was not delivered to Edge)"
                ));
            }
            if status == reqwest::StatusCode::GATEWAY_TIMEOUT
                || code_label == Some("relay_upstream_unknown")
                || delivery_state == Some("unknown")
            {
                return Err(pairing_consume_unknown_error(
                    edge_origin,
                    Some(&relay_id),
                    &format!(
                        "HTTP {} code={}",
                        status.as_u16(),
                        code_label.unwrap_or("relay_upstream_unknown")
                    ),
                ));
            }
            if status.is_server_error() || status.is_redirection() {
                return Err(pairing_consume_unknown_error(
                    edge_origin,
                    Some(&relay_id),
                    &format!(
                        "HTTP {} code={}",
                        status.as_u16(),
                        code_label.unwrap_or("relay_gateway_error")
                    ),
                ));
            }
            if !has_relay_header && matches!(status.as_u16(), 404 | 405) {
                return Err(format!(
                    "built-in pairing relay '{relay_id}' does not expose the pairing route (HTTP {}; delivery_state=not_sent; pairing code was not forwarded to Edge)",
                    status.as_u16()
                ));
            }
            Err(format!(
                "device pairing consumption failed via relay '{relay_id}' with HTTP {status} code={}",
                code_label.unwrap_or("remote_error")
            ))
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn revoke_self(
    edge_origin: &str,
    workstation_id: &str,
    auth: &crate::device_auth::DeviceAuthMaterial,
) -> Result<bool, String> {
    let client = client_for_origin(edge_origin)?;
    let url = endpoint(edge_origin, "/devices/revoke-self")?;
    let req = client
        .post(url)
        .json(&json!({ "workstation_id": workstation_id }));
    let response = crate::device_auth::send_blocking_device_request(
        &client,
        req,
        auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(workstation_id),
            json_content_type: true,
        },
        crate::device_auth::DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
    )
    .map_err(|error| format!("cannot compensate failed device pairing: {error}"))?;
    Ok(response.status.is_success())
}

#[cfg(target_os = "macos")]
fn resolve_fleet_link_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    prefer_fleet_admin_identity(resolve_enrolled_device_identity(paths, config), || {
        resolve_owner_link_identity(paths, config)
    })
}

#[cfg(target_os = "linux")]
fn resolve_fleet_link_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    resolve_enrolled_device_identity(paths, config)
}

#[cfg(any(target_os = "macos", test))]
fn prefer_fleet_admin_identity<T, F>(enrolled: Result<T, String>, owner: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    match enrolled {
        Ok(identity) => Ok(identity),
        Err(enrolled_error) => owner().map_err(|owner_error| {
            format!(
                "fleet administration identity unavailable: enrolled-device path failed: {enrolled_error}; production Link fallback failed: {owner_error}"
            )
        }),
    }
}

#[cfg(target_os = "macos")]
fn resolve_owner_link_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    if paths.instance.is_named() {
        return resolve_enrolled_device_identity(paths, config);
    }
    let home = env::var_os("HOME").ok_or("HOME is required to locate the production Link plist")?;
    resolve_default_owner_identity(
        Path::new(&home),
        paths,
        config,
        crate::device_auth::DeviceCredentialStore::load_default,
    )
}

#[cfg(target_os = "macos")]
fn resolve_default_owner_identity(
    home: &Path,
    paths: &RuntimePaths,
    config: &Config,
    load: impl FnOnce(&str, &str) -> Result<crate::device_auth::DeviceAuthMaterial, String>,
) -> Result<FleetLinkIdentity, String> {
    if let Some(host) = crate::service_manager::single_host_link_overrides(home, paths) {
        // A migrated host may carry explicit Link settings. Never blend them
        // with a different enrollment or recover missing fields from a sidecar.
        let (device, service, origin) = resolve_fleet_link_fields(config, None)?;
        let upstream = config.link_upstream_origin().unwrap_or(&origin);
        let field = |key: &str| host.get(key).map(|s| s.trim()).filter(|s| !s.is_empty());
        let public = field("HERDR_PUBLIC_ORIGIN")
            .map(normalize_edge_origin)
            .transpose()?;
        let link = field("HERDR_LINK_UPSTREAM_ORIGIN")
            .map(normalize_edge_origin)
            .transpose()?;
        let ws = field("HERDR_EDGE_URL")
            .map(origin_from_ws_url)
            .transpose()?;
        if field("HERDR_WORKSTATION_ID").is_some_and(|id| id != device)
            || field("HERDR_LINK_KEYCHAIN_SERVICE").is_some_and(|name| name != service)
            || public.is_some_and(|url| url != origin)
            || link.is_some_and(|url| url != upstream)
            || ws.is_some_and(|url| url != upstream && url != origin)
            || production_link_environment_in(home)?.is_some()
        {
            return Err("single-host Link identity conflicts with local enrollment".to_owned());
        }
        let identity = load_enrolled_device_identity((device, service, origin), load)?;
        if identity.auth.is_empty_or_whitespace() {
            return Err("single-host device credential is empty".to_owned());
        }
        return Ok(identity);
    }
    let plist_env = production_link_environment_in(home)?
        .ok_or_else(|| "owner authority requires the production Herdr Link identity".to_owned())?;
    let (workstation_id, credential_service, edge_origin) =
        resolve_owner_link_fields(config, &plist_env)?;
    let account = current_account()?;
    let auth = load(&credential_service, &account)
        .map_err(|error| format!("owner credential is unavailable: {error}"))?;
    Ok(FleetLinkIdentity {
        edge_origin,
        workstation_id,
        auth,
    })
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn resolve_owner_link_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    // Linux has no macOS LaunchAgent owner tuple to recover locally. Present
    // the exact enrolled-device identity and let Edge's DEFAULT_WORKSTATION_ID
    // gate decide whether this device is the configured owner.
    resolve_enrolled_device_identity(paths, config)
}

#[cfg(target_os = "macos")]
fn resolve_enrolled_device_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    // A current enrolled device has both the canonical device id and Edge
    // origin in config, so it must not depend on a LaunchAgent plist merely to
    // create another short-lived pairing. Older installs may still need the
    // production Link environment as a compatibility fallback.
    let needs_legacy_link_fallback = !paths.instance.is_named()
        && (config.edge_device_id.is_none() || config.edge_public_origin.is_none());
    let plist_env = if needs_legacy_link_fallback {
        production_link_environment_if_present()?
    } else {
        None
    };
    let fields = resolve_fleet_link_fields(config, plist_env.as_ref())?;
    load_enrolled_device_identity(
        fields,
        crate::device_auth::DeviceCredentialStore::load_default,
    )
}

#[cfg(target_os = "macos")]
fn load_enrolled_device_identity(
    (workstation_id, credential_service, edge_origin): (String, String, String),
    load: impl FnOnce(&str, &str) -> Result<crate::device_auth::DeviceAuthMaterial, String>,
) -> Result<FleetLinkIdentity, String> {
    let account = current_account()?;
    let auth = load(&credential_service, &account).map_err(|error| {
        enrolled_device_required_error(&format!(
            "the enrolled device credential is unavailable: {error}"
        ))
    })?;
    Ok(FleetLinkIdentity {
        edge_origin,
        workstation_id,
        auth,
    })
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn resolve_enrolled_device_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    let (workstation_id, credential_service, edge_origin) =
        resolve_fleet_link_fields(config, None)?;
    let account = current_account()?;
    let auth =
        crate::device_auth::DeviceCredentialStore::load_default(&credential_service, &account)
            .map_err(|error| {
                enrolled_device_required_error(&format!(
                    "the enrolled device credential is unavailable: {error}"
                ))
            })?;
    let _ = paths;
    Ok(FleetLinkIdentity {
        edge_origin,
        workstation_id,
        auth,
    })
}

#[cfg(target_os = "windows")]
fn resolve_fleet_link_identity(
    paths: &RuntimePaths,
    config: &Config,
) -> Result<FleetLinkIdentity, String> {
    let (workstation_id, credential_service, edge_origin) =
        resolve_fleet_link_fields(config, None)?;
    let account = current_account()?;
    let auth =
        crate::device_auth::DeviceCredentialStore::load_default(&credential_service, &account)
            .map_err(|error| {
                enrolled_device_required_error(&format!(
                    "the enrolled device credential is unavailable: {error}"
                ))
            })?;
    let _ = paths;
    Ok(FleetLinkIdentity {
        edge_origin,
        workstation_id,
        auth,
    })
}

#[cfg(target_os = "macos")]
fn production_link_environment_if_present()
-> Result<Option<std::collections::BTreeMap<String, String>>, String> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is required to locate the production Link plist".to_owned())?;
    production_link_environment_in(&home)
}

#[cfg(target_os = "macos")]
fn production_link_environment_in(
    home: &Path,
) -> Result<Option<std::collections::BTreeMap<String, String>>, String> {
    let path = crate::link::ownership::launch_agent_plist_path(home, LINK_PROD_LABEL);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect production Link plist {}: {error}",
                path.display()
            ));
        }
    }
    let root = plist::Value::from_file(&path).map_err(|error| {
        format!(
            "cannot read production Link plist {}: {error}",
            path.display()
        )
    })?;
    let env_dict = root
        .as_dictionary()
        .and_then(|dict| dict.get("EnvironmentVariables"))
        .and_then(plist::Value::as_dictionary)
        .ok_or_else(|| "production Link plist has no EnvironmentVariables".to_owned())?;
    Ok(Some(
        env_dict
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_string()
                    .map(|value| (key.clone(), value.to_owned()))
            })
            .collect(),
    ))
}

/// Identity a pre-1.0 installation may keep only in its production Link
/// environment. Early 0.4.x installs were deployed from the wrangler user
/// template, never enrolled a device id, and recorded the Edge origin only as
/// the Link's `HERDR_EDGE_URL`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ProductionLinkIdentity {
    pub(crate) workstation_id: Option<String>,
    pub(crate) edge_origin: Option<String>,
}

/// Read-only view of the owned production Link identity. `Ok(None)` when no
/// production Link is installed (or on platforms without a launchd Link).
pub(crate) fn production_link_identity() -> Result<Option<ProductionLinkIdentity>, String> {
    #[cfg(target_os = "macos")]
    {
        let Some(env) = production_link_environment_if_present()? else {
            return Ok(None);
        };
        production_link_identity_from_env(&env).map(Some)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn production_link_identity_from_env(
    env: &std::collections::BTreeMap<String, String>,
) -> Result<ProductionLinkIdentity, String> {
    let workstation_id = env
        .get("HERDR_WORKSTATION_ID")
        .map(|value| value.trim())
        .filter(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        })
        .map(ToOwned::to_owned);
    let edge_origin = match env.get("HERDR_EDGE_URL") {
        Some(url) => Some(origin_from_ws_url(url)?),
        None => None,
    };
    Ok(ProductionLinkIdentity {
        workstation_id,
        edge_origin,
    })
}

#[cfg(any(target_os = "macos", test))]
fn resolve_owner_link_fields(
    config: &Config,
    plist_env: &std::collections::BTreeMap<String, String>,
) -> Result<(String, String, String), String> {
    let workstation_id = plist_env
        .get("HERDR_WORKSTATION_ID")
        .map(|value| value.trim())
        .filter(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| "production Herdr Link has no valid owner workstation identity".to_owned())?
        .to_owned();
    let credential_service = plist_env
        .get("HERDR_LINK_KEYCHAIN_SERVICE")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "production Herdr Link has no credential service".to_owned())?;
    let device_credential_service = config.edge_link_keychain_service();
    let uses_matching_device_credential = config.edge_device_id.as_deref()
        == Some(workstation_id.as_str())
        && device_credential_service.as_deref() == Some(credential_service);
    if credential_service != LEGACY_LINK_KEYCHAIN_SERVICE && !uses_matching_device_credential {
        return Err(
            "production Herdr Link does not use the stable owner credential service".to_owned(),
        );
    }
    let edge_origin = match config.edge_public_origin.clone() {
        Some(origin) => normalize_edge_origin(&origin)?,
        None => {
            let edge_url = plist_env.get("HERDR_EDGE_URL").ok_or_else(|| {
                "production Herdr Link has no Edge origin for owner authority".to_owned()
            })?;
            origin_from_ws_url(edge_url)?
        }
    };
    Ok((workstation_id, credential_service.to_owned(), edge_origin))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn enrolled_device_required_error(reason: &str) -> String {
    format!(
        "This fleet operation requires credentials for a device already enrolled in the target Herdr Worker; {reason}. \
Herdr devices enrolled in the same Worker have no owner/member hierarchy for fleet administration. \
On a new computer joining an existing fleet, use `herdr-mcp worker connect <pairing-address>` with a pairing created by any enrolled device or an explicitly approved WebChat. \
If this is the first Herdr device, complete the first-Worker Cloudflare bootstrap before using pairing or Connector administration."
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn resolve_fleet_link_fields(
    config: &Config,
    plist_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<(String, String, String), String> {
    let workstation_id = config
        .edge_device_id
        .clone()
        .or_else(|| plist_env.and_then(|env| env.get("HERDR_WORKSTATION_ID").cloned()))
        .ok_or_else(|| {
            enrolled_device_required_error("no enrolled device identity is present on this machine")
        })?;
    let keychain_service = config
        .edge_link_keychain_service()
        .or_else(|| plist_env.and_then(|env| env.get("HERDR_LINK_KEYCHAIN_SERVICE").cloned()))
        .unwrap_or_else(|| LEGACY_LINK_KEYCHAIN_SERVICE.to_owned());
    let edge_origin = match config.edge_public_origin.clone() {
        Some(origin) => normalize_edge_origin(&origin)?,
        None => {
            let edge_url = plist_env
                .and_then(|env| env.get("HERDR_EDGE_URL"))
                .ok_or_else(|| {
                    enrolled_device_required_error(
                        "no existing fleet Cloudflare/Edge origin is present on this machine",
                    )
                })?;
            origin_from_ws_url(edge_url)?
        }
    };
    Ok((workstation_id, keychain_service, edge_origin))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn write_config_atomic(paths: &RuntimePaths, config: &Config) -> Result<(), String> {
    fs::create_dir_all(&paths.config_dir).map_err(|error| {
        format!(
            "cannot create config directory {}: {error}",
            paths.config_dir.display()
        )
    })?;
    let temp = paths
        .config_file
        .with_extension(format!("json.tmp-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temp)
        .map_err(|error| format!("cannot create temporary config {}: {error}", temp.display()))?;
    file.write_all(config.render().as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            format!(
                "cannot persist temporary config {}: {error}",
                temp.display()
            )
        })?;
    fs::rename(&temp, &paths.config_file).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!(
            "cannot replace config {}: {error}",
            paths.config_file.display()
        )
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SemanticProxyCapabilities {
    pub chat: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn semantic_proxy_capabilities() -> SemanticProxyCapabilities {
    let Ok(paths) = RuntimePaths::discover() else {
        return SemanticProxyCapabilities::default();
    };
    let Ok(config) = Config::load_for_instance(&paths.config_file, &paths.instance) else {
        return SemanticProxyCapabilities::default();
    };
    if config.link_upstream_origin().is_none() || config.edge_device_id.is_none() {
        return SemanticProxyCapabilities::default();
    }
    let Ok(identity) = resolve_enrolled_device_identity(&paths, &config) else {
        return SemanticProxyCapabilities::default();
    };
    let Ok(client) = client_for_origin(&identity.edge_origin) else {
        return SemanticProxyCapabilities::default();
    };
    let Ok(url) = endpoint(&identity.edge_origin, "/semantic/status") else {
        return SemanticProxyCapabilities::default();
    };
    let request = client.get(url).timeout(std::time::Duration::from_secs(2));
    let Ok(response) = send_identity_request(&client, &identity, request, false) else {
        return SemanticProxyCapabilities::default();
    };
    if !response.status.is_success() {
        return SemanticProxyCapabilities::default();
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&response.body) else {
        return SemanticProxyCapabilities::default();
    };
    SemanticProxyCapabilities {
        chat: payload
            .get("chat_available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(crate) fn semantic_proxy_capabilities() -> SemanticProxyCapabilities {
    SemanticProxyCapabilities::default()
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn semantic_proxy_chat_request(
    payload: &Value,
    timeout: std::time::Duration,
) -> Result<Value, String> {
    semantic_proxy_request_to("/semantic/chat", payload, timeout, |payload| {
        // A null model is optional metadata, never a reason to reject usable content.
        payload
            .get("model")
            .is_some_and(|model| model.is_null() || model.as_str().is_some())
            && payload.get("content").and_then(Value::as_str).is_some()
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn semantic_proxy_request_to(
    path: &str,
    payload: &Value,
    timeout: std::time::Duration,
    valid_response: impl FnOnce(&Value) -> bool,
) -> Result<Value, String> {
    let paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    let identity = resolve_enrolled_device_identity(&paths, &config)?;
    let client = client_for_origin(&identity.edge_origin)?;
    let url = endpoint(&identity.edge_origin, path)?;
    let body_bytes = serde_json::to_vec(payload)
        .map_err(|error| format!("cannot encode semantic proxy request: {error}"))?;
    let request = client.post(url).timeout(timeout).body(body_bytes);
    let response = send_identity_request(&client, &identity, request, true).map_err(|error| {
        if error.contains("timed out") {
            format!("edge_proxy_timeout: {error}")
        } else {
            format!("semantic proxy request failed: {error}")
        }
    })?;
    let status = response.status;
    let payload: Value = serde_json::from_slice(&response.body)
        .map_err(|_| format!("semantic proxy returned non-JSON HTTP {status}"))?;
    if !status.is_success() {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("semantic_proxy_error");
        return Err(format!(
            "semantic proxy failed with HTTP {status} code={code}"
        ));
    }
    if !valid_response(&payload) {
        return Err("semantic proxy returned an invalid response".to_owned());
    }
    Ok(payload)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(crate) fn semantic_proxy_chat_request(
    _payload: &Value,
    _timeout: std::time::Duration,
) -> Result<Value, String> {
    Err("semantic proxy is unsupported on this platform".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn client_for_origin(edge_origin: &str) -> Result<Client, String> {
    crate::worker_bootstrap::client_for_edge_origin(edge_origin)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn send_identity_request(
    client: &Client,
    identity: &FleetLinkIdentity,
    request: reqwest::blocking::RequestBuilder,
    json_content_type: bool,
) -> Result<crate::device_auth::DeviceHttpResponse, String> {
    crate::device_auth::send_blocking_device_request(
        client,
        request,
        &identity.auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&identity.workstation_id),
            json_content_type,
        },
        crate::device_auth::DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn send_identity_get(
    client: &Client,
    identity: &FleetLinkIdentity,
    url: Url,
) -> Result<crate::device_auth::DeviceHttpResponse, String> {
    send_identity_request(client, identity, client.get(url), false)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn send_identity_post(
    client: &Client,
    identity: &FleetLinkIdentity,
    url: Url,
    body_json: &Value,
) -> Result<crate::device_auth::DeviceHttpResponse, String> {
    let body_bytes = serde_json::to_vec(body_json)
        .map_err(|error| format!("cannot encode device request body: {error}"))?;
    let request = client.post(url).body(body_bytes);
    send_identity_request(client, identity, request, true)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_device_json_response(
    response: crate::device_auth::DeviceHttpResponse,
    operation: &str,
) -> Result<Value, String> {
    let status = response.status;
    let payload: Value = serde_json::from_slice(&response.body)
        .map_err(|_| format!("{operation} returned non-JSON HTTP {status}"))?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("remote_error");
        return Err(format!("{operation} failed with HTTP {status} code={code}"));
    }
    Ok(payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn parse_json_response(response: Response, operation: &str) -> Result<Value, String> {
    let status = response.status();
    let payload: Value = response
        .json()
        .map_err(|_| format!("{operation} returned non-JSON HTTP {status}"))?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = payload
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("remote_error");
        return Err(format!("{operation} failed with HTTP {status} code={code}"));
    }
    Ok(payload)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn endpoint(origin: &str, path: &str) -> Result<Url, String> {
    let mut url = Url::parse(&normalize_edge_origin(origin)?)
        .map_err(|error| format!("invalid Worker origin: {error}"))?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn normalize_edge_origin(value: &str) -> Result<String, String> {
    let mut config = Config::default();
    config.set_edge_public_origin(value)?;
    config
        .edge_public_origin
        .ok_or_else(|| "Worker origin is missing".to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn origin_from_ws_url(value: &str) -> Result<String, String> {
    let mut url =
        Url::parse(value).map_err(|error| format!("invalid production Link URL: {error}"))?;
    let scheme = match url.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => return Err(format!("unsupported production Link scheme {other}")),
    };
    url.set_scheme(scheme)
        .map_err(|_| "cannot normalize production Link origin".to_owned())?;
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    normalize_edge_origin(url.as_str())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn required_string(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .map(str::to_owned)
        .ok_or_else(|| format!("Worker response is missing {key}"))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_pairing_id(value: &str) -> Result<(), String> {
    if !value.starts_with("pair_") {
        return Err("pairing id must be pair_ followed by 64 lowercase hex characters".to_owned());
    }
    let hex = &value[5..];
    if hex.len() != 64 || !hex.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f')) {
        return Err("pairing id must be pair_ followed by 64 lowercase hex characters".to_owned());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const INVALID_PAIRING_CODE_ERROR: &str = "pairing code must be exactly six decimal digits";

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_pairing_code(value: &str) -> Result<(), String> {
    if value.len() == 6 && value.chars().all(|ch| ch.is_ascii_digit()) {
        Ok(())
    } else {
        Err(INVALID_PAIRING_CODE_ERROR.to_owned())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn normalize_pairing_code_input(raw: &str) -> Result<String, String> {
    const BRACKETED_PASTE_START: &str = "\x1b[200~";
    const BRACKETED_PASTE_END: &str = "\x1b[201~";

    let mut normalized = String::with_capacity(6);
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(BRACKETED_PASTE_START) {
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix(BRACKETED_PASTE_END) {
            rest = after;
            continue;
        }
        let mut chars = rest.chars();
        let Some(ch) = chars.next() else {
            break;
        };
        rest = chars.as_str();
        if ch.is_ascii_whitespace() || matches!(ch, '\u{00A0}' | '\u{3000}') {
            continue;
        }
        let digit = match ch {
            '0'..='9' => ch,
            '\u{FF10}'..='\u{FF19}' => {
                let offset = (ch as u32 - '\u{FF10}' as u32) as u8;
                char::from(b'0' + offset)
            }
            _ => return Err(INVALID_PAIRING_CODE_ERROR.to_owned()),
        };
        if normalized.len() >= 6 {
            return Err(INVALID_PAIRING_CODE_ERROR.to_owned());
        }
        normalized.push(digit);
    }
    validate_pairing_code(&normalized)?;
    Ok(normalized)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn format_pairing_code(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pairing_address(value: &str) -> Result<(String, String), String> {
    let url = Url::parse(value).map_err(|_| "pairing address must be a valid URL".to_owned())?;
    if url.scheme() != "https" {
        return Err("pairing address must use https://".to_owned());
    }
    if url.host_str().is_none() {
        return Err("pairing address must include a host".to_owned());
    }
    if url.path() != "/pair" {
        return Err("pairing address must point at the /pair path".to_owned());
    }
    if url.query().is_some() {
        return Err("pairing address must not include a query string".to_owned());
    }
    let pairing_id = url.fragment().ok_or_else(|| {
        "pairing address must include a pairing id in the URL fragment".to_owned()
    })?;
    validate_pairing_id(pairing_id)?;
    let mut origin_url = url.clone();
    origin_url.set_path("");
    origin_url.set_query(None);
    origin_url.set_fragment(None);
    let origin = normalize_edge_origin(origin_url.as_str())?;
    Ok((origin, pairing_id.to_owned()))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_pairing_address_from<R: BufRead>(reader: &mut R) -> Result<String, String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|error| format!("cannot read pairing address from stdin: {error}"))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("pairing address is required on the first line of stdin".to_owned());
    }
    let _ = parse_pairing_address(trimmed)?;
    Ok(trimmed.to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_pairing_code_from<R: BufRead>(reader: &mut R) -> Result<String, String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|error| format!("cannot read pairing code: {error}"))?;
    normalize_pairing_code_input(&line)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn read_pairing_code_tty(language: Locale) -> Result<String, String> {
    use std::io::IsTerminal;
    let stdin = io::stdin();
    if stdin.is_terminal() {
        // The six-digit value is a short-lived verification code, not a
        // password. Keep it out of argv/shell history, but let users see what
        // they type so transcription mistakes are obvious.
        eprint!(
            "{}",
            language.text(
                "Enter 6-digit verification code: ",
                "请输入 6 位验证码：",
                "6 桁の確認コードを入力してください: ",
            )
        );
        let _ = io::stderr().flush();
    }
    let mut reader = io::BufReader::new(stdin.lock());
    read_pairing_code_from(&mut reader)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn valid_account_name(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.len() <= 255 && !trimmed.chars().any(char::is_control) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn resolve_account_name(env_user: Option<&str>, passwd_user: Option<&str>) -> String {
    env_user
        .and_then(valid_account_name)
        .or_else(|| passwd_user.and_then(valid_account_name))
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(unix)]
fn unix_passwd_username() -> Option<String> {
    use std::ffi::CStr;

    let uid = unsafe { libc::geteuid() };
    let initial = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if initial > 0 {
        (initial as usize).clamp(1024, 16 * 1024)
    } else {
        1024
    };
    loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut buf = vec![0u8; buf_len];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 64 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_name.is_null() {
            return None;
        }
        let raw = unsafe { CStr::from_ptr(pwd.pw_name) }.to_str().ok()?;
        return valid_account_name(raw);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn current_account() -> Result<String, String> {
    let variable = if cfg!(windows) { "USERNAME" } else { "USER" };
    let env_user = env::var(variable).ok();
    #[cfg(unix)]
    let passwd_user = if env_user.as_deref().and_then(valid_account_name).is_some() {
        None
    } else {
        unix_passwd_username()
    };
    #[cfg(not(unix))]
    let passwd_user: Option<String> = None;
    Ok(resolve_account_name(
        env_user.as_deref(),
        passwd_user.as_deref(),
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn probe_dir_writable(dir: &Path, label: &str) -> Result<(), String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let probe = dir.join(format!(
        ".herdr-preflight-{}-{nanos}-{seq}.tmp",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options
        .open(&probe)
        .map_err(|error| format!("{label} {} is not writable: {error}", dir.display()))?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn preflight_config_dir_writable(paths: &RuntimePaths, mode: &ConnectMode) -> Result<(), String> {
    match mode {
        ConnectMode::Isolated { .. } => {
            let dir_meta = fs::symlink_metadata(&paths.config_dir).map_err(|error| {
                format!(
                    "cannot inspect isolated config directory {}: {error}",
                    paths.config_dir.display()
                )
            })?;
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                return Err(format!(
                    "isolated config directory {} must be a real non-symlink directory",
                    paths.config_dir.display()
                ));
            }
            #[cfg(unix)]
            {
                let perm = dir_meta.permissions().mode() & 0o777;
                if perm != 0o700 {
                    return Err(format!(
                        "isolated config directory {} must have mode 0700 (found {:04o})",
                        paths.config_dir.display(),
                        perm
                    ));
                }
            }
            match fs::symlink_metadata(&paths.config_file) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                    return Err(format!(
                        "refusing to replace non-regular isolated config {}",
                        paths.config_file.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot inspect isolated config {}: {error}",
                        paths.config_file.display()
                    ));
                }
            }
            probe_dir_writable(&paths.config_dir, "isolated config directory")
        }
        ConnectMode::Standard => match fs::symlink_metadata(&paths.config_dir) {
            Ok(sym_meta) => {
                let meta = if sym_meta.file_type().is_symlink() {
                    fs::metadata(&paths.config_dir).map_err(|error| {
                        format!(
                            "cannot resolve config directory symlink {}: {error}",
                            paths.config_dir.display()
                        )
                    })?
                } else {
                    sym_meta
                };
                if !meta.is_dir() {
                    return Err(format!(
                        "config directory {} is not a directory",
                        paths.config_dir.display()
                    ));
                }
                match fs::symlink_metadata(&paths.config_file) {
                    Ok(file_meta) if file_meta.is_dir() => {
                        return Err(format!(
                            "config path {} is a directory, not a file",
                            paths.config_file.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!(
                            "cannot inspect config {}: {error}",
                            paths.config_file.display()
                        ));
                    }
                }
                probe_dir_writable(&paths.config_dir, "config directory")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut cursor = paths.config_dir.parent();
                while let Some(ancestor) = cursor {
                    let check_path = if ancestor.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        ancestor
                    };
                    match fs::metadata(check_path) {
                        Ok(meta) if meta.is_dir() => {
                            return probe_dir_writable(check_path, "parent of config directory");
                        }
                        Ok(_) => {
                            return Err(format!(
                                "cannot create config directory {}: ancestor {} is not a directory",
                                paths.config_dir.display(),
                                check_path.display()
                            ));
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            cursor = ancestor.parent();
                        }
                        Err(err) => {
                            return Err(format!(
                                "cannot inspect parent of config directory {}: {err}",
                                check_path.display()
                            ));
                        }
                    }
                }
                Err(format!(
                    "cannot determine writable ancestor for config directory {}",
                    paths.config_dir.display()
                ))
            }
            Err(error) => Err(format!(
                "cannot inspect config directory {}: {error}",
                paths.config_dir.display()
            )),
        },
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn preflight_local_connect(
    paths: &RuntimePaths,
    edge_origin: &str,
    mode: &ConnectMode,
) -> Result<String, String> {
    let _ = normalize_edge_origin(edge_origin)?;
    let account = current_account()?;
    if matches!(mode, ConnectMode::Standard) {
        #[cfg(target_os = "macos")]
        if env::var_os("HOME").filter(|v| !v.is_empty()).is_none() {
            return Err("HOME is required to activate the connected runtime".to_owned());
        }
        #[cfg(target_os = "windows")]
        if env::var("USERNAME")
            .ok()
            .as_deref()
            .and_then(valid_account_name)
            .is_none()
        {
            return Err("USERNAME is required for Windows service management".to_owned());
        }
    }
    preflight_config_dir_writable(paths, mode)?;
    crate::device_auth::DeviceCredentialStore::preflight_in_config_dir(
        &paths.config_dir,
        &account,
    )?;
    Ok(account)
}

#[cfg(test)]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn print_json(value: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| format!("cannot encode worker result: {error}"))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// user owner | Given the owner grant transport | When a device-wide or per-endpoint scope tuple is validated | Then only a complete device triple may use a wildcard endpoint
    #[test]
    fn user_owner_given_scope_when_validated_then_wildcard_needs_full_device_triple() {
        assert!(valid_webchat_control_scope("*", "*", "*", true));
        assert!(valid_webchat_control_scope("bep_a", "*", "*", false));
        assert!(valid_webchat_control_scope("bep_a", "grok", "*", false));
        // A wildcard endpoint is never per-endpoint authority: this is the
        // Page Assist row shape a pre-#713 Edge still stores and derives from.
        assert!(!valid_webchat_control_scope("*", "*", "*", false));
        assert!(!valid_webchat_control_scope("*", "grok", "*", true));
        assert!(!valid_webchat_control_scope("*", "*", "br_specific", true));
        assert!(!valid_webchat_control_scope("bep_a", "", "*", false));
        assert!(!valid_webchat_control_scope("bep_a", "Grok", "*", false));
    }

    /// user owner | Given an Edge response status | When the runtime decides whether the feature exists there | Then only route/body rejections map to "requires edge support"
    #[test]
    fn user_owner_given_edge_status_when_classified_then_auth_and_real_failures_stay_explicit() {
        for status in [400, 404, 405, 501] {
            assert!(edge_feature_unsupported(status), "{status}");
        }
        for status in [200, 201, 204, 401, 403, 409, 429, 500, 503] {
            assert!(!edge_feature_unsupported(status), "{status}");
        }
        assert_eq!(
            DEVICE_GRANT_REQUIRES_EDGE_SUPPORT,
            "device_grant_requires_edge_support"
        );
        assert_eq!(
            CONNECTOR_LABEL_REQUIRES_EDGE_SUPPORT,
            "connector_label_requires_edge_support"
        );
        assert!(oauth_client_route_missing_on_edge(404, Some("not_found")));
        assert!(!oauth_client_route_missing_on_edge(
            404,
            Some("oauth_client_not_found")
        ));
        assert!(!oauth_client_route_missing_on_edge(
            409,
            Some("unmanaged_dcr_client")
        ));
        assert!(connector_inspect_unsupported_on_edge(
            400,
            Some("bad_request"),
            "conn_1234567890abcdef"
        ));
        assert!(!connector_inspect_unsupported_on_edge(
            404,
            Some("connector_not_found"),
            "conn_1234567890abcdef"
        ));
    }

    #[test]
    fn managed_oauth_client_and_stage_inspect_formatters_preserve_redaction_and_copy_ready_fields()
    {
        let create_payload = json!({
            "ok": true,
            "client_id": "ocl_testclient12345",
            "client_secret": "herdr_ocl_supersecretvalue",
            "name": "gemini-team",
            "redirect_uris": ["https://vertexaisearch.cloud.google.com/oauth-redirect"],
            "token_endpoint_auth_method": "client_secret_basic",
            "authorization_endpoint": "https://herdr-mcp.example.com/oauth/authorize",
            "token_endpoint": "https://herdr-mcp.example.com/oauth/token",
            "mcp_url": "https://herdr-mcp.example.com/mcp",
        });
        let create_human = format_connector_client_create_human(&create_payload).unwrap();
        assert!(create_human.contains("Client name: gemini-team"));
        assert!(create_human.contains("Client ID: ocl_testclient12345"));
        assert!(create_human.contains("Client secret: herdr_ocl_supersecretvalue"));
        assert!(create_human.contains("Authorization URL Parameters: leave empty"));
        assert!(create_human.contains("Enable PKCE Support: Yes (S256 required)"));
        assert!(create_human.contains("Use HTTP Basic Authentication: Yes"));

        let inspect_payload = json!({
            "ok": true,
            "kind": "connector",
            "connector_id": "conn_testconnector123",
            "request_id": "req_12345",
            "client_id": "ocl_testclient12345",
            "client_name": "gemini-team",
            "status": "active",
            "token_issue_count": 0,
            "stages": {
                "client_registered": "observed",
                "approval_pending": "observed",
                "approved": "observed",
                "authorization_code_issued": "observed",
                "token_exchange_received": "observed",
                "token_issued": "not_observed",
                "mcp_initialized": "not_observed",
                "first_tool_call": "not_observed"
            },
            "last_failure": {
                "stage": "token_exchange",
                "reason": "client_auth_method_mismatch",
                "at_ms": 1700000000000_u64
            },
            "recommended_next_action": "Align HTTP Basic vs POST body authentication with the registered client auth method."
        });
        let inspect_human = format_connector_inspect_human(&inspect_payload);
        assert!(inspect_human.contains("Client: gemini-team (ocl_testclient12345)"));
        assert!(inspect_human.contains("Approval: approved"));
        assert!(inspect_human.contains("Authorization code: issued"));
        assert!(inspect_human.contains("Token exchange: received"));
        assert!(inspect_human.contains("Token issued: no"));
        assert!(
            inspect_human
                .contains("Last failure: client_auth_method_mismatch (stage=token_exchange)")
        );
        assert!(inspect_human.contains("MCP initialized: not_observed"));
        assert!(!inspect_human.contains("herdr_ocl_supersecretvalue"));
    }

    #[test]
    fn production_link_identity_reads_legacy_single_device_link_environment() {
        let env = std::collections::BTreeMap::from([
            (
                "HERDR_WORKSTATION_ID".to_owned(),
                " my-workstation ".to_owned(),
            ),
            (
                "HERDR_EDGE_URL".to_owned(),
                "wss://herdr-edge-cyandemacbook-air-local.herdr-6a888316.workers.dev/ws".to_owned(),
            ),
        ]);
        let identity = production_link_identity_from_env(&env).unwrap();
        assert_eq!(identity.workstation_id.as_deref(), Some("my-workstation"));
        assert_eq!(
            identity.edge_origin.as_deref(),
            Some("https://herdr-edge-cyandemacbook-air-local.herdr-6a888316.workers.dev")
        );

        let empty = production_link_identity_from_env(&std::collections::BTreeMap::from([(
            "HERDR_WORKSTATION_ID".to_owned(),
            "   ".to_owned(),
        )]))
        .unwrap();
        assert_eq!(empty, ProductionLinkIdentity::default());
    }
    #[test]
    fn unsupported_linux_subenvironments_allow_only_worker_inventory_reads() {
        assert!(!worker_command_requires_supported_workstation(
            &WorkerCommand::List
        ));
        assert!(!worker_command_requires_supported_workstation(
            &WorkerCommand::ConnectorList { include_all: false }
        ));
        assert!(!worker_command_requires_supported_workstation(
            &WorkerCommand::AutomationList
        ));
        assert!(worker_command_requires_supported_workstation(
            &WorkerCommand::Connect {
                pairing_address: Some("https://edge.example/pair#pair_test".to_owned()),
                pairing_stdin: false,
                name: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
            }
        ));
        assert!(worker_command_requires_supported_workstation(
            &WorkerCommand::Enroll {
                machine: "remote-box".to_owned(),
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
                remote_binary: None,
            }
        ));
        assert!(worker_command_requires_supported_workstation(
            &WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                direct_only: false,
            }
        ));
        assert!(worker_command_requires_supported_workstation(
            &WorkerCommand::ConnectorApprove {
                request_id: "request_test".to_owned(),
            }
        ));
        assert!(worker_command_requires_supported_workstation(
            &WorkerCommand::AutomationCreate {
                name: "ci".to_owned(),
                device: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
            }
        ));
    }

    #[test]
    fn device_secret_verifier_is_lowercase_sha256_without_exposing_secret() {
        let secret = "devsec_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let verifier = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(secret)
            .verifier_sha256();
        assert_eq!(verifier.len(), 64);
        assert!(
            verifier
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_ne!(verifier, secret);
        assert_eq!(
            verifier,
            "639b0a222f754d2ada9b701c05d329e84424ca54f4bb1dc82feab6f42f6daf3f"
        );
    }

    #[test]
    fn secret_validators_are_strict_and_never_accept_argv_shaped_garbage() {
        assert!(validate_pairing_code("000000").is_ok());
        assert!(validate_pairing_code("123456").is_ok());
        assert!(validate_pairing_code("12345").is_err());
        assert!(validate_pairing_code("12345a").is_err());
        assert!(validate_pairing_code("1234567").is_err());
        assert!(
            validate_pairing_id(
                "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .is_ok()
        );
        assert!(validate_pairing_id("").is_err());
        assert!(validate_pairing_id("pair with space").is_err());
        assert!(
            validate_pairing_id(
                "pair_ABCDEFaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .is_err()
        );
        assert!(
            validate_pairing_id(
                "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .is_err()
        );
        assert!(
            validate_pairing_id(
                "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .is_err()
        );
        assert!(
            crate::device_auth::validate_canonical_device_secret_str(&format!(
                "devsec_{}",
                "b".repeat(64)
            ))
            .is_ok()
        );
        assert!(crate::device_auth::validate_canonical_device_secret_str("devsec_bad").is_err());
    }

    #[test]
    fn ws_origin_conversion_keeps_only_https_origin() {
        assert_eq!(
            origin_from_ws_url("wss://herdr.example.com/ws?ignored=1").unwrap(),
            "https://herdr.example.com"
        );
    }

    #[test]
    fn fresh_machine_cannot_be_mistaken_for_enrolled_fleet_device() {
        let error = resolve_fleet_link_fields(&Config::default(), None).unwrap_err();
        assert!(error.contains("requires credentials for a device already enrolled"));
        assert!(error.contains("no owner/member hierarchy"));
        assert!(error.contains("worker connect <pairing-address>"));
        assert!(error.contains("first-Worker Cloudflare bootstrap"));
        assert!(!error.contains("dev.herdr-mcp.link-prod.plist"));
        assert!(!error.contains("Io("));
    }

    #[test]
    fn fleet_admin_identity_prefers_enrolled_and_falls_back_to_owner() {
        let mut owner_called = false;
        let enrolled = prefer_fleet_admin_identity(Ok("device"), || {
            owner_called = true;
            Ok("owner")
        })
        .unwrap();
        assert_eq!(enrolled, "device");
        assert!(!owner_called);

        let fallback =
            prefer_fleet_admin_identity(Err::<&str, _>("device missing".to_owned()), || {
                Ok("owner")
            })
            .unwrap();
        assert_eq!(fallback, "owner");

        let error =
            prefer_fleet_admin_identity(Err::<&str, _>("device missing".to_owned()), || {
                Err("owner missing".to_owned())
            })
            .unwrap_err();
        assert!(error.contains("device missing"));
        assert!(error.contains("owner missing"));
    }

    #[cfg(target_os = "macos")]
    fn with_owner_host(check: impl FnOnce(&Path, &RuntimePaths, &Config)) {
        let home = env::temp_dir().join(format!("owner-host-{}", getrandom::u64().unwrap()));
        let config_dir = home.join(".config/herdr-mcp");
        let paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: config_dir.join("config.json"),
            config_dir,
            dev_state_dir: home.join("dev"),
            herdr_socket: None,
        };
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        let _cleanup = crate::test_env::TempUnixSocketGuard::dir(&home);
        let server = json!({
            "Label": paths.instance.service_label(),
            "ProgramArguments": [paths.config_dir.join("runtime/current/herdr-mcp"), "host", "run"],
            "EnvironmentVariables": {
                "HERDR_MCP_SERVICE_IMPL": "rust-v1",
                "HERDR_MCP_SERVICE_LAYOUT": "single_host_v1",
                "HERDR_WORKSTATION_ID": LOCAL_CONTEXT_DEVICE,
                "HERDR_EDGE_URL": "wss://upstream.example/ws",
            }
        });
        plist::to_file_xml(agents.join("dev.herdr-mcp.server.plist"), &server).unwrap();
        let mut config = Config::default();
        config.set_edge_device_id(LOCAL_CONTEXT_DEVICE).unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        config
            .set_edge_link_upstream_origin("https://upstream.example")
            .unwrap();
        check(&home, &paths, &config);
    }

    /// user owner | Given an enrolled single host without a Link plist | When resolving owner authority | Then the device credential and public origin are used
    #[cfg(target_os = "macos")]
    #[test]
    fn user_owner_given_single_host_when_resolving_then_uses_enrolled_identity() {
        with_owner_host(|home, paths, config| {
            let identity = resolve_default_owner_identity(home, paths, config, |service, _| {
                assert_eq!(service, format!("herdr-edge-link-{LOCAL_CONTEXT_DEVICE}"));
                Ok(
                    crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        "fixture-credential",
                    ),
                )
            })
            .unwrap();
            assert_eq!(identity.workstation_id, LOCAL_CONTEXT_DEVICE);
            assert_eq!(identity.edge_origin, "https://edge.example");
            assert_eq!(
                identity.auth.expose_bearer_for_store(),
                "fixture-credential"
            );
        });
    }

    /// user owner | Given incomplete or conflicting identity evidence | When resolving owner authority | Then the request is refused locally
    #[cfg(target_os = "macos")]
    #[test]
    fn user_owner_given_single_host_when_identity_is_unproven_then_refuses() {
        with_owner_host(|home, paths, config| {
            let error = resolve_default_owner_identity(home, paths, config, |_, _| {
                Err("missing".to_owned())
            })
            .err()
            .unwrap();
            assert!(error.contains("credential is unavailable"));
            let mut other = config.clone();
            other
                .set_edge_device_id(LOCAL_CONTEXT_OTHER_DEVICE)
                .unwrap();
            let error = resolve_default_owner_identity(home, paths, &other, |_, _| unreachable!())
                .err()
                .unwrap();
            assert!(error.contains("conflicts"));

            let mut incomplete = config.clone();
            incomplete.edge_public_origin = None;
            assert!(
                resolve_default_owner_identity(home, paths, &incomplete, |_, _| unreachable!())
                    .is_err()
            );

            let server = home.join("Library/LaunchAgents/dev.herdr-mcp.server.plist");
            let split = json!({
                "Label": paths.instance.service_label(),
                "ProgramArguments": [paths.config_dir.join("runtime/current/herdr-mcp"), "candidate"],
                "EnvironmentVariables": { "HERDR_MCP_SERVICE_IMPL": "rust-v1" }
            });
            plist::to_file_xml(server, &split).unwrap();
            let error = resolve_default_owner_identity(home, paths, config, |_, _| unreachable!())
                .err()
                .unwrap();
            assert!(error.contains("requires the production Herdr Link identity"));
        });
    }

    #[test]
    fn owner_control_uses_production_owner_identity_not_enrolled_device_identity() {
        let mut config = Config::default();
        config
            .set_edge_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
            .unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "HERDR_WORKSTATION_ID".to_owned(),
            "prod-real-runtime".to_owned(),
        );
        env.insert(
            "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
            LEGACY_LINK_KEYCHAIN_SERVICE.to_owned(),
        );
        env.insert(
            "HERDR_EDGE_URL".to_owned(),
            "wss://edge.example/ws".to_owned(),
        );

        let (workstation_id, credential_service, origin) =
            resolve_owner_link_fields(&config, &env).unwrap();
        assert_eq!(workstation_id, "prod-real-runtime");
        assert_eq!(credential_service, LEGACY_LINK_KEYCHAIN_SERVICE);
        assert_eq!(origin, "https://edge.example");
    }

    #[test]
    fn owner_control_accepts_only_matching_device_credential_after_repair() {
        let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let credential_service = format!("herdr-edge-link-{device_id}");
        let mut config = Config::default();
        config.set_edge_device_id(device_id).unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        let mut env = std::collections::BTreeMap::from([
            ("HERDR_WORKSTATION_ID".to_owned(), device_id.to_owned()),
            (
                "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
                credential_service.clone(),
            ),
            (
                "HERDR_EDGE_URL".to_owned(),
                "wss://edge.example/ws".to_owned(),
            ),
        ]);

        let resolved = resolve_owner_link_fields(&config, &env).unwrap();
        assert_eq!(resolved.0, device_id);
        assert_eq!(resolved.1, credential_service);
        assert_eq!(resolved.2, "https://edge.example");

        env.insert(
            "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAW".to_owned(),
        );
        assert!(resolve_owner_link_fields(&config, &env).is_err());
    }

    #[test]
    fn enrolled_config_does_not_require_link_plist_for_fleet_identity() {
        let mut config = Config::default();
        config
            .set_edge_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
            .unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();

        let (device_id, keychain_service, origin) =
            resolve_fleet_link_fields(&config, None).unwrap();
        assert_eq!(device_id, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(
            keychain_service,
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );
        assert_eq!(origin, "https://edge.example");
    }

    #[test]
    fn legacy_install_can_still_resolve_from_production_link_environment() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "HERDR_WORKSTATION_ID".to_owned(),
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
        );
        env.insert(
            "HERDR_EDGE_URL".to_owned(),
            "wss://edge.example/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
        );
        env.insert(
            "HERDR_LINK_KEYCHAIN_SERVICE".to_owned(),
            "legacy-owner-service".to_owned(),
        );
        let (device_id, keychain_service, origin) =
            resolve_fleet_link_fields(&Config::default(), Some(&env)).unwrap();
        assert_eq!(device_id, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(keychain_service, "legacy-owner-service");
        assert_eq!(origin, "https://edge.example");
    }

    #[test]
    fn named_instance_fleet_identity_never_falls_back_to_production_link_plist() {
        let paths = RuntimePaths {
            instance: crate::instance::InstanceId::parse("dev698").unwrap(),
            config_dir: std::path::PathBuf::from("/tmp/herdr-mcp-dev698"),
            config_file: std::path::PathBuf::from("/tmp/herdr-mcp-dev698/config.json"),
            dev_state_dir: std::path::PathBuf::from("/tmp/herdr-mcp-dev"),
            herdr_socket: None,
        };
        let config = Config {
            edge_public_origin: Some("https://herdr-edge-dev.whshang.workers.dev".to_owned()),
            edge_device_id: None,
            ..Config::default()
        };
        let err = resolve_enrolled_device_identity(&paths, &config)
            .err()
            .expect("named instance without edge.device_id must not read prod link plist");
        assert!(err.contains("no enrolled device identity"));
        let owner_err = resolve_owner_link_identity(&paths, &config)
            .err()
            .expect("named instance owner identity must not read prod link plist");
        assert!(owner_err.contains("no enrolled device identity"));
    }

    #[test]
    fn pairing_code_formats_with_a_space_for_humans() {
        assert_eq!(format_pairing_code("123456"), "123 456");
        assert_eq!(format_pairing_code("000000"), "000 000");
    }

    #[test]
    fn pairing_output_focuses_command_and_code() {
        let address = "https://edge.example/pair#pair_test";
        let cases = [
            (
                Locale::En,
                "Verification code",
                "/i18n/en/",
                "Pairing ready",
                "expires in 10 min (03:00 UTC)",
            ),
            (
                Locale::ZhCn,
                "验证码",
                "/i18n/zh-CN/",
                "配对就绪",
                "10 分钟内有效（03:00 UTC）",
            ),
            (
                Locale::Ja,
                "確認コード",
                "/i18n/ja/",
                "pairing 準備完了",
                "10 分で失効（03:00 UTC）",
            ),
        ];
        for (language, code_label, docs_locale, heading, expiry_phrase) in cases {
            let text = pairing_created_text(
                language,
                address,
                "123456",
                Some("2026-09-17T03:00:00Z"),
                600,
            );
            assert!(text.starts_with(heading), "{language:?}: {text}");
            assert!(text.contains(expiry_phrase), "{language:?}: {text}");
            assert!(
                text.contains(&format!("{code_label}: 123 456")),
                "{language:?}: {text}"
            );
            assert!(text.contains(docs_locale), "{language:?}: {text}");
            // The long address is printed only inside the two copyable lines.
            assert_eq!(text.matches(address).count(), 2, "{language:?}: {text}");
            let copyable: Vec<&str> = text
                .lines()
                .filter(|line| line.contains("herdr-mcp worker connect"))
                .collect();
            assert_eq!(copyable.len(), 2, "{language:?}: {text}");
            for line in copyable {
                assert!(!line.contains("123456"), "{language:?}: {text}");
                assert!(!line.contains("123 456"), "{language:?}: {text}");
            }
        }
    }

    #[test]
    fn pairing_output_falls_back_to_ttl_without_expiry() {
        let address = "https://edge.example/pair#pair_test";
        for expires_at in [None, Some("not-a-timestamp")] {
            let text = pairing_created_text(Locale::En, address, "123456", expires_at, 600);
            assert_eq!(
                text.lines().next(),
                Some("Pairing ready · expires in 10 min"),
                "{expires_at:?}: {text}"
            );
            assert!(!text.contains("UTC"), "{expires_at:?}: {text}");
            assert_eq!(text.matches(address).count(), 2, "{expires_at:?}: {text}");
        }
        let short = pairing_created_text(Locale::En, address, "123456", None, 45);
        assert!(
            short.starts_with("Pairing ready · expires in 1 min"),
            "{short}"
        );
    }

    #[test]
    fn pairing_expiry_formats_as_absolute_rfc3339_utc() {
        assert_eq!(
            format_pairing_expiry(0).as_deref(),
            Some("1970-01-01T00:00:00Z")
        );
    }

    #[test]
    fn inventory_rendering_exposes_age_usage_and_never_used() {
        let now = 1_000_000_000_u64;
        let two_days_ago = now - 2 * 24 * 60 * 60 * 1_000;
        let three_hours_ago = now - 3 * 60 * 60 * 1_000;

        let connectors = render_connector_inventory(
            json!({
                "ok": true,
                "connectors": [{
                    "connector_id": "conn_example123",
                    "client_id": "client-1",
                    "client_name": "ChatGPT",
                    "scope": "mcp",
                    "created_at_ms": two_days_ago,
                    "last_used_at_ms": null,
                    "grant_origin": "explicit_approval",
                    "status": "active"
                }],
                "legacy_clients": [{
                    "client_id": "legacy-1",
                    "client_name": "Old client",
                    "created_at_ms": two_days_ago,
                    "last_used_at_ms": null,
                    "grant_origin": "pre_v0_4_6_legacy",
                    "registration_state": "active_credentials"
                }]
            }),
            now,
            false,
        );
        assert_eq!(connectors["connectors"][0]["age"], "2d");
        assert_eq!(connectors["connectors"][0]["last_used"], "never used");
        assert_eq!(connectors["connectors"][0]["usage_state"], "never_used");
        assert_eq!(
            connectors["legacy_clients"][0]["last_used"],
            "unknown (pre-v0.4.6)"
        );
        assert_eq!(
            connectors["legacy_clients"][0]["usage_state"],
            "unknown_legacy"
        );

        let inventory = json!({
            "token_counts": {"active_access": 6, "active_refresh": 10},
            "connectors": [
                {"connector_id": "conn_active123", "status": "active", "active_access_tokens": 1, "active_refresh_tokens": 2},
                {"connector_id": "conn_revoked123", "status": "revoked", "active_access_tokens": 2, "active_refresh_tokens": 3}
            ],
            "legacy_clients": [
                {"client_id": "legacy-active", "registration_state": "active_credentials", "active_access_tokens": 1, "active_refresh_tokens": 1},
                {"client_id": "legacy-revoked", "registration_state": "revoked", "active_access_tokens": 2, "active_refresh_tokens": 4}
            ]
        });
        let filtered = render_connector_inventory(inventory.clone(), now, false);
        assert_eq!(filtered["connectors"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["legacy_clients"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["inventory_filter"], "actionable");
        assert_eq!(filtered["token_counts_scope"], "all_stored");
        assert_eq!(filtered["token_counts"]["active_access"], 6);
        assert_eq!(filtered["token_counts"]["active_refresh"], 10);
        assert_eq!(filtered["listed_token_counts"]["active_access"], 2);
        assert_eq!(filtered["listed_token_counts"]["active_refresh"], 3);
        assert_eq!(filtered["listed_token_counts_scope"], "displayed_records");

        let all = render_connector_inventory(inventory, now, true);
        assert_eq!(all["connectors"].as_array().unwrap().len(), 2);
        assert_eq!(all["legacy_clients"].as_array().unwrap().len(), 2);
        assert_eq!(all["inventory_filter"], "all");
        assert_eq!(all["listed_token_counts"]["active_access"], 6);
        assert_eq!(all["listed_token_counts"]["active_refresh"], 10);

        let automations = render_automation_inventory(
            json!({
                "automations": [{
                    "client_id": "svc_example123",
                    "name": "gitlab:project",
                    "created_at_ms": two_days_ago,
                    "last_used_at_ms": three_hours_ago
                }]
            }),
            now,
        );
        assert_eq!(automations["automations"][0]["age"], "2d");
        assert!(
            automations["automations"][0]["last_used"]
                .as_str()
                .unwrap()
                .contains("(3h ago)")
        );

        let devices = render_device_inventory(
            json!({
                "devices": [{
                    "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    "name": "macbook",
                    "enrolled_at_ms": two_days_ago,
                    "last_seen_at_ms": null
                }]
            }),
            now,
            None,
        );
        assert_eq!(devices["devices"][0]["age"], "2d");
        assert_eq!(devices["devices"][0]["last_used"], "never used");
        assert_eq!(devices["devices"][0]["usage_state"], "never_used");
        assert_eq!(devices["current_configured_device"], Value::Null);
        assert_eq!(
            devices["current_configured_device_scope"],
            CURRENT_CONFIGURED_DEVICE_SCOPE
        );
    }

    const LOCAL_CONTEXT_DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const LOCAL_CONTEXT_OTHER_DEVICE: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVRZ";

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn local_context_identity(origin: &str, device_id: &str) -> FleetLinkIdentity {
        FleetLinkIdentity {
            edge_origin: origin.to_owned(),
            workstation_id: device_id.to_owned(),
            auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                "test-credential-not-a-production-secret",
            ),
        }
    }

    /// user agent | Given canonical enrolled config and the identity that authenticated the request | When deriving the local context | Then only an exact origin+device-id match is accepted
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn user_agent_given_canonical_enrollment_and_matching_identity_when_derived_then_context_is_exact()
     {
        let mut config = Config::default();
        config.set_edge_device_id(LOCAL_CONTEXT_DEVICE).unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        let identity = local_context_identity("https://edge.example", LOCAL_CONTEXT_DEVICE);
        assert_eq!(
            configured_enrollment_device_id(&config, &identity).as_deref(),
            Some(LOCAL_CONTEXT_DEVICE)
        );
    }

    /// user agent | Given missing, invalid, legacy, shared, or non-matching local enrollment values | When deriving the local context | Then it stays unknown instead of guessing
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn user_agent_given_unproven_local_enrollment_when_derived_then_context_is_unknown() {
        let identity = local_context_identity("https://edge.example", LOCAL_CONTEXT_DEVICE);

        let mut missing_id = Config::default();
        missing_id
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        assert!(configured_enrollment_device_id(&missing_id, &identity).is_none());

        let mut missing_origin = Config::default();
        missing_origin
            .set_edge_device_id(LOCAL_CONTEXT_DEVICE)
            .unwrap();
        assert!(configured_enrollment_device_id(&missing_origin, &identity).is_none());

        let mut bad_origin = Config::default();
        bad_origin.set_edge_device_id(LOCAL_CONTEXT_DEVICE).unwrap();
        bad_origin.edge_public_origin = Some("http://edge.example".to_owned());
        assert!(configured_enrollment_device_id(&bad_origin, &identity).is_none());

        // Legacy/shared identities are not canonical `dev_` ULIDs.
        let mut legacy_id = Config::default();
        legacy_id
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        legacy_id.edge_device_id = Some("owner-workstation".to_owned());
        assert!(configured_enrollment_device_id(&legacy_id, &identity).is_none());

        let mut bad_ulid = Config::default();
        bad_ulid
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        bad_ulid.edge_device_id = Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FA".to_owned());
        assert!(configured_enrollment_device_id(&bad_ulid, &identity).is_none());

        // Same Worker, different configured/authenticated device id.
        let mut config = Config::default();
        config.set_edge_device_id(LOCAL_CONTEXT_DEVICE).unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        let same_name_other_id =
            local_context_identity("https://edge.example", LOCAL_CONTEXT_OTHER_DEVICE);
        assert!(configured_enrollment_device_id(&config, &same_name_other_id).is_none());

        // Config origin and the origin that authenticated the request differ
        // (for example a plist/domain alias fallback): conservative unknown.
        let alias_identity =
            local_context_identity("https://edge-alias.example", LOCAL_CONTEXT_DEVICE);
        assert!(configured_enrollment_device_id(&config, &alias_identity).is_none());
    }

    /// user agent | Given a successful inventory fetch whose final origin is not the configured Worker origin | When the local configured-device indicator is derived | Then it stays null despite an existing configured device id
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn user_agent_given_cross_origin_inventory_success_when_derived_then_configured_device_stays_null()
     {
        let payload = json!({"ok": true, "devices": [{"device_id": LOCAL_CONTEXT_DEVICE}]});
        let mut fetch = DeviceInventoryFetch {
            payload: payload.clone(),
            ok: true,
            http_status: 200,
            requested_origin: "https://edge.example".to_owned(),
            final_origin: Some("https://edge.example".to_owned()),
        };

        // Control: the same payload and configured id do publish the indicator
        // when the response provably came from the requested origin, so the
        // assertions below cannot pass by rejecting every successful fetch.
        let same_origin =
            fetch.confirmed_configured_device_id(Some(LOCAL_CONTEXT_DEVICE.to_owned()));
        assert_eq!(same_origin.as_deref(), Some(LOCAL_CONTEXT_DEVICE));
        let rendered = render_device_inventory(payload.clone(), 0, same_origin.as_deref());
        assert_eq!(rendered["current_configured_device"], Value::Bool(true));

        // HTTP 200, `ok: true`, and an explicit configured device id, but the
        // final response origin is not the configured Worker origin.
        fetch.final_origin = Some("https://edge-alias.example".to_owned());
        let cross_origin =
            fetch.confirmed_configured_device_id(Some(LOCAL_CONTEXT_DEVICE.to_owned()));
        assert_eq!(cross_origin, None);
        let rendered = render_device_inventory(payload, 0, cross_origin.as_deref());
        assert_eq!(rendered["current_configured_device"], Value::Null);
        assert_eq!(
            rendered["current_configured_device_scope"],
            CURRENT_CONFIGURED_DEVICE_SCOPE
        );

        // An unparseable final URL is treated as unproven, like a redirect.
        fetch.final_origin = None;
        assert_eq!(
            fetch.confirmed_configured_device_id(Some(LOCAL_CONTEXT_DEVICE.to_owned())),
            None
        );
    }

    /// user agent | Given a canonical requested origin | When the response final URL is compared | Then cross-origin redirects and unparseable final URLs are not accepted
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn user_agent_given_redirected_inventory_request_when_response_is_classified_then_only_same_origin_counts()
     {
        let mut fetch = DeviceInventoryFetch {
            payload: json!({"ok": true, "devices": []}),
            ok: true,
            http_status: 200,
            requested_origin: "https://edge.example".to_owned(),
            final_origin: Some("https://edge.example".to_owned()),
        };
        assert!(fetch.requested_origin_matches_response());

        fetch.final_origin = Some("https://edge-alias.example".to_owned());
        assert!(!fetch.requested_origin_matches_response());

        fetch.final_origin = None;
        assert!(!fetch.requested_origin_matches_response());

        let requested = Url::parse("https://edge.example/devices").unwrap();
        assert_eq!(
            canonical_origin(&requested).as_deref(),
            Some("https://edge.example")
        );
        let cross_origin = Url::parse("https://edge-alias.example/devices").unwrap();
        assert_ne!(
            canonical_origin(&requested),
            canonical_origin(&cross_origin)
        );
        let insecure = Url::parse("http://edge.example/devices").unwrap();
        assert_eq!(canonical_origin(&insecure), None);
    }

    /// user agent | Given one unique inventory row equals the proven configured id | When rendered | Then `current_configured_device` is true and the scope label denies physical identity
    #[test]
    fn user_agent_given_unique_matching_inventory_row_when_rendered_then_configured_device_is_true()
    {
        let rendered = render_device_inventory(
            json!({"devices": [
                {"device_id": LOCAL_CONTEXT_DEVICE, "name": "air", "enrolled_at_ms": 1_700_000_000_000u64, "last_seen_at_ms": null},
                {"device_id": LOCAL_CONTEXT_OTHER_DEVICE, "name": "pro", "enrolled_at_ms": 1_700_000_000_000u64, "last_seen_at_ms": null}
            ]}),
            1_700_000_000_000,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(rendered["current_configured_device"], Value::Bool(true));
        assert_eq!(
            rendered["current_configured_device_scope"],
            CURRENT_CONFIGURED_DEVICE_SCOPE
        );
        assert_eq!(rendered["devices"][0]["age"], "0s");
        assert!(
            rendered["devices"][0]
                .get("current_configured_device")
                .is_none()
        );
    }

    /// user agent | Given duplicate rows, a name-only match, or no matching id | When rendered | Then the annotation stays null
    #[test]
    fn user_agent_given_ambiguous_or_absent_inventory_match_when_rendered_then_annotation_is_null()
    {
        let duplicate = render_device_inventory(
            json!({"devices": [
                {"device_id": LOCAL_CONTEXT_DEVICE},
                {"device_id": LOCAL_CONTEXT_DEVICE}
            ]}),
            0,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(duplicate["current_configured_device"], Value::Null);

        // A non-canonical case variant still names the same device id, so two
        // such rows are ambiguous rather than a unique match.
        let case_variant_duplicate = render_device_inventory(
            json!({"devices": [
                {"device_id": LOCAL_CONTEXT_DEVICE},
                {"device_id": LOCAL_CONTEXT_DEVICE.to_lowercase()}
            ]}),
            0,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(
            case_variant_duplicate["current_configured_device"],
            Value::Null
        );

        let name_only = render_device_inventory(
            json!({"devices": [{"device_id": LOCAL_CONTEXT_OTHER_DEVICE, "name": "air"}]}),
            0,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(name_only["current_configured_device"], Value::Null);

        let no_context = render_device_inventory(
            json!({"devices": [{"device_id": LOCAL_CONTEXT_DEVICE}]}),
            0,
            None,
        );
        assert_eq!(no_context["current_configured_device"], Value::Null);

        let missing_id = render_device_inventory(
            json!({"devices": [{"name": "air"}]}),
            0,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(missing_id["current_configured_device"], Value::Null);
    }

    /// user agent | Given an upstream payload that asserts local annotations | When the CLI renders it | Then untrusted fields are stripped and only the locally proven value survives
    #[test]
    fn user_agent_given_spoofed_upstream_annotations_when_rendered_then_locally_recomputed_values_win()
     {
        let spoofed = json!({
            "current_configured_device": true,
            "is_current_device": true,
            "current_configured_device_scope": "physical_device",
            "devices": [
                {"device_id": LOCAL_CONTEXT_DEVICE, "is_current_device": true, "current_configured_device": true, "current_configured_device_scope": "physical_device"},
                {"device_id": LOCAL_CONTEXT_OTHER_DEVICE, "is_current_device": true}
            ]
        });

        let unknown = render_device_inventory(spoofed.clone(), 0, None);
        assert_eq!(unknown["current_configured_device"], Value::Null);
        assert!(unknown.get("is_current_device").is_none());
        assert_eq!(
            unknown["current_configured_device_scope"],
            CURRENT_CONFIGURED_DEVICE_SCOPE
        );
        for device in unknown["devices"].as_array().unwrap() {
            assert!(device.get("is_current_device").is_none());
            assert!(device.get("current_configured_device").is_none());
            assert!(device.get("current_configured_device_scope").is_none());
        }

        let recomputed = render_device_inventory(spoofed, 0, Some(LOCAL_CONTEXT_DEVICE));
        assert_eq!(recomputed["current_configured_device"], Value::Bool(true));
    }

    /// user agent | Given any supported platform | When the inventory renderer is compiled and used | Then the annotation contract has no platform-specific types
    #[test]
    fn user_agent_given_any_platform_when_rendering_inventory_then_annotation_contract_is_platform_independent()
     {
        let rendered = render_device_inventory(
            json!({"ok": true, "devices": [{"device_id": LOCAL_CONTEXT_DEVICE, "enrolled_at_ms": 0, "last_seen_at_ms": 0}]}),
            0,
            Some(LOCAL_CONTEXT_DEVICE),
        );
        assert_eq!(rendered["ok"], Value::Bool(true));
        assert_eq!(rendered["current_configured_device"], Value::Bool(true));
        assert!(rendered["observed_at_ms"].is_null());
    }

    #[test]
    fn pairing_request_bodies_omit_unspecified_name_and_preserve_explicit_name() {
        let unnamed_create = pairing_create_request_body(600, None, None, false);
        assert_eq!(unnamed_create["ttl_seconds"], 600);
        assert!(unnamed_create.get("name").is_none());

        let named_create = pairing_create_request_body(600, Some("Nathan Mac"), None, false);
        assert_eq!(named_create["name"], "Nathan Mac");

        let recovery_create =
            pairing_create_request_body(600, None, Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"), false);
        assert_eq!(
            recovery_create["recover_device_id"],
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"
        );

        let pairing_id = "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let unnamed_consume = pairing_consume_request_body(pairing_id, "123456", None);
        assert_eq!(unnamed_consume["pairing_id"], pairing_id);
        assert_eq!(unnamed_consume["code"], "123456");
        assert!(unnamed_consume.get("name").is_none());

        let named_consume = pairing_consume_request_body(pairing_id, "123456", Some("Nathan Mac"));
        assert_eq!(named_consume["name"], "Nathan Mac");

        let revoke_client = connector_client_revoke_request_body("https://legacy.example/client");
        assert_eq!(revoke_client["client_id"], "https://legacy.example/client");
        assert!(revoke_client.get("connector_id").is_none());
    }

    #[test]
    fn pairing_address_validation_requires_https_pair_path_and_fragment() {
        let (origin, id) = parse_pairing_address("https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        assert_eq!(origin, "https://edge.example");
        assert_eq!(
            id,
            "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );

        assert!(parse_pairing_address("http://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(parse_pairing_address("https://edge.example/other#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(parse_pairing_address("https://edge.example/pair").is_err());
        assert!(parse_pairing_address("https://edge.example/pair?x=1#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(parse_pairing_address("https://edge.example/pair#pair with space").is_err());
        assert!(parse_pairing_address("not a url").is_err());
    }

    #[test]
    fn same_worker_active_enrollment_reuses_identity_without_reading_code_or_consuming_pairing() {
        use std::cell::Cell;

        const DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut config = Config::default();
        config.set_edge_device_id(DEVICE_ID).unwrap();
        config
            .set_edge_public_origin("https://edge.example")
            .unwrap();
        let paths = RuntimePaths {
            config_dir: env::temp_dir(),
            config_file: env::temp_dir().join("herdr-worker-reuse.toml"),
            dev_state_dir: env::temp_dir().join("herdr-worker-reuse-dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let read_code_called = Cell::new(false);
        let connect_new_called = Cell::new(false);

        let result = connect_existing_worker_flow(
            &paths,
            "https://edge.example/pair#pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            Some("ignored-name"),
            &config,
            || {
                Ok(json!({
                    "ok": true,
                    "devices": [{"device_id": DEVICE_ID, "authorization": "active"}]
                }))
            },
            || {
                read_code_called.set(true);
                Ok("123456".to_owned())
            },
            |_, _, _, _, _| {
                connect_new_called.set(true);
                Ok(ExitCode::SUCCESS)
            },
        );

        assert_eq!(result.unwrap(), ExitCode::SUCCESS);
        assert!(!read_code_called.get());
        assert!(!connect_new_called.get());
    }

    #[test]
    fn same_worker_stale_enrollment_fails_closed_without_consuming_pairing() {
        const DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut config = Config::default();
        config.set_edge_device_id(DEVICE_ID).unwrap();
        config
            .set_edge_public_origin("https://edge.example/")
            .unwrap();
        let paths = RuntimePaths {
            config_dir: env::temp_dir(),
            config_file: env::temp_dir().join("herdr-worker-stale.toml"),
            dev_state_dir: env::temp_dir().join("herdr-worker-stale-dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        let error = connect_existing_worker_flow(
            &paths,
            "https://edge.example/pair#pair_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            None,
            &config,
            || {
                Ok(json!({
                    "ok": true,
                    "devices": [{"device_id": DEVICE_ID, "authorization": "revoked"}]
                }))
            },
            || panic!("same-Worker stale enrollment must not read a new pairing code"),
            |_, _, _, _, _| panic!("same-Worker stale enrollment must not consume a pairing"),
        )
        .unwrap_err();

        assert!(error.contains("refusing to create a second device identity"));
        assert!(error.contains(DEVICE_ID));
    }

    #[test]
    fn different_worker_keeps_explicit_pairing_path() {
        const DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let mut config = Config::default();
        config.set_edge_device_id(DEVICE_ID).unwrap();
        config
            .set_edge_public_origin("https://old-edge.example")
            .unwrap();
        let paths = RuntimePaths {
            config_dir: env::temp_dir(),
            config_file: env::temp_dir().join("herdr-worker-other-edge.toml"),
            dev_state_dir: env::temp_dir().join("herdr-worker-other-edge-dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let connect_new_called = std::cell::Cell::new(false);

        let result = connect_existing_worker_flow(
            &paths,
            "https://new-edge.example/pair#pair_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            Some("new-worker-device"),
            &config,
            || panic!("different Worker must not query the old Worker inventory"),
            || Ok("654321".to_owned()),
            |_, origin, pairing_id, code, name| {
                assert_eq!(origin, "https://new-edge.example");
                assert_eq!(
                    pairing_id,
                    "pair_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                );
                assert_eq!(code, "654321");
                assert_eq!(name, Some("new-worker-device"));
                connect_new_called.set(true);
                Ok(ExitCode::SUCCESS)
            },
        );

        assert_eq!(result.unwrap(), ExitCode::SUCCESS);
        assert!(connect_new_called.get());
    }

    #[test]
    fn connector_approval_requires_loaded_healthy_local_service() {
        assert!(connector_service_ready(&json!({
            "ok": true,
            "loaded": true,
            "healthy": true,
        })));
        for status in [
            json!({"ok": false, "loaded": true, "healthy": true}),
            json!({"ok": true, "loaded": false, "healthy": true}),
            json!({"ok": true, "loaded": true, "healthy": false}),
            json!({"ok": true}),
        ] {
            assert!(!connector_service_ready(&status));
        }
    }

    #[test]
    fn connector_herdr_not_ready_hint_matches_service_layout() {
        for layout in ["single_host_v1", "single_host_app_v1"] {
            assert!(connector_service_is_single_host(
                &json!({ "layout": layout })
            ));
        }
        for status in [
            json!({ "layout": "split_candidate_v1" }),
            json!({ "layout": Value::Null }),
            json!({ "layout": "unknown_layout" }),
            json!({}),
        ] {
            assert!(!connector_service_is_single_host(&status));
        }

        for locale in [Locale::En, Locale::ZhCn, Locale::Ja] {
            let single = connector_herdr_not_ready_message(locale, true);
            assert!(single.contains("herdr-mcp doctor"));
            assert!(single.contains("herdr-mcp service status"));
            assert!(!single.contains("herdr-supervisor"));

            let split = connector_herdr_not_ready_message(locale, false);
            assert!(split.contains("herdr-mcp herdr-supervisor start"));
            assert!(split.contains("herdr-mcp herdr-supervisor status"));
        }
    }

    #[test]
    fn read_pairing_code_from_accepts_leading_zero_and_rejects_bad() {
        let mut ok = std::io::Cursor::new(b"000000\n".to_vec());
        assert_eq!(read_pairing_code_from(&mut ok).unwrap(), "000000");

        let mut bad = std::io::Cursor::new(b"12ab\n".to_vec());
        assert!(read_pairing_code_from(&mut bad).is_err());

        let mut short = std::io::Cursor::new(b"123\n".to_vec());
        assert!(read_pairing_code_from(&mut short).is_err());
    }

    #[test]
    fn worker_connect_normalizes_pasted_spaced_and_fullwidth_pairing_codes() {
        let config = Config::default();
        let paths = RuntimePaths {
            config_dir: env::temp_dir(),
            config_file: env::temp_dir().join("herdr-worker-paste-ok.toml"),
            dev_state_dir: env::temp_dir().join("herdr-worker-paste-ok-dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let cases = [
            ("bracketed paste with CR", "\x1b[200~192815\x1b[201~\r"),
            (
                "bracketed paste with trailing newline before end marker",
                "\x1b[200~192815\n\x1b[201~",
            ),
            ("spaced display format", "192 815\n"),
            ("nbsp separated", "192\u{00A0}815\n"),
            ("full-width digits", "１９２８１５\n"),
            (
                "full-width digits with ideographic space",
                "１９２\u{3000}８１５\n",
            ),
            ("trailing crlf", "192815\r\n"),
            (
                "bracketed paste with tabs spaces and crlf",
                " \x1b[200~ 192\t815 \x1b[201~\r\n",
            ),
        ];

        for (label, raw) in cases {
            let received = std::cell::RefCell::new(None::<String>);
            let result = connect_existing_worker_flow(
                &paths,
                "https://edge.example/pair#pair_dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                Some("paste-device"),
                &config,
                || panic!("fresh connect must not query inventory"),
                || {
                    let mut cursor = std::io::Cursor::new(raw.as_bytes().to_vec());
                    read_pairing_code_from(&mut cursor)
                },
                |_, _, _, code, _| {
                    *received.borrow_mut() = Some(code.to_owned());
                    Ok(ExitCode::SUCCESS)
                },
            );
            assert_eq!(
                result,
                Ok(ExitCode::SUCCESS),
                "case `{label}` should succeed"
            );
            assert_eq!(
                received.borrow().as_deref(),
                Some("192815"),
                "case `{label}` must normalize to 6 ASCII digits"
            );
        }
    }

    #[test]
    fn worker_connect_rejects_malformed_pairing_code_before_network_without_leaking_input() {
        let config = Config::default();
        let paths = RuntimePaths {
            config_dir: env::temp_dir(),
            config_file: env::temp_dir().join("herdr-worker-paste-err.toml"),
            dev_state_dir: env::temp_dir().join("herdr-worker-paste-err-dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let cases = [
            ("empty", "\n", ""),
            ("whitespace only", " \t\r\n", ""),
            ("too short", "19281\n", "19281"),
            ("too long", "1928159\n", "1928159"),
            ("hyphenated", "192-815\n", "192"),
            ("ascii letter", "19281a\n", "19281"),
            ("full-width letter", "１９２８１ａ\n", "１９２"),
            ("unknown escape arrow", "\x1b[A192815\n", "192815"),
            ("unknown paste marker", "\x1b[202~192815\n", "192815"),
            ("truncated paste marker", "\x1b[200192815\n", "192815"),
            (
                "nested spoofed marker",
                "\x1b[2\x1b[200~00~192815\n",
                "192815",
            ),
            ("control backspace", "192\x08815\n", "192"),
            ("control del", "192\x7f815\n", "192"),
        ];

        for (label, raw, secret_fragment) in cases {
            let network_calls = std::cell::Cell::new(0_usize);
            let error = connect_existing_worker_flow(
                &paths,
                "https://edge.example/pair#pair_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                Some("paste-device"),
                &config,
                || panic!("fresh connect must not query inventory"),
                || {
                    let mut cursor = std::io::Cursor::new(raw.as_bytes().to_vec());
                    read_pairing_code_from(&mut cursor)
                },
                |_, _, _, _, _| {
                    network_calls.set(network_calls.get() + 1);
                    Ok(ExitCode::SUCCESS)
                },
            )
            .expect_err(&format!("case `{label}` must fail locally"));

            assert_eq!(
                network_calls.get(),
                0,
                "case `{label}` must reject locally before any network request"
            );
            if !secret_fragment.is_empty() {
                assert!(
                    !error.contains(secret_fragment),
                    "case `{label}` error must not leak code input"
                );
            }
        }
    }

    #[test]
    fn automation_create_body_is_explicitly_device_bound() {
        let body = automation_create_request_body(
            "gitlab:group/project:prod",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        );
        assert_eq!(body["name"], "gitlab:group/project:prod");
        assert_eq!(body["device"], "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        // A unique-name selector is passed through verbatim; never resolved client-side.
        let named = automation_create_request_body("gitlab:ci:pipeline", "build-runner-01");
        assert_eq!(named["device"], "build-runner-01");
    }

    #[test]
    fn connector_revoke_body_uses_connector_id_not_client_id() {
        let body = connector_revoke_request_body("conn_abc123XYZ");
        assert_eq!(body["connector_id"], "conn_abc123XYZ");
        assert!(body.get("client_id").is_none());
    }

    #[test]
    fn management_request_bodies_never_carry_enrollment_secrets() {
        // The body builders only ever include the device selector and never a
        // device/owner secret, so a leaked request can never expose credentials.
        let automation = automation_create_request_body("gitlab:ci", "build-runner-01");
        assert!(!automation.to_string().contains("secret"));
        assert!(!automation.to_string().contains("credential"));
        let revoke = connector_revoke_request_body("conn_abc");
        assert!(!revoke.to_string().contains("secret"));
    }

    #[test]
    fn compensation_after_keychain_store_revokes_remote_and_deletes_local_on_config_failure() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let order = Rc::new(RefCell::new(Vec::<String>::new()));
        let order_rev = order.clone();
        let order_del = order.clone();

        let revoke = move |edge: &str,
                           device: &str,
                           secret: &crate::device_auth::DeviceAuthMaterial|
              -> Result<bool, String> {
            assert_eq!(edge, "https://edge.example");
            assert_eq!(device, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
            assert_eq!(
                secret.expose_bearer_for_store(),
                "devsec_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            order_rev.borrow_mut().push("revoke".to_owned());
            Ok(true)
        };
        let delete = move |service: &str, account: &str| -> Result<(), String> {
            assert_eq!(service, "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
            assert_eq!(account, "testuser");
            order_del.borrow_mut().push("delete".to_owned());
            Ok(())
        };

        let revoke_auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
            "devsec_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        let (revoked, deleted) = compensate_after_store(
            "https://edge.example",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "testuser",
            &revoke_auth,
            &revoke,
            &delete,
        );
        assert!(revoked);
        assert!(deleted);
        assert_eq!(*order.borrow(), vec!["revoke", "delete"]);
    }

    #[test]
    fn reconcile_failure_rolls_back_local_binding_with_evidence() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let dir = env::temp_dir().join(format!(
            "herdr-worker-reconcile-rollback-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.json");
        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: config_path.clone(),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // Previous config is the durable local binding that must be restored.
        // OLD and NEW device ids are distinct valid ULIDs so the "new id absent"
        // assertion is meaningful, not a false positive.
        const OLD_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const NEW_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
        let previous_config = Config {
            edge_public_origin: Some("https://old.example".to_owned()),
            edge_device_id: Some(OLD_DEVICE_ID.to_owned()),
            ..Config::default()
        };

        let written = Rc::new(RefCell::new(Vec::<Config>::new()));
        let written_clone = written.clone();
        let write_config = move |_paths: &RuntimePaths, config: &Config| -> Result<(), String> {
            written_clone.borrow_mut().push(config.clone());
            Ok(())
        };
        let revoke = |_: &str,
                      _: &str,
                      _: &crate::device_auth::DeviceAuthMaterial|
         -> Result<bool, String> { Ok(true) };
        let delete = |_: &str, _: &str| -> Result<(), String> { Ok(()) };
        let reconcile = |_paths: &RuntimePaths| -> Result<(), String> {
            Err("simulated reconcile failure".to_owned())
        };

        let revoke_auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
            format!("devsec_{}", "b".repeat(64)),
        );
        let evidence = rollback_after_reconcile_failure(
            "https://edge.example",
            NEW_DEVICE_ID,
            &format!("herdr-edge-link-{NEW_DEVICE_ID}"),
            "testuser",
            &revoke_auth,
            &paths,
            &previous_config,
            &write_config,
            &revoke,
            &delete,
            &reconcile,
        );

        assert!(evidence.revoked);
        assert!(evidence.keychain_deleted);
        assert!(evidence.config_restored);
        assert!(!evidence.link_reconciled);
        assert!(evidence.reconcile_error.is_some());
        assert!(evidence.restore_error.is_none());

        // The previous config (old device binding) must be the last thing written,
        // so the new device id is never left in the local binding after rollback.
        let writes = written.borrow();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0], previous_config);
        assert_eq!(writes[0].edge_device_id.as_deref(), Some(OLD_DEVICE_ID));
        assert_ne!(writes[0].edge_device_id.as_deref(), Some(NEW_DEVICE_ID));

        // No secret is ever surfaced in the rollback evidence.
        let error = format!(
            "device {} is paired but the local binding could not be reconciled: simulated; compensation revoked={} keychain_deleted={} config_restored={} link_reconciled={} restore_error={} reconcile_error={}",
            NEW_DEVICE_ID,
            evidence.revoked,
            evidence.keychain_deleted,
            evidence.config_restored,
            evidence.link_reconciled,
            evidence.restore_error.as_deref().unwrap_or("none"),
            evidence.reconcile_error.as_deref().unwrap_or("none"),
        );
        assert!(!error.contains("devsec_"));
        assert!(!error.contains("enroll_"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_failure_restore_error_is_reported_not_hidden() {
        let dir = env::temp_dir().join(format!(
            "herdr-worker-reconcile-restore-error-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.json");
        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: config_path.clone(),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let previous_config = Config::default();

        let write_config = |_paths: &RuntimePaths, _config: &Config| -> Result<(), String> {
            Err("restore write failed".to_owned())
        };
        let revoke = |_: &str,
                      _: &str,
                      _: &crate::device_auth::DeviceAuthMaterial|
         -> Result<bool, String> { Ok(true) };
        let delete = |_: &str, _: &str| -> Result<(), String> { Ok(()) };
        let reconcile = |_paths: &RuntimePaths| -> Result<(), String> {
            Err("simulated reconcile failure".to_owned())
        };

        let revoke_auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
            format!("devsec_{}", "b".repeat(64)),
        );
        let evidence = rollback_after_reconcile_failure(
            "https://edge.example",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "herdr-edge-link-dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "testuser",
            &revoke_auth,
            &paths,
            &previous_config,
            &write_config,
            &revoke,
            &delete,
            &reconcile,
        );

        // A failed restore must be surfaced, not hidden, and must not claim
        // link_reconciled since the config was never restored.
        assert!(evidence.revoked);
        assert!(evidence.keychain_deleted);
        assert!(!evidence.config_restored);
        assert!(!evidence.link_reconciled);
        assert!(evidence.restore_error.is_some());
        assert!(evidence.reconcile_error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_bootstrap_activation_failure_preserves_new_binding() {
        use std::cell::RefCell;
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const SECRET: &str =
            "devsec_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let dir = env::temp_dir().join(format!(
            "herdr-bootstrap-preserve-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let previous = Config {
            edge_public_origin: Some("https://old.example".into()),
            ..Config::default()
        };
        let written = RefCell::new(None::<Config>);
        let stored = RefCell::new(None::<String>);
        let error = connect_macos_inner(
            &paths,
            "https://edge.example",
            "bootstrap-enrollment",
            "000000",
            None,
            |_, _, secret| {
                *stored.borrow_mut() = Some(secret.expose_bearer_for_store().to_owned());
                Ok(())
            },
            |_, _| Ok(previous.clone()),
            |_, config| {
                *written.borrow_mut() = Some(config.clone());
                Ok(())
            },
            |_, _, _| panic!("bootstrap must not revoke after activation failure"),
            |_, _| panic!("bootstrap must not delete credential"),
            |_, _, _, _| Err("access denied".into()),
            |_| panic!("bootstrap must not restore previous Link"),
            |_, _, _, _| {
                Ok(EnrolledCredential {
                    device_id: DEVICE.into(),
                    workstation_id: DEVICE.into(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(SECRET),
                    recovered_existing: false,
                    credential_persisted: false,
                    pairing_transport: None,
                    link_upstream_origin: None,
                })
            },
            true,
        )
        .unwrap_err();
        assert!(error.contains("access denied"));
        assert!(!error.contains(SECRET));
        assert_eq!(stored.borrow().as_deref(), Some(SECRET));
        let binding = written.borrow();
        let binding = binding.as_ref().unwrap();
        assert_eq!(binding.edge_device_id.as_deref(), Some(DEVICE));
        assert_eq!(
            binding.edge_public_origin.as_deref(),
            Some("https://edge.example")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bootstrap_resume_credential_store_failure_keeps_device_and_retries() {
        use std::cell::{Cell, RefCell};
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const SECRET: &str =
            "devsec_dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let dir = env::temp_dir().join(format!(
            "herdr-bootstrap-resume-store-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        // Resume after #942: the journal binds DEVICE, but the local config has
        // no edge_device_id yet, so the stored credential is adopted with
        // recovered_existing=false, exactly as stored_bootstrap_credential does.
        let resumed = || EnrolledCredential {
            device_id: DEVICE.into(),
            workstation_id: DEVICE.into(),
            auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(SECRET),
            recovered_existing: false,
            credential_persisted: true,
            pairing_transport: None,
            link_upstream_origin: None,
        };
        let store_attempts = Cell::new(0);
        let written = RefCell::new(None::<Config>);
        let run = |store_fails: bool| {
            connect_macos_inner(
                &paths,
                "https://edge.example",
                "bootstrap-enrollment",
                "000000",
                None,
                |_, _, _| {
                    store_attempts.set(store_attempts.get() + 1);
                    if store_fails {
                        Err("keychain locked".into())
                    } else {
                        Ok(())
                    }
                },
                |_, _| Ok(Config::default()),
                |_, config| {
                    *written.borrow_mut() = Some(config.clone());
                    Ok(())
                },
                |_, _, _| panic!("bootstrap resume must not revoke the canonical device"),
                |_, _| panic!("bootstrap resume must not delete the credential"),
                |_, _, _, _| Ok(()),
                |_| panic!("bootstrap resume must not restore a previous Link"),
                |_, _, _, _| Ok(resumed()),
                true,
            )
        };

        let error = run(true).unwrap_err();
        assert!(error.contains("not revoked"), "{error}");
        assert!(error.contains("retry worker bootstrap"), "{error}");
        assert!(!error.contains(SECRET));
        assert!(written.borrow().is_none(), "config must stay untouched");

        assert_eq!(run(false).unwrap(), ExitCode::SUCCESS);
        assert_eq!(store_attempts.get(), 2);
        let binding = written.borrow();
        let binding = binding.as_ref().unwrap();
        assert_eq!(binding.edge_device_id.as_deref(), Some(DEVICE));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fresh_bootstrap_credential_store_failure_revokes_unheld_device() {
        use std::cell::Cell;
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const SECRET: &str =
            "devsec_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let dir = env::temp_dir().join(format!(
            "herdr-bootstrap-fresh-store-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        // The secret was minted by this first pairing and exists only in memory:
        // if it cannot be stored, nobody can ever hold it, so the device must be
        // revoked instead of left active and blocking require_empty_fleet.
        let revoked = Cell::new(0);
        let error = connect_macos_inner(
            &paths,
            "https://edge.example",
            "bootstrap-enrollment",
            "000000",
            None,
            |_, _, _| Err("keychain locked".into()),
            |_, _| Ok(Config::default()),
            |_, _| panic!("config must not be written after a failed credential store"),
            |_, device, _| {
                assert_eq!(device, DEVICE);
                revoked.set(revoked.get() + 1);
                Ok(true)
            },
            |_, _| panic!("nothing was stored, so nothing may be deleted"),
            |_, _, _, _| panic!("activation must not run"),
            |_| panic!("no previous Link to restore"),
            |_, _, _, _| {
                Ok(EnrolledCredential {
                    device_id: DEVICE.into(),
                    workstation_id: DEVICE.into(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(SECRET),
                    recovered_existing: false,
                    credential_persisted: false,
                    pairing_transport: None,
                    link_upstream_origin: None,
                })
            },
            true,
        )
        .unwrap_err();
        assert_eq!(revoked.get(), 1);
        assert!(error.contains("revoked=true"), "{error}");
        assert!(!error.contains(SECRET));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fresh_bootstrap_store_failure_records_only_confirmed_self_revoke() {
        use std::cell::Cell;
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const SECRET: &str =
            "devsec_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let dir = env::temp_dir().join(format!(
            "herdr-bootstrap-revoke-record-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let adopt = |outcome: fn() -> Result<bool, String>| {
            let revoked = Cell::new(false);
            let result = connect_macos_inner(
                &paths,
                "https://edge.example",
                "bootstrap-enrollment",
                "000000",
                None,
                |_, _, _| Err("keychain locked".into()),
                |_, _| Ok(Config::default()),
                |_, _| panic!("config must not be written"),
                recording_revoke(DEVICE.to_owned(), &revoked, move |_, _, _| outcome()),
                |_, _| panic!("nothing was stored"),
                |_, _, _, _| panic!("activation must not run"),
                |_| panic!("no previous Link"),
                |_, _, _, _| {
                    Ok(EnrolledCredential {
                        device_id: DEVICE.into(),
                        workstation_id: DEVICE.into(),
                        auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                            SECRET,
                        ),
                        recovered_existing: false,
                        credential_persisted: false,
                        pairing_transport: None,
                        link_upstream_origin: None,
                    })
                },
                true,
            );
            assert!(result.is_err());
            revoked.get()
        };
        assert!(adopt(|| Ok(true)));
        assert!(!adopt(|| Ok(false)));
        assert!(!adopt(|| Err("network".into())));

        let revoked = Cell::new(false);
        let other = recording_revoke(DEVICE.to_owned(), &revoked, |_, _, _| Ok(true));
        let other_auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(SECRET);
        other(
            "https://edge.example",
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW",
            &other_auth,
        )
        .unwrap();
        assert!(!revoked.get(), "revoking another identity is not proof");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn connect_macos_inner_rolls_back_whole_transaction_on_reconcile_failure() {
        use std::cell::RefCell;
        use std::rc::Rc;

        const OLD_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const NEW_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
        const DEVICE_SECRET: &str =
            "devsec_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        let dir = env::temp_dir().join(format!(
            "herdr-worker-connect-transaction-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();

        // Config file carries the OLD device binding before the transaction.
        let config_path = dir.join("config.json");
        let previous_config = Config {
            edge_public_origin: Some("https://old.example".to_owned()),
            edge_device_id: Some(OLD_DEVICE_ID.to_owned()),
            ..Config::default()
        };
        fs::write(&config_path, previous_config.render()).unwrap();

        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: config_path.clone(),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // current_account() reads the real USER env var; use it for assertions.
        let account = current_account().unwrap();
        let account_for_store = account.clone();
        let account_for_delete = account.clone();

        let revoke_calls = Rc::new(RefCell::new(0));
        let delete_calls = Rc::new(RefCell::new(0));
        let activation_calls = Rc::new(RefCell::new(0));
        let reconcile_calls = Rc::new(RefCell::new(0));
        let writes = Rc::new(RefCell::new(Vec::<Config>::new()));
        let revoke_calls_hook = revoke_calls.clone();
        let delete_calls_hook = delete_calls.clone();
        let activation_calls_hook = activation_calls.clone();
        let reconcile_calls_hook = reconcile_calls.clone();
        let writes_hook = writes.clone();

        let store_secret = move |service: &str,
                                 acct: &str,
                                 _secret: &crate::device_auth::DeviceAuthMaterial|
              -> Result<(), String> {
            assert_eq!(service, format!("herdr-edge-link-{NEW_DEVICE_ID}"));
            assert_eq!(acct, account_for_store);
            Ok(())
        };
        let load_config = |path: &Path, instance: &InstanceId| -> Result<Config, String> {
            Config::load_for_instance(path, instance)
        };
        let write_config = move |_paths: &RuntimePaths, config: &Config| -> Result<(), String> {
            writes_hook.borrow_mut().push(config.clone());
            Ok(())
        };
        let revoke = move |origin: &str,
                           device: &str,
                           secret: &crate::device_auth::DeviceAuthMaterial|
              -> Result<bool, String> {
            assert_eq!(origin, "https://edge.example");
            assert_eq!(device, NEW_DEVICE_ID);
            assert_eq!(secret.expose_bearer_for_store(), DEVICE_SECRET);
            *revoke_calls_hook.borrow_mut() += 1;
            Ok(true)
        };
        let delete = move |service: &str, acct: &str| -> Result<(), String> {
            assert_eq!(service, format!("herdr-edge-link-{NEW_DEVICE_ID}"));
            assert_eq!(acct, account_for_delete);
            *delete_calls_hook.borrow_mut() += 1;
            Ok(())
        };
        let activate = move |_paths: &RuntimePaths,
                             _recovered_existing: bool,
                             _device_id: &str,
                             _keychain_service: &str|
              -> Result<(), String> {
            *activation_calls_hook.borrow_mut() += 1;
            Err("simulated activation failure".to_owned())
        };
        let reconcile = move |_paths: &RuntimePaths| -> Result<(), String> {
            *reconcile_calls_hook.borrow_mut() += 1;
            Ok(())
        };
        let consume = move |origin: &str, id: &str, code: &str, name: Option<&str>| {
            assert_eq!(origin, "https://edge.example");
            assert_eq!(
                id,
                "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert_eq!(code, "123456");
            assert_eq!(name, None);
            Ok(EnrolledCredential {
                device_id: NEW_DEVICE_ID.to_owned(),
                workstation_id: NEW_DEVICE_ID.to_owned(),
                auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    DEVICE_SECRET,
                ),
                recovered_existing: false,
                credential_persisted: false,
                pairing_transport: None,
                link_upstream_origin: None,
            })
        };

        let result = connect_macos_inner(
            &paths,
            "https://edge.example",
            "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123456",
            None,
            store_secret,
            load_config,
            write_config,
            revoke,
            delete,
            activate,
            reconcile,
            consume,
            false,
        );

        // The transaction must fail closed with rollback evidence.
        let error = result.unwrap_err();
        assert!(error.contains("could not be activated"));
        assert!(error.contains("revoked=true"));
        assert!(error.contains("keychain_deleted=true"));
        assert!(error.contains("config_restored=true"));
        assert!(error.contains("link_reconciled=true"));
        assert!(!error.contains("devsec_"));
        assert!(!error.contains("enroll_"));

        // Remote revoke + Keychain delete happened exactly once, in the rollback.
        assert_eq!(*revoke_calls.borrow(), 1);
        assert_eq!(*delete_calls.borrow(), 1);
        assert_eq!(*activation_calls.borrow(), 1);
        // Reconcile-back runs once after restoring the old config.
        assert_eq!(*reconcile_calls.borrow(), 1);

        // Final write must be the OLD config: old id present, new id absent.
        let final_writes = writes.borrow();
        assert_eq!(final_writes.len(), 2);
        assert_eq!(
            final_writes[0].edge_device_id.as_deref(),
            Some(NEW_DEVICE_ID)
        );
        assert_eq!(
            final_writes[1].edge_device_id.as_deref(),
            Some(OLD_DEVICE_ID)
        );
        assert_ne!(
            final_writes[1].edge_device_id.as_deref(),
            Some(NEW_DEVICE_ID)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovered_existing_store_failure_never_revokes_device() {
        use std::cell::Cell;
        use std::rc::Rc;

        const DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const DEVICE_SECRET: &str =
            "devsec_dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let dir = env::temp_dir().join(format!(
            "herdr-worker-recovery-store-failure-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let previous_config = Config {
            edge_public_origin: Some("https://edge.example".to_owned()),
            edge_device_id: Some(DEVICE_ID.to_owned()),
            ..Config::default()
        };
        let revoke_calls = Rc::new(Cell::new(0_u32));
        let delete_calls = Rc::new(Cell::new(0_u32));
        let revoke_calls_hook = revoke_calls.clone();
        let delete_calls_hook = delete_calls.clone();
        let load_config = move |_: &Path, _: &InstanceId| Ok(previous_config.clone());
        let store_secret =
            |_: &str, _: &str, _: &crate::device_auth::DeviceAuthMaterial| -> Result<(), String> {
                Err("simulated Keychain write failure".to_owned())
            };
        let write_config = |_: &RuntimePaths, _: &Config| Ok(());
        let revoke = move |_: &str,
                           _: &str,
                           _: &crate::device_auth::DeviceAuthMaterial|
              -> Result<bool, String> {
            revoke_calls_hook.set(revoke_calls_hook.get() + 1);
            Ok(true)
        };
        let delete = move |_: &str, _: &str| -> Result<(), String> {
            delete_calls_hook.set(delete_calls_hook.get() + 1);
            Ok(())
        };
        let activate = |_: &RuntimePaths, _: bool, _: &str, _: &str| Ok(());
        let reconcile = |_: &RuntimePaths| Ok(());
        let consume = |_: &str, _: &str, _: &str, _: Option<&str>| {
            Ok(EnrolledCredential {
                device_id: DEVICE_ID.to_owned(),
                workstation_id: DEVICE_ID.to_owned(),
                auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    DEVICE_SECRET,
                ),
                recovered_existing: true,
                credential_persisted: false,
                pairing_transport: None,
                link_upstream_origin: None,
            })
        };

        let error = connect_macos_inner(
            &paths,
            "https://edge.example",
            "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "000000",
            None,
            store_secret,
            load_config,
            write_config,
            revoke,
            delete,
            activate,
            reconcile,
            consume,
            false,
        )
        .unwrap_err();

        assert!(error.contains("device was not revoked"));
        assert!(error.contains("another recovery pairing"));
        assert!(!error.contains("devsec_"));
        assert_eq!(revoke_calls.get(), 0);
        assert_eq!(delete_calls.get(), 0);
    }

    #[test]
    fn recovered_existing_activation_failure_preserves_device_and_credential() {
        use std::cell::Cell;
        use std::rc::Rc;

        const DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const DEVICE_SECRET: &str =
            "devsec_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let dir = env::temp_dir().join(format!(
            "herdr-worker-recovery-activation-failure-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let previous_config = Config {
            edge_public_origin: Some("https://edge.example".to_owned()),
            edge_device_id: Some(DEVICE_ID.to_owned()),
            ..Config::default()
        };
        let store_calls = Rc::new(Cell::new(0_u32));
        let revoke_calls = Rc::new(Cell::new(0_u32));
        let delete_calls = Rc::new(Cell::new(0_u32));
        let reconcile_calls = Rc::new(Cell::new(0_u32));
        let store_hook = store_calls.clone();
        let revoke_hook = revoke_calls.clone();
        let delete_hook = delete_calls.clone();
        let reconcile_hook = reconcile_calls.clone();
        let load_config = move |_: &Path, _: &InstanceId| Ok(previous_config.clone());
        let store_secret = move |service: &str,
                                 _: &str,
                                 secret: &crate::device_auth::DeviceAuthMaterial|
              -> Result<(), String> {
            assert_eq!(service, format!("herdr-edge-link-{DEVICE_ID}"));
            assert_eq!(secret.expose_bearer_for_store(), DEVICE_SECRET);
            store_hook.set(store_hook.get() + 1);
            Ok(())
        };
        let write_config = |_: &RuntimePaths, config: &Config| -> Result<(), String> {
            assert_eq!(config.edge_device_id.as_deref(), Some(DEVICE_ID));
            Ok(())
        };
        let revoke = move |_: &str,
                           _: &str,
                           _: &crate::device_auth::DeviceAuthMaterial|
              -> Result<bool, String> {
            revoke_hook.set(revoke_hook.get() + 1);
            Ok(true)
        };
        let delete = move |_: &str, _: &str| -> Result<(), String> {
            delete_hook.set(delete_hook.get() + 1);
            Ok(())
        };
        let activate = |_: &RuntimePaths,
                        recovered_existing: bool,
                        device_id: &str,
                        keychain_service: &str|
         -> Result<(), String> {
            assert!(recovered_existing);
            assert_eq!(device_id, DEVICE_ID);
            assert_eq!(keychain_service, format!("herdr-edge-link-{DEVICE_ID}"));
            Err("simulated activation failure".to_owned())
        };
        let reconcile = move |_: &RuntimePaths| -> Result<(), String> {
            reconcile_hook.set(reconcile_hook.get() + 1);
            Ok(())
        };
        let consume = |_: &str, _: &str, _: &str, _: Option<&str>| {
            Ok(EnrolledCredential {
                device_id: DEVICE_ID.to_owned(),
                workstation_id: DEVICE_ID.to_owned(),
                auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    DEVICE_SECRET,
                ),
                // Deliberately false: the local same-device binding is the
                // mixed-version safety fence when an older Edge omits the bit.
                recovered_existing: false,
                credential_persisted: false,
                pairing_transport: None,
                link_upstream_origin: None,
            })
        };

        let error = connect_macos_inner(
            &paths,
            "https://edge.example",
            "pair_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "000000",
            None,
            store_secret,
            load_config,
            write_config,
            revoke,
            delete,
            activate,
            reconcile,
            consume,
            false,
        )
        .unwrap_err();

        assert!(error.contains("device was not revoked"));
        assert!(error.contains("credential/config were preserved"));
        assert!(!error.contains("devsec_"));
        assert_eq!(store_calls.get(), 1);
        assert_eq!(revoke_calls.get(), 0);
        assert_eq!(delete_calls.get(), 0);
        assert_eq!(reconcile_calls.get(), 0);
    }

    #[test]
    fn connect_macos_inner_success_consumes_exact_pairing_and_persists() {
        use std::cell::RefCell;
        use std::rc::Rc;

        const NEW_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
        const DEVICE_SECRET: &str =
            "devsec_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        let dir = env::temp_dir().join(format!(
            "herdr-worker-connect-success-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.json");
        let paths = crate::paths::RuntimePaths {
            config_dir: dir.clone(),
            config_file: config_path.clone(),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        let account = current_account().unwrap();
        let account_for_store = account.clone();
        let consume_calls = Rc::new(RefCell::new(0));
        let writes = Rc::new(RefCell::new(Vec::<Config>::new()));
        let consume_calls_hook = consume_calls.clone();
        let writes_hook = writes.clone();

        let store_secret = move |service: &str,
                                 acct: &str,
                                 secret: &crate::device_auth::DeviceAuthMaterial|
              -> Result<(), String> {
            assert_eq!(service, format!("herdr-edge-link-{NEW_DEVICE_ID}"));
            assert_eq!(acct, account_for_store);
            assert_eq!(secret.expose_bearer_for_store(), DEVICE_SECRET);
            Ok(())
        };
        let load_config = |path: &Path, instance: &InstanceId| -> Result<Config, String> {
            Config::load_for_instance(path, instance)
        };
        let write_config = move |_paths: &RuntimePaths, config: &Config| -> Result<(), String> {
            writes_hook.borrow_mut().push(config.clone());
            Ok(())
        };
        let revoke = |_: &str,
                      _: &str,
                      _: &crate::device_auth::DeviceAuthMaterial|
         -> Result<bool, String> { Ok(true) };
        let delete = |_: &str, _: &str| -> Result<(), String> { Ok(()) };
        let activate =
            |_: &RuntimePaths, _: bool, _: &str, _: &str| -> Result<(), String> { Ok(()) };
        let reconcile = |_paths: &RuntimePaths| -> Result<(), String> { Ok(()) };
        let consume = move |origin: &str, id: &str, code: &str, name: Option<&str>| {
            assert_eq!(origin, "https://edge.example");
            assert_eq!(
                id,
                "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert_eq!(code, "000000");
            assert_eq!(name, Some("mac-b"));
            *consume_calls_hook.borrow_mut() += 1;
            Ok(EnrolledCredential {
                device_id: NEW_DEVICE_ID.to_owned(),
                workstation_id: NEW_DEVICE_ID.to_owned(),
                auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                    DEVICE_SECRET,
                ),
                recovered_existing: false,
                credential_persisted: false,
                pairing_transport: None,
                link_upstream_origin: None,
            })
        };

        let result = connect_macos_inner(
            &paths,
            "https://edge.example",
            "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "000000",
            Some("mac-b"),
            store_secret,
            load_config,
            write_config,
            revoke,
            delete,
            activate,
            reconcile,
            consume,
            false,
        );

        assert!(result.is_ok());
        assert_eq!(*consume_calls.borrow(), 1);
        // The new config (with the new device id) is written exactly once.
        let final_writes = writes.borrow();
        assert_eq!(final_writes.len(), 1);
        assert_eq!(
            final_writes[0].edge_device_id.as_deref(),
            Some(NEW_DEVICE_ID)
        );
        assert_eq!(
            final_writes[0].edge_public_origin.as_deref(),
            Some("https://edge.example")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod platform_account_selector_tests {
    use super::*;

    /// user owner | Given two active connectors and one revoked connector sharing labels | When a grant selector is resolved | Then only an unambiguous active label or an explicit conn_ id is accepted
    #[test]
    fn user_owner_given_labeled_connectors_when_selector_resolved_then_unambiguous_active_only() {
        let inventory = json!({
            "connectors": [
                {"connector_id": "conn_active_one", "status": "active", "platform_account": "grokbot-owner@example.com"},
                {"connector_id": "conn_active_two", "status": "active", "platform_account": "grokbot-owner@example.com"},
                {"connector_id": "conn_revoked", "status": "revoked", "platform_account": "chatgpt-owner@example.com"},
                {"connector_id": "conn_chatgpt", "status": "active", "platform_account": "chatgpt-owner@example.com"}
            ]
        });
        assert_eq!(
            select_active_connector_id("chatgpt-owner@example.com", &inventory).unwrap(),
            "conn_chatgpt"
        );
        assert_eq!(
            select_active_connector_id("conn_explicit_id1", &inventory).unwrap(),
            "conn_explicit_id1"
        );
        assert!(select_active_connector_id("grokbot-owner@example.com", &inventory).is_err());
        assert!(select_active_connector_id("claude-missing@example.com", &inventory).is_err());
        assert!(select_active_connector_id("Cursor", &inventory).is_err());
    }

    #[test]
    fn render_connector_inventory_reports_duplicate_platform_hygiene_and_stale_candidates() {
        let now = 30 * 24 * 60 * 60 * 1_000_u64;
        let twenty_days_ago = now - 20 * 24 * 60 * 60 * 1_000;
        let one_hour_ago = now - 60 * 60 * 1_000;
        let rendered = render_connector_inventory(
            json!({
                "ok": true,
                "connectors": [
                    {
                        "connector_id": "conn_primary0001",
                        "client_id": "https://chatgpt.com/oauth/client.json",
                        "connector_name": "ChatGPT",
                        "created_at_ms": twenty_days_ago,
                        "last_used_at_ms": one_hour_ago,
                        "status": "active"
                    },
                    {
                        "connector_id": "conn_stale000002",
                        "client_id": "https://chatgpt.com/oauth/client.json",
                        "connector_name": "ChatGPT",
                        "created_at_ms": twenty_days_ago,
                        "last_used_at_ms": null,
                        "status": "active"
                    }
                ]
            }),
            now,
            false,
        );
        assert_eq!(
            rendered["connectors"][0]["routing_hygiene"]["status"],
            "primary_active"
        );
        assert_eq!(
            rendered["connectors"][1]["routing_hygiene"]["status"],
            "stale_duplicate_candidate"
        );
        assert_eq!(
            rendered["connectors"][1]["routing_hygiene"]["prune_recommended"],
            true
        );
        let summary = &rendered["routing_hygiene_summary"];
        assert_eq!(
            summary["duplicate_platform_groups"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            summary["stale_connector_candidates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            summary["stale_connector_candidates"][0]["connector_id"],
            "conn_stale000002"
        );
    }
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod pairing_via_relay_tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    fn ensure_rustls_provider() {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
    }

    struct TestPki {
        dir: PathBuf,
        ca_pem: Vec<u8>,
    }

    impl TestPki {
        fn new(label: &str) -> Self {
            let dir = env::temp_dir().join(format!(
                "herdr-e1b-pki-{label}-{}-{}",
                std::process::id(),
                now_ms()
            ));
            fs::create_dir_all(&dir).unwrap();
            let ca_key = dir.join("ca.key");
            let ca_pem_path = dir.join("ca.pem");
            let status = Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-keyout",
                    ca_key.to_str().unwrap(),
                    "-out",
                    ca_pem_path.to_str().unwrap(),
                    "-days",
                    "1",
                    "-subj",
                    &format!("/CN=Herdr Test CA {label}"),
                    "-addext",
                    "basicConstraints=critical,CA:TRUE",
                    "-addext",
                    "keyUsage=critical,keyCertSign,cRLSign",
                ])
                .output()
                .expect("openssl must be installed for TLS tests");
            assert!(
                status.status.success(),
                "openssl CA generation failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            let ca_pem = fs::read(&ca_pem_path).unwrap();
            Self { dir, ca_pem }
        }

        fn server_config(&self, host: &str) -> Arc<rustls::ServerConfig> {
            ensure_rustls_provider();
            let key_pem = self.dir.join(format!("{host}.key.pem"));
            let key_der = self.dir.join(format!("{host}.key.der"));
            let csr_path = self.dir.join(format!("{host}.csr"));
            let ext_path = self.dir.join(format!("{host}.ext"));
            let crt_pem = self.dir.join(format!("{host}.crt.pem"));
            let crt_der = self.dir.join(format!("{host}.crt.der"));
            let ca_key = self.dir.join("ca.key");
            let ca_pem_path = self.dir.join("ca.pem");
            fs::write(
                &ext_path,
                format!(
                    "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:{host}\n"
                ),
            )
            .unwrap();

            let out = Command::new("openssl")
                .args([
                    "req",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-keyout",
                    key_pem.to_str().unwrap(),
                    "-out",
                    csr_path.to_str().unwrap(),
                    "-subj",
                    &format!("/CN={host}"),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "csr failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let out = Command::new("openssl")
                .args([
                    "pkcs8",
                    "-topk8",
                    "-nocrypt",
                    "-in",
                    key_pem.to_str().unwrap(),
                    "-outform",
                    "DER",
                    "-out",
                    key_der.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "pkcs8 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let out = Command::new("openssl")
                .args([
                    "x509",
                    "-req",
                    "-in",
                    csr_path.to_str().unwrap(),
                    "-CA",
                    ca_pem_path.to_str().unwrap(),
                    "-CAkey",
                    ca_key.to_str().unwrap(),
                    "-CAcreateserial",
                    "-out",
                    crt_pem.to_str().unwrap(),
                    "-days",
                    "1",
                    "-extfile",
                    ext_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "x509 sign failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let out = Command::new("openssl")
                .args([
                    "x509",
                    "-in",
                    crt_pem.to_str().unwrap(),
                    "-outform",
                    "DER",
                    "-out",
                    crt_der.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "x509 der failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            let cert = CertificateDer::from(fs::read(&crt_der).unwrap());
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(fs::read(&key_der).unwrap()));
            let config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap();
            Arc::new(config)
        }
    }

    impl Drop for TestPki {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    struct ParsedHttpRequest {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    enum HttpAction {
        Respond {
            status: u16,
            reason: &'static str,
            headers: Vec<(&'static str, &'static str)>,
            body: Vec<u8>,
        },
        DropConnection,
    }

    fn read_http1_request<S: Read>(stream: &mut S) -> Option<ParsedHttpRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > 64 * 1024 {
                return None;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();
        let mut headers = BTreeMap::new();
        let mut content_length = 0_usize;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key == "content-length" {
                    content_length = val.parse::<usize>().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_length);
        Some(ParsedHttpRequest {
            method,
            target,
            headers,
            body,
        })
    }

    struct LocalTlsServer {
        port: u16,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LocalTlsServer {
        fn start<F>(tls_config: Arc<rustls::ServerConfig>, handler: F) -> Self
        where
            F: Fn(ParsedHttpRequest) -> HttpAction + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handler = Arc::new(handler);
            let handle = thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let tls_config = tls_config.clone();
                            let handler = handler.clone();
                            thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                                let Ok(conn) = rustls::ServerConnection::new(tls_config) else {
                                    return;
                                };
                                let mut tls = rustls::StreamOwned::new(conn, stream);
                                let Some(req) = read_http1_request(&mut tls) else {
                                    return;
                                };
                                match handler(req) {
                                    HttpAction::DropConnection => {
                                        drop(tls);
                                    }
                                    HttpAction::Respond {
                                        status,
                                        reason,
                                        headers,
                                        body,
                                    } => {
                                        let mut raw = format!(
                                            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                            body.len()
                                        );
                                        for (k, v) in headers {
                                            raw.push_str(&format!("{k}: {v}\r\n"));
                                        }
                                        raw.push_str("\r\n");
                                        let _ = tls.write_all(raw.as_bytes());
                                        let _ = tls.write_all(&body);
                                        let _ = tls.flush();
                                    }
                                }
                            });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LocalTlsServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// A port that is dead by construction: below the Linux (32768+) and macOS
    /// (49152+) ephemeral allocation ranges, so no auto-assigned test server
    /// can ever occupy it, and no fixture ever binds it. Probe-bind-release
    /// ephemeral ports race every parallel test binary on the machine: another
    /// `TcpListener::bind("127.0.0.1:0")` can land on the just-released port
    /// before the client connects, silently turning a "must be unreachable"
    /// fixture into a live server (and hanging TLS preflights on a peer that
    /// accepts but never answers).
    fn dead_loopback_port() -> u16 {
        25601
    }

    #[derive(Clone, Copy)]
    enum FakeEdgeMode {
        Healthy,
        CommitThenDrop,
        HealthHttp500,
        HealthRedirect,
        ConsumeHttp500NoCode,
        ConsumeOkFalse,
    }

    struct FakeEdgeState {
        mode: Mutex<FakeEdgeMode>,
        health_hits: AtomicUsize,
        consume_hits: AtomicUsize,
        committed_devices: Mutex<Vec<String>>,
        recovered_existing: AtomicBool,
        link_upstream_origin: Mutex<Option<Value>>,
    }

    impl FakeEdgeState {
        fn new(mode: FakeEdgeMode) -> Arc<Self> {
            Arc::new(Self {
                mode: Mutex::new(mode),
                health_hits: AtomicUsize::new(0),
                consume_hits: AtomicUsize::new(0),
                committed_devices: Mutex::new(Vec::new()),
                recovered_existing: AtomicBool::new(false),
                link_upstream_origin: Mutex::new(None),
            })
        }

        fn reset(&self, mode: FakeEdgeMode) {
            *self.mode.lock().unwrap() = mode;
            self.health_hits.store(0, Ordering::SeqCst);
            self.consume_hits.store(0, Ordering::SeqCst);
            self.committed_devices.lock().unwrap().clear();
            self.recovered_existing.store(false, Ordering::SeqCst);
            *self.link_upstream_origin.lock().unwrap() = None;
        }
    }

    const TEST_PAIRING_ID: &str =
        "pair_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TEST_DEVICE_ID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    const TEST_DEVICE_SECRET: &str =
        "devsec_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const TEST_CODE: &str = "654321";

    fn start_fake_edge(
        tls_config: Arc<rustls::ServerConfig>,
        state: Arc<FakeEdgeState>,
    ) -> LocalTlsServer {
        LocalTlsServer::start(tls_config, move |req| {
            match (req.method.as_str(), req.target.as_str()) {
                ("GET", "/health") => {
                    state.health_hits.fetch_add(1, Ordering::SeqCst);
                    let mode = *state.mode.lock().unwrap();
                    if matches!(mode, FakeEdgeMode::HealthHttp500) {
                        return HttpAction::Respond {
                            status: 500,
                            reason: "Internal Server Error",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"edge_unhealthy"}"#.to_vec(),
                        };
                    }
                    if matches!(mode, FakeEdgeMode::HealthRedirect) {
                        return HttpAction::Respond {
                            status: 307,
                            reason: "Temporary Redirect",
                            headers: vec![("Location", "/health-redirected")],
                            body: Vec::new(),
                        };
                    }
                    let body = serde_json::to_vec(&json!({
                        "ok": true,
                        "service": "herdr-edge-test",
                        "currentRuntimeContractEpoch": crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                        "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
                    }))
                    .unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                ("GET", "/health-redirected") => {
                    let body = serde_json::to_vec(&json!({
                        "ok": true,
                        "service": "herdr-edge-test",
                        "currentRuntimeContractEpoch": crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                        "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
                    }))
                    .unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                ("POST", "/devices/pairings/consume") => {
                    let count = state.consume_hits.fetch_add(1, Ordering::SeqCst);
                    let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    if count > 0 {
                        return HttpAction::Respond {
                            status: 409,
                            reason: "Conflict",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"pairing_already_used"}"#.to_vec(),
                        };
                    }
                    assert_eq!(
                        parsed.get("pairing_id").and_then(Value::as_str),
                        Some(TEST_PAIRING_ID)
                    );
                    assert_eq!(parsed.get("code").and_then(Value::as_str), Some(TEST_CODE));
                    let mode = *state.mode.lock().unwrap();
                    if matches!(mode, FakeEdgeMode::ConsumeHttp500NoCode) {
                        return HttpAction::Respond {
                            status: 500,
                            reason: "Internal Server Error",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false}"#.to_vec(),
                        };
                    }
                    if matches!(mode, FakeEdgeMode::ConsumeOkFalse) {
                        return HttpAction::Respond {
                            status: 200,
                            reason: "OK",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"invalid_code"}"#.to_vec(),
                        };
                    }
                    state
                        .committed_devices
                        .lock()
                        .unwrap()
                        .push(TEST_DEVICE_ID.to_owned());
                    if matches!(mode, FakeEdgeMode::CommitThenDrop) {
                        return HttpAction::DropConnection;
                    }
                    let mut payload = json!({
                        "ok": true,
                        "device_id": TEST_DEVICE_ID,
                        "workstation_id": TEST_DEVICE_ID,
                        "device_secret": TEST_DEVICE_SECRET,
                        "recovered_existing": state.recovered_existing.load(Ordering::SeqCst),
                    });
                    if let Some(upstream) = state.link_upstream_origin.lock().unwrap().clone() {
                        payload["link_upstream_origin"] = upstream;
                    }
                    let body = serde_json::to_vec(&payload).unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                _ => HttpAction::Respond {
                    status: 404,
                    reason: "Not Found",
                    headers: vec![("Content-Type", "application/json")],
                    body: br#"{"ok":false,"code":"not_found"}"#.to_vec(),
                },
            }
        })
    }

    #[derive(Clone)]
    enum FakeRelayMode {
        Forward,
        RateLimited,
        UpstreamUnreachable,
    }

    struct FakeRelayState {
        mode: Mutex<FakeRelayMode>,
        health_hits: AtomicUsize,
        consume_hits: AtomicUsize,
        allowlist: Mutex<BTreeMap<String, String>>,
    }

    impl FakeRelayState {
        fn new(allowed_host: &str, upstream_origin: String) -> Arc<Self> {
            let mut allowlist = BTreeMap::new();
            allowlist.insert(allowed_host.to_owned(), upstream_origin);
            Arc::new(Self {
                mode: Mutex::new(FakeRelayMode::Forward),
                health_hits: AtomicUsize::new(0),
                consume_hits: AtomicUsize::new(0),
                allowlist: Mutex::new(allowlist),
            })
        }

        fn reset(&self, mode: FakeRelayMode) {
            *self.mode.lock().unwrap() = mode;
            self.health_hits.store(0, Ordering::SeqCst);
            self.consume_hits.store(0, Ordering::SeqCst);
        }
    }

    fn start_fake_relay(
        tls_config: Arc<rustls::ServerConfig>,
        ca_pem: Vec<u8>,
        state: Arc<FakeRelayState>,
    ) -> LocalTlsServer {
        LocalTlsServer::start(tls_config, move |req| {
            if req.method == "GET" && req.target == "/health" {
                state.health_hits.fetch_add(1, Ordering::SeqCst);
                return HttpAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Content-Type", "application/json")],
                    body: br#"{"status":"ok","service":"herdr-relay-deno","version":"test"}"#
                        .to_vec(),
                };
            }
            let Some(rest) = req.target.strip_prefix("/v1/pairing/") else {
                return HttpAction::Respond {
                    status: 404,
                    reason: "Not Found",
                    headers: vec![],
                    body: b"not found".to_vec(),
                };
            };
            let Some(edge_host) = rest.strip_suffix("/consume") else {
                return HttpAction::Respond {
                    status: 404,
                    reason: "Not Found",
                    headers: vec![],
                    body: b"not found".to_vec(),
                };
            };
            if req.method != "POST" || req.target.contains('?') {
                return HttpAction::Respond {
                    status: 405,
                    reason: "Method Not Allowed",
                    headers: vec![],
                    body: b"Method Not Allowed".to_vec(),
                };
            }
            state.consume_hits.fetch_add(1, Ordering::SeqCst);
            // Enforce E1-interface.md: strip caller auth/cookie, reject oversize > 8 KiB.
            assert!(!req.headers.contains_key("authorization"));
            assert!(!req.headers.contains_key("cookie"));
            assert!(req.body.len() <= PAIRING_CONSUME_MAX_REQUEST_BYTES);

            match state.mode.lock().unwrap().clone() {
                FakeRelayMode::RateLimited => {
                    return HttpAction::Respond {
                        status: 429,
                        reason: "Too Many Requests",
                        headers: vec![
                            ("Content-Type", "application/json"),
                            (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                        ],
                        body: br#"{"ok":false,"code":"pairing_rate_limited","delivery_state":"not_delivered"}"#.to_vec(),
                    };
                }
                FakeRelayMode::UpstreamUnreachable => {
                    return HttpAction::Respond {
                        status: 502,
                        reason: "Bad Gateway",
                        headers: vec![
                            ("Content-Type", "application/json"),
                            (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                        ],
                        body: br#"{"ok":false,"code":"relay_upstream_unreachable","delivery_state":"not_delivered"}"#.to_vec(),
                    };
                }
                FakeRelayMode::Forward => {}
            }

            let upstream_origin = state.allowlist.lock().unwrap().get(edge_host).cloned();
            let Some(upstream_origin) = upstream_origin else {
                return HttpAction::Respond {
                    status: 403,
                    reason: "Forbidden",
                    headers: vec![
                        ("Content-Type", "application/json"),
                        (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                    ],
                    body: br#"{"ok":false,"code":"pairing_upstream_not_allowed","delivery_state":"not_delivered"}"#.to_vec(),
                };
            };

            let upstream_opts = crate::worker_bootstrap::PairingClientOptions {
                connect_timeout: Duration::from_secs(2),
                request_timeout: Duration::from_secs(3),
                allow_system_fallbacks: false,
                extra_root_ca_pem: Some(ca_pem.clone()),
                dns_overrides: vec![(
                    edge_host.to_owned(),
                    vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)],
                )],
                test_proxy_url: None,
            };
            let client =
                crate::worker_bootstrap::build_pairing_http_client(&upstream_opts).unwrap();
            let upstream_url = format!("{upstream_origin}/devices/pairings/consume");
            match client
                .post(&upstream_url)
                .header(CONTENT_TYPE, "application/json")
                .body(req.body)
                .send()
            {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let bytes = resp.bytes().map(|b| b.to_vec()).unwrap_or_default();
                    HttpAction::Respond {
                        status,
                        reason: "OK",
                        headers: vec![
                            ("Content-Type", "application/json"),
                            (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                        ],
                        body: bytes,
                    }
                }
                Err(err) => {
                    if crate::worker_bootstrap::classify_reqwest_error(&err)
                        == crate::worker_bootstrap::EdgePreflightFailureKind::UnreachableBeforeSend
                    {
                        HttpAction::Respond {
                            status: 502,
                            reason: "Bad Gateway",
                            headers: vec![
                                ("Content-Type", "application/json"),
                                (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                            ],
                            body: br#"{"ok":false,"code":"relay_upstream_unreachable","delivery_state":"not_delivered"}"#.to_vec(),
                        }
                    } else {
                        HttpAction::Respond {
                            status: 504,
                            reason: "Gateway Timeout",
                            headers: vec![
                                ("Content-Type", "application/json"),
                                (RELAY_PAIRING_PATH_HEADER, RELAY_PAIRING_PATH_VALUE),
                            ],
                            body: br#"{"ok":false,"code":"relay_upstream_unknown","delivery_state":"unknown"}"#.to_vec(),
                        }
                    }
                }
            }
        })
    }

    fn test_client_options(ca_pem: &[u8]) -> crate::worker_bootstrap::PairingClientOptions {
        crate::worker_bootstrap::PairingClientOptions {
            connect_timeout: Duration::from_secs(2),
            request_timeout: Duration::from_secs(3),
            allow_system_fallbacks: false,
            extra_root_ca_pem: Some(ca_pem.to_vec()),
            dns_overrides: vec![
                (
                    "edge.test".to_owned(),
                    vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)],
                ),
                (
                    "unmapped.test".to_owned(),
                    vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)],
                ),
                (
                    "relay.test".to_owned(),
                    vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443)],
                ),
            ],
            test_proxy_url: None,
        }
    }

    /// user operator | Given direct Edge is blocked while a built-in relay can reach Edge | When worker connect opts in via --pairing-via-relay | Then one device and one isolated credential binding are persisted with canonical origin unchanged, and direct-reachable skips the relay
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_blocked_direct_edge_when_pairing_via_relay_opted_in_then_one_device_and_credential_persisted_with_canonical_origin()
     {
        // Verify opt-in env/flag gating and default_embedded_relays URL derivation.
        assert!(!pairing_via_relay_enabled(false, None));
        assert!(!pairing_via_relay_enabled(false, Some("0")));
        assert!(!pairing_via_relay_enabled(false, Some("true")));
        assert!(pairing_via_relay_enabled(false, Some("1")));
        assert!(pairing_via_relay_enabled(true, None));

        let embedded = crate::link::ladder::default_embedded_relays();
        assert_eq!(embedded.len(), 2);
        let (deno_health, deno_consume) =
            relay_pairing_urls(&embedded[0], "edge.example.com").unwrap();
        assert_eq!(
            deno_health.as_str(),
            "https://relay.herdr-mcp.deno.net/health"
        );
        assert_eq!(
            deno_consume.as_str(),
            "https://relay.herdr-mcp.deno.net/v1/pairing/edge.example.com/consume"
        );
        let (supa_health, supa_consume) =
            relay_pairing_urls(&embedded[1], "edge.example.com").unwrap();
        assert_eq!(
            supa_health.as_str(),
            "https://sppeaueojvcxifimozqx.supabase.co/functions/v1/herdr-relay/health"
        );
        assert_eq!(
            supa_consume.as_str(),
            "https://sppeaueojvcxifimozqx.supabase.co/functions/v1/herdr-relay/v1/pairing/edge.example.com/consume"
        );

        let pki = TestPki::new("positive");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let relay_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        // Block ONLY client -> fake-Edge by pointing client pairing origin at a closed port,
        // while fake-Relay's static allowlist forwards "edge.test" to the live fake-Edge port.
        let blocked_edge_port = dead_loopback_port();
        let canonical_blocked_origin = format!("https://edge.test:{blocked_edge_port}");
        let dead_relay_port = dead_loopback_port();
        let relays = vec![
            crate::link::ladder::RelayEndpoint {
                id: "deno".to_owned(),
                url: format!("wss://relay.test:{dead_relay_port}/v1"),
                priority: 200,
                weight: 100,
                failure_domain: "deno-deploy".to_owned(),
                enabled: true,
            },
            crate::link::ladder::RelayEndpoint {
                id: "supabase".to_owned(),
                url: format!("wss://relay.test:{}/v1", relay_server.port),
                priority: 200,
                weight: 1,
                failure_domain: "supabase-ap-southeast-1".to_owned(),
                enabled: true,
            },
        ];

        // Temp HOME + isolated file-backed credential store inside temp HOME.
        let temp_home = env::temp_dir().join(format!(
            "herdr-e1b-home-pos-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config_dir = temp_home.join(".config").join("herdr-mcp");
        let cred_dir = config_dir.join("isolated-credentials");
        fs::create_dir_all(&cred_dir).unwrap();
        let paths = RuntimePaths {
            config_dir: config_dir.clone(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: config_dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        let opts = test_client_options(&pki.ca_pem);
        let cred_dir_store = cred_dir.clone();
        let cred_dir_delete = cred_dir.clone();
        let result = connect_macos_inner(
            &paths,
            &canonical_blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("linux-dsw"),
            move |service, account, secret| {
                let path = cred_dir_store.join(format!("{service}__{account}.cred"));
                fs::write(path, secret.expose_bearer_for_store()).map_err(|e| e.to_string())
            },
            Config::load_for_instance,
            write_config_atomic,
            |_, _, _| panic!("revoke_self must not run on successful pairing"),
            move |service, account| {
                let path = cred_dir_delete.join(format!("{service}__{account}.cred"));
                let _ = fs::remove_file(path);
                Ok(())
            },
            |_, _, _, _| Ok(()),
            |_| Ok(()),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        );
        assert!(
            result.is_ok(),
            "expected relay pairing to succeed: {result:?}"
        );

        // Verify positive acceptance invariants:
        // 1) Exactly one device committed on Fake Edge, one consume POST via relay.
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(edge_state.committed_devices.lock().unwrap().len(), 1);
        assert_eq!(relay_state.health_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        // 2) Persisted config has exact device_id and canonical origin unchanged (never relay URL).
        let persisted = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(persisted.edge_device_id.as_deref(), Some(TEST_DEVICE_ID));
        assert_eq!(
            persisted.edge_public_origin.as_deref(),
            Some(canonical_blocked_origin.as_str())
        );

        // 3) Isolated credential store has exactly one credential binding with minted secret.
        let cred_files: Vec<_> = fs::read_dir(&cred_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(cred_files.len(), 1);
        assert!(
            cred_files[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("herdr-edge-link-{TEST_DEVICE_ID}__"))
        );
        assert_eq!(
            fs::read_to_string(&cred_files[0]).unwrap(),
            TEST_DEVICE_SECRET
        );

        // 4) Direct reachable -> relay gets ZERO requests (zero secret-bearing requests).
        edge_state.reset(FakeEdgeMode::Healthy);
        relay_state.reset(FakeRelayMode::Forward);
        let direct_origin = format!("https://edge.test:{}", edge_server.port);
        let direct_enrolled = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("direct-host"),
            true,
            &opts,
            &relays,
        )
        .expect("direct reachable pairing must succeed");
        assert_eq!(
            direct_enrolled.pairing_transport,
            Some(PairingTransport::Direct)
        );
        assert_eq!(direct_enrolled.device_id, TEST_DEVICE_ID);
        assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 1);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 0);

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given opt-in off, direct TLS mismatch, Edge 5xx, commit-then-drop response loss, relay rejections, or post-consume local failure | When worker connect runs | Then it enforces no unauthorized fallback, at most one consume POST across all paths, unknown on ambiguous delivery, and honest remote-registered-local-not-ready guidance
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_pairing_via_relay_failures_when_connecting_then_enforces_no_fallback_single_post_unknown_and_honest_recovery()
     {
        let pki = TestPki::new("negative-main");
        let untrusted_pki = TestPki::new("negative-untrusted");

        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let untrusted_edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let untrusted_edge_server = start_fake_edge(
            untrusted_pki.server_config("edge.test"),
            untrusted_edge_state.clone(),
        );

        let relay1_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay1_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay1_state.clone(),
        );
        let relay2_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay2_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay2_state.clone(),
        );

        let relays = vec![
            crate::link::ladder::RelayEndpoint {
                id: "deno".to_owned(),
                url: format!("wss://relay.test:{}/v1", relay1_server.port),
                priority: 200,
                weight: 100,
                failure_domain: "deno-deploy".to_owned(),
                enabled: true,
            },
            crate::link::ladder::RelayEndpoint {
                id: "supabase".to_owned(),
                url: format!("wss://relay.test:{}/v1", relay2_server.port),
                priority: 200,
                weight: 1,
                failure_domain: "supabase-ap-southeast-1".to_owned(),
                enabled: true,
            },
        ];
        let opts = test_client_options(&pki.ca_pem);
        let blocked_origin = format!("https://edge.test:{}", dead_loopback_port());
        let direct_origin = format!("https://edge.test:{}", edge_server.port);

        // (a) No flag -> no relay.
        let err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("preflight"), "unexpected error: {err}");
        assert_eq!(relay1_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay2_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);

        // (b) Direct TLS mismatch (untrusted CA) -> NO fallback to relay.
        let untrusted_origin = format!("https://edge.test:{}", untrusted_edge_server.port);
        let err = consume_pairing_with_options(
            &untrusted_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("delivery_state=not_sent"), "got: {err}");
        assert!(err.contains("forbidden"), "got: {err}");
        assert_eq!(relay1_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(untrusted_edge_state.consume_hits.load(Ordering::SeqCst), 0);

        // (c) Direct Edge HTTP 500 on preflight -> NO fallback to relay.
        edge_state.reset(FakeEdgeMode::HealthHttp500);
        let err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("delivery_state=not_sent"), "got: {err}");
        assert!(err.contains("HTTP 500"), "got: {err}");
        assert_eq!(relay1_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);

        // (d1) Registry commits then response lost VIA RELAY -> 1 consume POST total, CLI reports unknown, no retry on relay2.
        edge_state.reset(FakeEdgeMode::CommitThenDrop);
        relay1_state.reset(FakeRelayMode::Forward);
        relay2_state.reset(FakeRelayMode::Forward);
        let err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("delivery_state=unknown"), "got: {err}");
        assert!(err.contains("relay_upstream_unknown"), "got: {err}");
        assert!(err.contains("herdr-mcp device list"), "got: {err}");
        assert!(!err.contains(TEST_CODE));
        assert!(!err.contains("devsec_"));
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay2_state.consume_hits.load(Ordering::SeqCst), 0);

        // (d2) Registry commits then response lost VIA DIRECT -> 1 consume POST total, CLI reports unknown, relay gets 0 requests.
        edge_state.reset(FakeEdgeMode::CommitThenDrop);
        relay1_state.reset(FakeRelayMode::Forward);
        relay2_state.reset(FakeRelayMode::Forward);
        let err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("delivery_state=unknown"), "got: {err}");
        assert!(!err.contains(TEST_CODE));
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay1_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 0);

        // (e) Relay explicit not_sent classifications (403 unmapped, 429 rate-limited, 502 unreachable before send).
        edge_state.reset(FakeEdgeMode::Healthy);
        relay1_state.reset(FakeRelayMode::Forward);
        let unmapped_origin = format!("https://unmapped.test:{}", dead_loopback_port());
        let err = consume_pairing_with_options(
            &unmapped_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("pairing_upstream_not_allowed"), "got: {err}");
        assert!(err.contains("delivery_state=not_sent"), "got: {err}");
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay1_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay2_state.consume_hits.load(Ordering::SeqCst), 0);

        relay1_state.reset(FakeRelayMode::RateLimited);
        let err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("pairing_rate_limited"), "got: {err}");
        assert!(err.contains("delivery_state=not_sent"), "got: {err}");
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay2_state.consume_hits.load(Ordering::SeqCst), 0);

        relay1_state.reset(FakeRelayMode::UpstreamUnreachable);
        let err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(err.contains("relay_upstream_unreachable"), "got: {err}");
        assert!(err.contains("delivery_state=not_sent"), "got: {err}");
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay2_state.consume_hits.load(Ordering::SeqCst), 0);

        // (f) Post-consume local failures when consumed via relay: remote_registered_local_not_ready,
        // revoked=false (never calls revoke_self), local cleanup follows existing rules, clear operator guidance.
        let temp_home = env::temp_dir().join(format!(
            "herdr-e1b-home-neg-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config_dir = temp_home.join(".config").join("herdr-mcp");
        fs::create_dir_all(&config_dir).unwrap();
        let paths = RuntimePaths {
            config_dir: config_dir.clone(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: config_dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // f1: credential store failure on new device via relay.
        edge_state.reset(FakeEdgeMode::Healthy);
        relay1_state.reset(FakeRelayMode::Forward);
        let revoke_calls = Arc::new(AtomicUsize::new(0));
        let revoke_calls_hook = revoke_calls.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, _| Err("simulated credential store failure".to_owned()),
            Config::load_for_instance,
            write_config_atomic,
            move |_, _, _| {
                revoke_calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            |_, _| Ok(()),
            |_, _, _, _| Ok(()),
            |_| Ok(()),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("revoked=false"), "got: {err}");
        assert!(err.contains("herdr-mcp device list"), "got: {err}");
        assert!(
            err.contains(&format!(
                "herdr-mcp device revoke {TEST_DEVICE_ID} --confirm"
            )),
            "got: {err}"
        );
        assert!(!err.contains("devsec_"));
        assert!(!err.contains(TEST_CODE));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);

        // f2: activation failure on new device via relay cleans up local credential + restores previous config, never claims revocation.
        let prev_device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let prev_cfg = Config {
            edge_public_origin: Some("https://old.example".to_owned()),
            edge_device_id: Some(prev_device.to_owned()),
            ..Config::default()
        };
        write_config_atomic(&paths, &prev_cfg).unwrap();
        edge_state.reset(FakeEdgeMode::Healthy);
        relay1_state.reset(FakeRelayMode::Forward);
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let reconcile_calls = Arc::new(AtomicUsize::new(0));
        let delete_hook = delete_calls.clone();
        let reconcile_hook = reconcile_calls.clone();
        let revoke_hook2 = revoke_calls.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, _| Ok(()),
            Config::load_for_instance,
            write_config_atomic,
            move |_, _, _| {
                revoke_hook2.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            move |_, _| {
                delete_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _, _, _| Err("simulated activation failure".to_owned()),
            move |_| {
                reconcile_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("revoked=false"), "got: {err}");
        assert!(err.contains("keychain_deleted=true"), "got: {err}");
        assert!(err.contains("config_restored=true"), "got: {err}");
        assert!(!err.contains("devsec_"));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
        assert_eq!(delete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
        let restored = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(restored.edge_device_id.as_deref(), Some(prev_device));

        let _ = fs::remove_dir_all(&temp_home);
    }

    struct LocalConnectProxy {
        port: u16,
        connect_hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LocalConnectProxy {
        fn start(upstream_port: u16) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let connect_hits = Arc::new(AtomicUsize::new(0));
            let hits = connect_hits.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut client, _)) => {
                            let hits = hits.clone();
                            thread::spawn(move || {
                                let _ = client.set_nonblocking(false);
                                let _ = client.set_read_timeout(Some(Duration::from_secs(3)));
                                let _ = client.set_write_timeout(Some(Duration::from_secs(3)));
                                let mut buf = Vec::new();
                                let mut chunk = [0_u8; 1024];
                                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    let Ok(n) = client.read(&mut chunk) else {
                                        return;
                                    };
                                    if n == 0 || buf.len() > 16 * 1024 {
                                        return;
                                    }
                                    buf.extend_from_slice(&chunk[..n]);
                                }
                                if !buf.starts_with(b"CONNECT ") {
                                    return;
                                }
                                hits.fetch_add(1, Ordering::SeqCst);
                                let Ok(mut upstream) =
                                    std::net::TcpStream::connect(("127.0.0.1", upstream_port))
                                else {
                                    return;
                                };
                                let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                                let _ = upstream.set_write_timeout(Some(Duration::from_secs(3)));
                                if client
                                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                    .is_err()
                                {
                                    return;
                                }
                                let _ = client.flush();
                                let (Ok(mut c_read), Ok(mut u_write)) =
                                    (client.try_clone(), upstream.try_clone())
                                else {
                                    return;
                                };
                                let forward = thread::spawn(move || {
                                    let _ = io::copy(&mut c_read, &mut u_write);
                                    let _ = u_write.shutdown(std::net::Shutdown::Write);
                                });
                                let _ = io::copy(&mut upstream, &mut client);
                                let _ = client.shutdown(std::net::Shutdown::Write);
                                let _ = forward.join();
                            });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                connect_hits,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LocalConnectProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// user operator | Given neither --pairing-via-relay nor HERDR_MCP_PAIRING_VIA_RELAY=1 is set | When worker connect runs | Then it preserves main client behavior (redirects, proxy fallback on 5xx), main error text, and main success JSON without pairing_transport
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_pairing_via_relay_not_opted_in_when_connecting_then_matches_main_client_errors_and_json()
     {
        let pki = TestPki::new("no-opt-in");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let direct_origin = format!("https://edge.test:{}", edge_server.port);
        let opts = test_client_options(&pki.ca_pem);

        // 1) Success path without opt-in: no pairing_transport / pairing_relay_id in output JSON.
        let enrolled = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("macbook"),
            false,
            &opts,
            &[],
        )
        .expect("no-opt-in direct pairing should succeed");
        assert_eq!(enrolled.device_id, TEST_DEVICE_ID);
        assert_eq!(enrolled.pairing_transport, None);

        let legacy_json = worker_connect_success_json(
            &enrolled.device_id,
            &enrolled.workstation_id,
            &direct_origin,
            &format!("herdr-edge-link-{}", enrolled.device_id),
            enrolled.recovered_existing,
            enrolled.pairing_transport.as_ref(),
        );
        assert_eq!(
            legacy_json,
            json!({
                "ok": true,
                "action": "worker_connect",
                "device_id": TEST_DEVICE_ID,
                "workstation_id": TEST_DEVICE_ID,
                "edge_origin": direct_origin,
                "keychain_service": format!("herdr-edge-link-{TEST_DEVICE_ID}"),
                "pairing_consumed": true,
                "recovered_existing": false,
                "secret_printed": false,
                "service_ready": true,
                "link_ready": true,
                "link_reconciled": true,
            })
        );
        assert!(legacy_json.get("pairing_transport").is_none());
        assert!(legacy_json.get("pairing_relay_id").is_none());

        // Contrast: opt-in direct and opt-in relay DO emit pairing_transport (and pairing_relay_id for relay).
        let opt_in_direct_json = worker_connect_success_json(
            TEST_DEVICE_ID,
            TEST_DEVICE_ID,
            &direct_origin,
            &format!("herdr-edge-link-{TEST_DEVICE_ID}"),
            false,
            Some(&PairingTransport::Direct),
        );
        assert_eq!(
            opt_in_direct_json
                .get("pairing_transport")
                .and_then(Value::as_str),
            Some("direct")
        );
        assert!(opt_in_direct_json.get("pairing_relay_id").is_none());

        let opt_in_relay_json = worker_connect_success_json(
            TEST_DEVICE_ID,
            TEST_DEVICE_ID,
            &direct_origin,
            &format!("herdr-edge-link-{TEST_DEVICE_ID}"),
            false,
            Some(&PairingTransport::Relay("supabase".to_owned())),
        );
        assert_eq!(
            opt_in_relay_json
                .get("pairing_transport")
                .and_then(Value::as_str),
            Some("relay")
        );
        assert_eq!(
            opt_in_relay_json
                .get("pairing_relay_id")
                .and_then(Value::as_str),
            Some("supabase")
        );

        // 2) Redirect policy: no-opt-in follows 307 on /health like main; opt-in rejects 307.
        edge_state.reset(FakeEdgeMode::HealthRedirect);
        let redirected = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &[],
        )
        .expect("no-opt-in must follow /health redirects like main");
        assert_eq!(redirected.pairing_transport, None);

        edge_state.reset(FakeEdgeMode::HealthRedirect);
        let opt_in_redirect_err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &[],
        )
        .unwrap_err();
        assert!(
            opt_in_redirect_err.contains("HTTP 307"),
            "opt-in should reject 307 redirect, got: {opt_in_redirect_err}"
        );
        assert!(
            opt_in_redirect_err.contains("delivery_state=not_sent"),
            "got: {opt_in_redirect_err}"
        );

        // 3) Proxy fallback on /health HTTP 500: no-opt-in still retries via proxy like main;
        // opt-in treats 500 as HttpOrValidation and does not retry via proxy.
        let healthy_via_proxy_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let healthy_via_proxy_server = start_fake_edge(
            pki.server_config("edge.test"),
            healthy_via_proxy_state.clone(),
        );
        let proxy = LocalConnectProxy::start(healthy_via_proxy_server.port);
        let mut opts_with_proxy = test_client_options(&pki.ca_pem);
        opts_with_proxy.test_proxy_url = Some(format!("http://127.0.0.1:{}", proxy.port));

        edge_state.reset(FakeEdgeMode::HealthHttp500);
        let proxied_enrolled = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts_with_proxy,
            &[],
        )
        .expect("no-opt-in must retry via proxy when direct /health returns HTTP 500");
        assert_eq!(proxied_enrolled.pairing_transport, None);
        assert!(
            proxy.connect_hits.load(Ordering::SeqCst) >= 1,
            "expected no-opt-in to fall back to proxy on /health 500"
        );
        assert_eq!(
            healthy_via_proxy_state.consume_hits.load(Ordering::SeqCst),
            1
        );

        proxy.connect_hits.store(0, Ordering::SeqCst);
        edge_state.reset(FakeEdgeMode::HealthHttp500);
        let opt_in_500_err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts_with_proxy,
            &[],
        )
        .unwrap_err();
        assert!(opt_in_500_err.contains("HTTP 500"), "got: {opt_in_500_err}");
        assert_eq!(
            proxy.connect_hits.load(Ordering::SeqCst),
            0,
            "opt-in must not retry proxy on /health HTTP 500"
        );

        // 4) Main consume error text: transport drop -> "cannot consume device pairing: ...",
        // HTTP 500 without code and HTTP 200 ok=false -> parse_json_response text (not delivery_state=unknown).
        edge_state.reset(FakeEdgeMode::CommitThenDrop);
        let drop_err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &[],
        )
        .unwrap_err();
        assert!(
            drop_err.starts_with("cannot consume device pairing: "),
            "expected main transport error text, got: {drop_err}"
        );
        assert!(!drop_err.contains("delivery_state="), "got: {drop_err}");

        edge_state.reset(FakeEdgeMode::ConsumeHttp500NoCode);
        let http500_err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &[],
        )
        .unwrap_err();
        assert_eq!(
            http500_err,
            "device pairing consumption failed with HTTP 500 Internal Server Error code=remote_error"
        );

        edge_state.reset(FakeEdgeMode::ConsumeOkFalse);
        let ok_false_err = consume_pairing_with_options(
            &direct_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &[],
        )
        .unwrap_err();
        assert_eq!(
            ok_false_err,
            "device pairing consumption failed with HTTP 200 OK code=invalid_code"
        );
    }

    struct ScopedEnvGuard {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
    }

    impl ScopedEnvGuard {
        fn set(updates: &[(&str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(updates.len());
            for (key, value) in updates {
                saved.push(((*key).to_owned(), env::var_os(key)));
                unsafe {
                    match value {
                        Some(v) => env::set_var(key, v),
                        None => env::remove_var(key),
                    }
                }
            }
            Self { saved }
        }
    }

    impl Drop for ScopedEnvGuard {
        fn drop(&mut self) {
            for (key, prev) in self.saved.drain(..).rev() {
                unsafe {
                    match prev {
                        Some(v) => env::set_var(&key, v),
                        None => env::remove_var(&key),
                    }
                }
            }
        }
    }

    fn sha256_file(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        let bytes = fs::read(path).expect("read file for sha256");
        let digest = Sha256::digest(&bytes);
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// user operator | Given a named instance with a 0700 isolated config dir and a live production config | When worker connect and worker revoke run in isolated mode | Then only the isolated config and per-device credential are touched, activate/reconcile counters stay zero, production config hash is unchanged, and standard mode remains byte-identical
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_named_instance_when_isolated_connect_and_revoke_then_only_isolated_dir_and_device_credential_touched()
     {
        let _env_lock = crate::test_env::lock();
        let temp_home = env::temp_dir().join(format!(
            "herdr-a5f-main-home-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let prod_dir = temp_home.join(".config").join("herdr-mcp");
        let isolated_dir = temp_home.join("isolated-a5f");
        let cred_store_dir = temp_home.join("isolated-creds");
        fs::create_dir_all(&prod_dir).unwrap();
        fs::create_dir_all(&isolated_dir).unwrap();
        fs::create_dir_all(&cred_store_dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&isolated_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let prod_config_path = prod_dir.join("config.json");
        let mut prod_cfg = Config::default();
        prod_cfg
            .set_edge_public_origin("https://prod-edge.example")
            .unwrap();
        prod_cfg
            .set_edge_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
            .unwrap();
        fs::write(&prod_config_path, prod_cfg.render()).unwrap();
        let prod_hash_before = sha256_file(&prod_config_path);

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_home.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", Some("a5f-iso")),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);
        let test_account = current_account().unwrap();

        let paths = RuntimePaths::discover().unwrap();
        assert!(paths.instance.is_named());
        let prod_dirs = production_config_dirs().unwrap();

        let pki = TestPki::new("a5f-isolated");
        let consume_hits = Arc::new(AtomicUsize::new(0));
        let inventory_hits = Arc::new(AtomicUsize::new(0));
        let revoke_hits = Arc::new(AtomicUsize::new(0));
        let device_active = Arc::new(AtomicBool::new(false));

        let consume_hits_srv = consume_hits.clone();
        let inventory_hits_srv = inventory_hits.clone();
        let revoke_hits_srv = revoke_hits.clone();
        let device_active_srv = device_active.clone();

        let edge_server =
            LocalTlsServer::start(pki.server_config("edge.test"), move |req| {
                match (
            req.method.as_str(),
            req.target.as_str(),
        ) {
            ("GET", "/health") => HttpAction::Respond {
                status: 200,
                reason: "OK",
                headers: vec![("Content-Type", "application/json")],
                body: serde_json::to_vec(&json!({
                    "ok": true,
                    "service": "herdr-edge-test",
                    "currentRuntimeContractEpoch": crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                    "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
                }))
                .unwrap(),
            },
            ("POST", "/devices/pairings/consume") => {
                consume_hits_srv.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                assert_eq!(
                    parsed.get("pairing_id").and_then(Value::as_str),
                    Some(TEST_PAIRING_ID)
                );
                assert_eq!(parsed.get("code").and_then(Value::as_str), Some(TEST_CODE));
                device_active_srv.store(true, Ordering::SeqCst);
                HttpAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Content-Type", "application/json")],
                    body: serde_json::to_vec(&json!({
                        "ok": true,
                        "device_id": TEST_DEVICE_ID,
                        "workstation_id": TEST_DEVICE_ID,
                        "device_secret": TEST_DEVICE_SECRET,
                        "recovered_existing": false,
                    }))
                    .unwrap(),
                }
            }
            ("GET", "/devices") => {
                inventory_hits_srv.fetch_add(1, Ordering::SeqCst);
                let auth = req
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.as_str());
                let ws = req
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("x-herdr-workstation"))
                    .map(|(_, v)| v.as_str());
                assert_eq!(auth, Some(format!("Bearer {TEST_DEVICE_SECRET}").as_str()));
                assert_eq!(ws, Some(TEST_DEVICE_ID));
                let authorization = if device_active_srv.load(Ordering::SeqCst) {
                    "active"
                } else {
                    "revoked"
                };
                HttpAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Content-Type", "application/json")],
                    body: serde_json::to_vec(&json!({
                        "ok": true,
                        "devices": [{"device_id": TEST_DEVICE_ID, "authorization": authorization}],
                        "observed_at_ms": 1_700_000_000_000_u64,
                    }))
                    .unwrap(),
                }
            }
            ("POST", "/devices/revoke-self") => {
                revoke_hits_srv.fetch_add(1, Ordering::SeqCst);
                let auth = req
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.as_str());
                assert_eq!(auth, Some(format!("Bearer {TEST_DEVICE_SECRET}").as_str()));
                let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                assert_eq!(
                    parsed.get("workstation_id").and_then(Value::as_str),
                    Some(TEST_DEVICE_ID)
                );
                device_active_srv.store(false, Ordering::SeqCst);
                HttpAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Content-Type", "application/json")],
                    body: serde_json::to_vec(&json!({
                        "ok": true,
                        "device_id": TEST_DEVICE_ID,
                    }))
                    .unwrap(),
                }
            }
            _ => HttpAction::Respond {
                status: 404,
                reason: "Not Found",
                headers: vec![("Content-Type", "application/json")],
                body: br#"{"ok":false,"code":"not_found"}"#.to_vec(),
            },
        }
            });

        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let pairing_address = format!("{edge_origin}/pair#{TEST_PAIRING_ID}");
        let opts = test_client_options(&pki.ca_pem);

        let activate_calls = Arc::new(AtomicUsize::new(0));
        let reconcile_calls = Arc::new(AtomicUsize::new(0));
        let activate_hook = activate_calls.clone();
        let reconcile_hook = reconcile_calls.clone();

        let cred_store_write = cred_store_dir.clone();
        let cred_store_del = cred_store_dir.clone();
        let opts_consume = opts.clone();

        // 1) Isolated connect on named instance.
        let connect_output = connect_isolated_worker_with(
            &paths,
            &isolated_dir,
            &prod_dirs,
            &pairing_address,
            Some("a5f-throwaway"),
            |_, _, _| panic!("fresh isolated dir must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |service, account, secret| {
                assert_eq!(service, format!("herdr-edge-link-{TEST_DEVICE_ID}"));
                assert_ne!(service, LEGACY_LINK_KEYCHAIN_SERVICE);
                fs::write(
                    cred_store_write.join(format!("{service}__{account}.cred")),
                    secret.expose_bearer_for_store(),
                )
                .map_err(|error| error.to_string())
            },
            |_, _, _| panic!("revoke_self must not run on successful isolated connect"),
            move |service, account| {
                let _ = fs::remove_file(cred_store_del.join(format!("{service}__{account}.cred")));
                Ok(())
            },
            move |_, _, _, _| {
                activate_hook.fetch_add(1, Ordering::SeqCst);
                Err("activate must never be called in isolated mode".to_owned())
            },
            move |_| {
                reconcile_hook.fetch_add(1, Ordering::SeqCst);
                Err("reconcile must never be called in isolated mode".to_owned())
            },
            move |origin, id, code, name| {
                consume_pairing_with_options(origin, id, code, name, false, &opts_consume, &[])
            },
        )
        .unwrap();

        assert_eq!(connect_output["ok"], json!(true));
        assert_eq!(connect_output["action"], json!("worker_connect"));
        assert_eq!(connect_output["mode"], json!("isolated"));
        assert_eq!(connect_output["device_id"], json!(TEST_DEVICE_ID));
        assert_eq!(connect_output["service_ready"], json!(false));
        assert_eq!(connect_output["link_ready"], json!(false));
        assert_eq!(connect_output["link_reconciled"], json!(false));
        assert_eq!(connect_output["pairing_consumed"], json!(true));
        assert_eq!(consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(activate_calls.load(Ordering::SeqCst), 0);
        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 0);

        let isolated_cfg =
            Config::load_for_instance(&isolated_dir.join("config.json"), &paths.instance).unwrap();
        assert_eq!(isolated_cfg.edge_device_id.as_deref(), Some(TEST_DEVICE_ID));
        assert_eq!(
            isolated_cfg.edge_public_origin.as_deref(),
            Some(edge_origin.as_str())
        );
        assert_ne!(
            isolated_cfg.runtime_port,
            crate::config::DEFAULT_RUNTIME_PORT,
            "named instance isolated config must keep non-8772 instance port"
        );
        assert!(
            !temp_home.join(".config").join("herdr-mcp-a5f-iso").exists(),
            "isolated connect must write config ONLY into --isolated-config-dir"
        );
        let expected_cred_path = cred_store_dir.join(format!(
            "herdr-edge-link-{TEST_DEVICE_ID}__{test_account}.cred"
        ));
        assert_eq!(
            fs::read_to_string(&expected_cred_path).unwrap(),
            TEST_DEVICE_SECRET
        );
        assert_eq!(sha256_file(&prod_config_path), prod_hash_before);

        // 2) Second isolated connect against the same Worker reuses isolated enrollment only.
        let cred_store_inv = cred_store_dir.clone();
        let opts_inv = opts.clone();
        let activate_hook_2 = activate_calls.clone();
        let reconcile_hook_2 = reconcile_calls.clone();
        let reused_output = connect_isolated_worker_with(
            &paths,
            &isolated_dir,
            &prod_dirs,
            &pairing_address,
            Some("ignored"),
            move |_iso_paths, cfg, _dev| {
                let cred_dir = cred_store_inv.clone();
                let opts_local = opts_inv.clone();
                isolated_device_inventory_with(
                    cfg,
                    move |service, account| {
                        fs::read_to_string(cred_dir.join(format!("{service}__{account}.cred")))
                            .map(|raw| {
                                crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                                    raw,
                                )
                            })
                            .map_err(|error| error.to_string())
                    },
                    move |origin| {
                        crate::worker_bootstrap::client_for_edge_origin_for_test(
                            origin,
                            &opts_local,
                        )
                    },
                )
            },
            || panic!("existing active isolated enrollment must not prompt for a pairing code"),
            |_, _, _| panic!("existing enrollment reuse must not store a new credential"),
            |_, _, _| panic!("existing enrollment reuse must not revoke"),
            |_, _| panic!("existing enrollment reuse must not delete credentials"),
            move |_, _, _, _| {
                activate_hook_2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move |_| {
                reconcile_hook_2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _, _, _| panic!("existing enrollment reuse must not consume pairing"),
        )
        .unwrap();

        assert_eq!(reused_output["ok"], json!(true));
        assert_eq!(reused_output["mode"], json!("isolated"));
        assert_eq!(reused_output["device_id"], json!(TEST_DEVICE_ID));
        assert_eq!(reused_output["reused_existing_enrollment"], json!(true));
        assert_eq!(reused_output["pairing_consumed"], json!(false));
        assert_eq!(reused_output["service_ready"], json!(false));
        assert_eq!(reused_output["link_ready"], json!(false));
        assert_eq!(reused_output["link_reconciled"], json!(false));
        assert_eq!(inventory_hits.load(Ordering::SeqCst), 1);
        assert_eq!(consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(activate_calls.load(Ordering::SeqCst), 0);
        assert_eq!(reconcile_calls.load(Ordering::SeqCst), 0);
        assert_eq!(sha256_file(&prod_config_path), prod_hash_before);

        // 3) Isolated revoke revokes ONLY the isolated device via /devices/revoke-self and deletes local credential.
        let cred_store_rev_load = cred_store_dir.clone();
        let cred_store_rev_del = cred_store_dir.clone();
        let opts_rev = opts.clone();
        let revoke_output = revoke_isolated_device_with(
            &paths,
            &isolated_dir,
            &prod_dirs,
            TEST_DEVICE_ID,
            move |service, account| {
                fs::read_to_string(cred_store_rev_load.join(format!("{service}__{account}.cred")))
                    .map(|raw| {
                        crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(raw)
                    })
                    .map_err(|error| error.to_string())
            },
            move |origin| {
                crate::worker_bootstrap::client_for_edge_origin_for_test(origin, &opts_rev)
            },
            move |service, account| {
                fs::remove_file(cred_store_rev_del.join(format!("{service}__{account}.cred")))
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(revoke_output["ok"], json!(true));
        assert_eq!(revoke_output["action"], json!("worker_revoke"));
        assert_eq!(revoke_output["mode"], json!("isolated"));
        assert_eq!(revoke_output["device_id"], json!(TEST_DEVICE_ID));
        assert_eq!(revoke_output["local_credential_deleted"], json!(true));
        assert_eq!(revoke_hits.load(Ordering::SeqCst), 1);
        assert!(!expected_cred_path.exists());
        assert_eq!(sha256_file(&prod_config_path), prod_hash_before);

        // 4) No-flag (Standard) path remains unchanged: calls activate once and emits byte-identical legacy JSON.
        let std_dir = temp_home.join("standard-check");
        fs::create_dir_all(&std_dir).unwrap();
        let std_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_dir: std_dir.clone(),
            config_file: std_dir.join("config.json"),
            dev_state_dir: std_dir.join("dev-state"),
            herdr_socket: None,
        };
        let std_activate_calls = Arc::new(AtomicUsize::new(0));
        let std_activate_hook = std_activate_calls.clone();
        let std_output = connect_macos_inner_with_mode(
            &std_paths,
            &edge_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("std-mac"),
            |_, _, _| Ok(()),
            Config::load_for_instance,
            write_config_atomic,
            |_, _, _| Ok(true),
            |_, _| Ok(()),
            move |_, _, _, _| {
                std_activate_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_| Ok(()),
            |_, _, _, _| {
                Ok(EnrolledCredential {
                    device_id: TEST_DEVICE_ID.to_owned(),
                    workstation_id: TEST_DEVICE_ID.to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                    recovered_existing: false,
                    credential_persisted: false,
                    pairing_transport: None,
                    link_upstream_origin: None,
                })
            },
            false,
            &ConnectMode::Standard,
        )
        .unwrap();
        assert_eq!(std_activate_calls.load(Ordering::SeqCst), 1);
        let expected_legacy = worker_connect_success_json(
            TEST_DEVICE_ID,
            TEST_DEVICE_ID,
            &edge_origin,
            &format!("herdr-edge-link-{TEST_DEVICE_ID}"),
            false,
            None,
        );
        assert_eq!(
            serde_json::to_string_pretty(&std_output).unwrap(),
            serde_json::to_string_pretty(&expected_legacy).unwrap()
        );
        assert!(std_output.get("mode").is_none());
        assert_eq!(sha256_file(&prod_config_path), prod_hash_before);

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given an unsafe isolated dir (inside production config dir, symlink, wrong perms, missing), cross-device revoke, or non-isolated worker commands on a named instance | When executed | Then every unsafe request is refused fail-closed and production config stays untouched
    #[test]
    fn user_operator_given_unsafe_isolated_dir_or_named_instance_when_running_worker_commands_then_fail_closed()
     {
        let _env_lock = crate::test_env::lock();
        let temp_home = env::temp_dir().join(format!(
            "herdr-a5f-fail-home-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let prod_dir = temp_home.join(".config").join("herdr-mcp");
        let prod_sub = prod_dir.join("nested");
        let xdg_root = temp_home.join("xdg");
        let xdg_prod = xdg_root.join("herdr-mcp");
        let xdg_prod_sub = xdg_prod.join("nested");
        let real_isolated = temp_home.join("valid-0700");
        let wrong_perms_dir = temp_home.join("wrong-perms-0755");
        let symlink_config_dir = temp_home.join("symlink-config-dir");
        let missing_dir = temp_home.join("does-not-exist");

        for dir in [
            &prod_dir,
            &prod_sub,
            &xdg_prod,
            &xdg_prod_sub,
            &real_isolated,
            &wrong_perms_dir,
            &symlink_config_dir,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        let prod_config_path = prod_dir.join("config.json");
        let mut prod_cfg = Config::default();
        prod_cfg
            .set_edge_public_origin("https://prod-edge.example")
            .unwrap();
        prod_cfg
            .set_edge_device_id("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")
            .unwrap();
        fs::write(&prod_config_path, prod_cfg.render()).unwrap();
        let prod_hash_before = sha256_file(&prod_config_path);

        #[cfg(unix)]
        {
            for dir in [
                &prod_dir,
                &prod_sub,
                &xdg_prod,
                &xdg_prod_sub,
                &real_isolated,
                &symlink_config_dir,
            ] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::set_permissions(&wrong_perms_dir, fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&real_isolated, temp_home.join("dir-symlink")).unwrap();
            std::os::unix::fs::symlink(&prod_config_path, symlink_config_dir.join("config.json"))
                .unwrap();
        }

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_home.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", Some("a5f-iso")),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", Some(xdg_root.to_str().unwrap())),
        ]);

        let prod_dirs = production_config_dirs().unwrap();
        assert!(validate_isolated_config_dir(&real_isolated, &prod_dirs).is_ok());

        // 1) Refusal: DIR equals or is inside production config dir (HOME and XDG).
        for bad in [&prod_dir, &prod_sub, &xdg_prod, &xdg_prod_sub] {
            let err = validate_isolated_config_dir(bad, &prod_dirs).unwrap_err();
            assert!(
                err.contains("production config dir"),
                "expected production dir refusal for {}, got: {err}",
                bad.display()
            );
        }

        // 2) Refusal: missing directory.
        let missing_err = validate_isolated_config_dir(&missing_dir, &prod_dirs).unwrap_err();
        assert!(missing_err.contains("does not exist"), "got: {missing_err}");

        // 3) Refusal: symlink dir (bare and trailing slash), symlink config.json, wrong permissions.
        #[cfg(unix)]
        {
            let dir_link = temp_home.join("dir-symlink");
            let sym_err = validate_isolated_config_dir(&dir_link, &prod_dirs).unwrap_err();
            assert!(sym_err.contains("symlink"), "got: {sym_err}");

            let dir_link_slash = PathBuf::from(format!("{}/", dir_link.display()));
            let slash_err = validate_isolated_config_dir(&dir_link_slash, &prod_dirs).unwrap_err();
            assert!(slash_err.contains("symlink"), "got: {slash_err}");

            let file_sym_err =
                validate_isolated_config_dir(&symlink_config_dir, &prod_dirs).unwrap_err();
            assert!(file_sym_err.contains("symlink"), "got: {file_sym_err}");

            let perm_err = validate_isolated_config_dir(&wrong_perms_dir, &prod_dirs).unwrap_err();
            assert!(perm_err.contains("0700"), "got: {perm_err}");
        }

        // 4) Refusal: other worker commands AND no-flag connect/revoke on a named instance.
        let refused_commands = [
            WorkerCommand::List,
            WorkerCommand::Pair {
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                direct_only: false,
            },
            WorkerCommand::Rename {
                name: "x".to_owned(),
            },
            WorkerCommand::Connect {
                pairing_address: Some(format!("https://edge.test/pair#{TEST_PAIRING_ID}")),
                pairing_stdin: false,
                name: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
            },
            WorkerCommand::Enroll {
                machine: "remote-box".to_owned(),
                ttl_seconds: 600,
                name: None,
                recover_device_id: None,
                pairing_via_relay: false,
                direct_only: false,
                isolated_config_dir: None,
                remote_binary: None,
            },
            WorkerCommand::Revoke {
                device_id: TEST_DEVICE_ID.to_owned(),
                isolated_config_dir: None,
            },
        ];
        for command in refused_commands {
            let err = run(command, Locale::En).unwrap_err();
            assert!(
                err.contains("only on the default Herdr instance"),
                "expected named-instance refusal, got: {err}"
            );
        }

        // 5) Refusal: isolated revoke cannot target a device other than the one enrolled in DIR.
        let paths = RuntimePaths::discover().unwrap();
        let mut iso_cfg = Config::missing_file_default_for_instance(&paths.instance);
        iso_cfg.set_edge_public_origin("https://edge.test").unwrap();
        iso_cfg.set_edge_device_id(TEST_DEVICE_ID).unwrap();
        fs::write(real_isolated.join("config.json"), iso_cfg.render()).unwrap();

        let cross_err = revoke_isolated_device_with(
            &paths,
            &real_isolated,
            &prod_dirs,
            "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            |_, _| panic!("must refuse cross-device isolated revoke before loading secret"),
            |_| panic!("must refuse cross-device isolated revoke before HTTP"),
            |_, _| panic!("must refuse cross-device isolated revoke before deleting secret"),
        )
        .unwrap_err();
        assert!(
            cross_err.contains("refusing isolated revoke"),
            "got: {cross_err}"
        );

        // Production config file remained byte-for-byte identical.
        assert_eq!(sha256_file(&prod_config_path), prod_hash_before);

        let _ = fs::remove_dir_all(&temp_home);
    }
    /// user operator | Given a device completed relay-path pairing under a direct-Edge blackhole | When worker connect is re-run with the same pairing address and code | Then active reuse succeeds and unreachable inventory fails closed without a second consume POST (one consume POST total)
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_completed_relay_pairing_when_rerunning_worker_connect_then_never_consumes_pairing_a_second_time()
     {
        let pki = TestPki::new("e1c-rerun");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let relay_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        let blocked_origin = format!("https://edge.test:{}", dead_loopback_port());
        let pairing_address = format!("{blocked_origin}/pair#{TEST_PAIRING_ID}");
        let relays = vec![crate::link::ladder::RelayEndpoint {
            id: "deno".to_owned(),
            url: format!("wss://relay.test:{}/v1", relay_server.port),
            priority: 200,
            weight: 100,
            failure_domain: "deno-deploy".to_owned(),
            enabled: true,
        }];
        let opts = test_client_options(&pki.ca_pem);

        let temp_home = env::temp_dir().join(format!(
            "herdr-e1c-home-rerun-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config_dir = temp_home.join(".config").join("herdr-mcp");
        let cred_dir = config_dir.join("isolated-credentials");
        fs::create_dir_all(&cred_dir).unwrap();
        let paths = RuntimePaths {
            config_dir: config_dir.clone(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: config_dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // 1) Initial relay-path pairing via connect_existing_worker_flow persists config + credential.
        let initial_config =
            Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        let cred_dir_store = cred_dir.clone();
        let cred_dir_delete = cred_dir.clone();
        let opts_first = opts.clone();
        let relays_first = relays.clone();
        let first_run = connect_existing_worker_flow(
            &paths,
            &pairing_address,
            Some("linux-e1c"),
            &initial_config,
            || panic!("unpaired host must not query fleet inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |paths, edge_origin, pairing_id, code, name| {
                connect_macos_inner(
                    paths,
                    edge_origin,
                    pairing_id,
                    code,
                    name,
                    move |service, account, secret| {
                        let path = cred_dir_store.join(format!("{service}__{account}.cred"));
                        fs::write(path, secret.expose_bearer_for_store()).map_err(|e| e.to_string())
                    },
                    Config::load_for_instance,
                    write_config_atomic,
                    |_, _, _| panic!("revoke_self must not run on successful pairing"),
                    move |service, account| {
                        let path = cred_dir_delete.join(format!("{service}__{account}.cred"));
                        let _ = fs::remove_file(path);
                        Ok(())
                    },
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |origin, pid, code, name| {
                        consume_pairing_with_options(
                            origin,
                            pid,
                            code,
                            name,
                            true,
                            &opts_first,
                            &relays_first,
                        )
                    },
                    false,
                )
            },
        );
        assert_eq!(first_run.unwrap(), ExitCode::SUCCESS);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        let persisted = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(persisted.edge_device_id.as_deref(), Some(TEST_DEVICE_ID));
        assert_eq!(
            persisted.edge_public_origin.as_deref(),
            Some(blocked_origin.as_str())
        );

        // 2) Main path: re-running worker connect with the same pairing address/code when inventory
        // confirms the device is active reuses the existing enrollment without reading the code or
        // sending a second consume POST.
        let rerun_active = connect_existing_worker_flow(
            &paths,
            &pairing_address,
            Some("linux-e1c"),
            &persisted,
            || {
                Ok(json!({
                    "ok": true,
                    "devices": [{"device_id": TEST_DEVICE_ID, "authorization": "active"}]
                }))
            },
            || panic!("rerun on already-paired worker must not read pairing code"),
            |_, _, _, _, _| panic!("rerun on already-paired worker must not consume a second time"),
        );
        assert_eq!(rerun_active.unwrap(), ExitCode::SUCCESS);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        // 3) Failure path: under the same direct-Edge blackhole, fleet inventory is unreachable;
        // rerun fails closed before reading the code or sending a second consume POST.
        let blackholed_inventory_origin = blocked_origin.clone();
        let opts_inv = opts.clone();
        let rerun_blackholed = connect_existing_worker_flow(
            &paths,
            &pairing_address,
            Some("linux-e1c"),
            &persisted,
            move || {
                let client = crate::worker_bootstrap::build_pairing_http_client(&opts_inv)?;
                client
                    .get(format!("{blackholed_inventory_origin}/devices"))
                    .send()
                    .map_err(|error| {
                        format!("inventory unreachable under direct blackhole: {error}")
                    })?;
                Ok(json!({ "ok": false }))
            },
            || panic!("unreachable inventory must fail closed before reading pairing code"),
            |_, _, _, _, _| {
                panic!("unreachable inventory must fail closed without consuming a second time")
            },
        );
        assert!(
            rerun_blackholed.is_err(),
            "expected blackholed inventory check to fail closed"
        );
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given credential store or config write fails after a relay-path consume while direct revoke_self is blackholed | When worker connect handles recovery | Then it reports remote_registered_local_not_ready, applies new-device cleanup vs existing-device preservation rules, prints admin guidance, and never claims revocation
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_post_relay_consume_local_write_failures_when_connecting_then_reports_remote_registered_local_not_ready_applies_recovery_rules_and_never_claims_revocation()
     {
        let pki = TestPki::new("e1c-recovery");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let relay_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        let blocked_origin = format!("https://edge.test:{}", dead_loopback_port());
        let relays = vec![crate::link::ladder::RelayEndpoint {
            id: "deno".to_owned(),
            url: format!("wss://relay.test:{}/v1", relay_server.port),
            priority: 200,
            weight: 100,
            failure_domain: "deno-deploy".to_owned(),
            enabled: true,
        }];
        let opts = test_client_options(&pki.ca_pem);

        let temp_home = env::temp_dir().join(format!(
            "herdr-e1c-home-recovery-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config_dir = temp_home.join(".config").join("herdr-mcp");
        let cred_dir = config_dir.join("isolated-credentials");
        fs::create_dir_all(&cred_dir).unwrap();
        let paths = RuntimePaths {
            config_dir: config_dir.clone(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: config_dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // Prove direct /devices/revoke-self is genuinely unreachable under the direct-Edge blackhole.
        let blackholed_revoke_probe =
            |origin: &str, workstation_id: &str, auth: &crate::device_auth::DeviceAuthMaterial| {
                let client = crate::worker_bootstrap::build_pairing_http_client(&opts)?;
                let req = client
                    .post(endpoint(origin, "/devices/revoke-self")?)
                    .json(&json!({ "workstation_id": workstation_id }));
                let response = crate::device_auth::send_blocking_device_request(
                    &client,
                    req,
                    auth,
                    crate::device_auth::DeviceHttpAuthRequest {
                        workstation_id: None,
                        json_content_type: true,
                    },
                    crate::device_auth::DEFAULT_DEVICE_HTTP_MAX_RESPONSE_BYTES,
                )
                .map_err(|error| format!("cannot compensate failed device pairing: {error}"))?;
                Ok(response.status.is_success())
            };
        let blackhole_auth =
            crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(TEST_DEVICE_SECRET);
        assert!(
            blackholed_revoke_probe(&blocked_origin, TEST_DEVICE_ID, &blackhole_auth).is_err(),
            "direct revoke_self must be unreachable under the direct-Edge blackhole"
        );

        // Seed a previous device binding in config.json to verify failed new-device writes leave it intact.
        let prev_device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let prev_origin = "https://old.example";
        let prev_cfg = Config {
            edge_public_origin: Some(prev_origin.to_owned()),
            edge_device_id: Some(prev_device.to_owned()),
            ..Config::default()
        };
        write_config_atomic(&paths, &prev_cfg).unwrap();

        // (a) New device: relay consume succeeds, isolated credential store succeeds, config write fails.
        // Must report remote_registered_local_not_ready, delete newly stored local credential,
        // keep previous config untouched, print admin verify/revoke guidance, and never claim revocation.
        edge_state.reset(FakeEdgeMode::Healthy);
        relay_state.reset(FakeRelayMode::Forward);
        let revoke_calls = Arc::new(AtomicUsize::new(0));
        let revoke_calls_a = revoke_calls.clone();
        let cred_store_a = cred_dir.clone();
        let cred_delete_a = cred_dir.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            move |service, account, secret| {
                let path = cred_store_a.join(format!("{service}__{account}.cred"));
                fs::write(path, secret.expose_bearer_for_store()).map_err(|e| e.to_string())
            },
            Config::load_for_instance,
            |_, _| Err("simulated config write failure".to_owned()),
            move |origin, wid, secret| {
                revoke_calls_a.fetch_add(1, Ordering::SeqCst);
                blackholed_revoke_probe(origin, wid, secret)
            },
            move |service, account| {
                let path = cred_delete_a.join(format!("{service}__{account}.cred"));
                fs::remove_file(path).map_err(|e| e.to_string())
            },
            |_, _, _, _| panic!("activation must not run when config write fails"),
            |_| panic!("reconcile restore must not run when config write never succeeded"),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("revoked=false"), "got: {err}");
        assert!(err.contains("keychain_deleted=true"), "got: {err}");
        assert!(
            err.contains("do not assume revocation succeeded"),
            "got: {err}"
        );
        assert!(err.contains("herdr-mcp device list"), "got: {err}");
        assert!(
            err.contains(&format!(
                "herdr-mcp device revoke {TEST_DEVICE_ID} --confirm"
            )),
            "got: {err}"
        );
        assert!(err.contains("herdr-mcp worker pair"), "got: {err}");
        assert!(!err.contains("devsec_"));
        assert!(!err.contains(TEST_CODE));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            fs::read_dir(&cred_dir).unwrap().count(),
            0,
            "new-device credential must be cleaned up when config write fails"
        );
        let untouched_cfg = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(untouched_cfg.edge_device_id.as_deref(), Some(prev_device));
        assert_eq!(
            untouched_cfg.edge_public_origin.as_deref(),
            Some(prev_origin)
        );

        // (b) New device: relay consume succeeds, credential store write fails.
        edge_state.reset(FakeEdgeMode::Healthy);
        relay_state.reset(FakeRelayMode::Forward);
        let revoke_calls_b = revoke_calls.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, _| Err("simulated credential store write failure".to_owned()),
            Config::load_for_instance,
            |_, _| panic!("config must not be written after credential store failure"),
            move |origin, wid, secret| {
                revoke_calls_b.fetch_add(1, Ordering::SeqCst);
                blackholed_revoke_probe(origin, wid, secret)
            },
            |_, _| panic!("nothing was stored, so delete must not run"),
            |_, _, _, _| panic!("activation must not run"),
            |_| panic!("reconcile restore must not run"),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("revoked=false"), "got: {err}");
        assert!(err.contains("herdr-mcp device list"), "got: {err}");
        assert!(
            err.contains(&format!(
                "herdr-mcp device revoke {TEST_DEVICE_ID} --confirm"
            )),
            "got: {err}"
        );
        assert!(!err.contains("devsec_"));
        assert!(!err.contains(TEST_CODE));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read_dir(&cred_dir).unwrap().count(), 0);
        let still_prev = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(still_prev.edge_device_id.as_deref(), Some(prev_device));

        // (c) Existing device recovery (recovered_existing=true): config write failure after relay
        // consume preserves the rotated local credential, never revokes the existing device, and
        // reports remote_registered_local_not_ready.
        let existing_cfg = Config {
            edge_public_origin: Some(blocked_origin.clone()),
            edge_device_id: Some(TEST_DEVICE_ID.to_owned()),
            ..Config::default()
        };
        write_config_atomic(&paths, &existing_cfg).unwrap();
        edge_state.reset(FakeEdgeMode::Healthy);
        edge_state.recovered_existing.store(true, Ordering::SeqCst);
        relay_state.reset(FakeRelayMode::Forward);
        let revoke_calls_c = revoke_calls.clone();
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let delete_calls_c = delete_calls.clone();
        let cred_store_c = cred_dir.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            move |service, account, secret| {
                let path = cred_store_c.join(format!("{service}__{account}.cred"));
                fs::write(path, secret.expose_bearer_for_store()).map_err(|e| e.to_string())
            },
            Config::load_for_instance,
            |_, _| Err("simulated config write failure during recovery".to_owned()),
            move |origin, wid, secret| {
                revoke_calls_c.fetch_add(1, Ordering::SeqCst);
                blackholed_revoke_probe(origin, wid, secret)
            },
            move |_, _| {
                delete_calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _, _, _| panic!("activation must not run"),
            |_| panic!("reconcile restore must not run"),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("the device was not revoked"), "got: {err}");
        assert!(
            err.contains("recovered credential was preserved"),
            "got: {err}"
        );
        assert!(!err.contains("devsec_"));
        assert!(!err.contains(TEST_CODE));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
        assert_eq!(delete_calls.load(Ordering::SeqCst), 0);
        let preserved_creds: Vec<_> = fs::read_dir(&cred_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(preserved_creds.len(), 1);
        assert_eq!(
            fs::read_to_string(&preserved_creds[0]).unwrap(),
            TEST_DEVICE_SECRET
        );

        // (d) Existing device recovery: credential store write failure after relay consume never
        // revokes the existing device and reports remote_registered_local_not_ready.
        edge_state.reset(FakeEdgeMode::Healthy);
        edge_state.recovered_existing.store(true, Ordering::SeqCst);
        relay_state.reset(FakeRelayMode::Forward);
        let revoke_calls_d = revoke_calls.clone();
        let err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, _| Err("simulated recovery credential store failure".to_owned()),
            Config::load_for_instance,
            |_, _| panic!("config must not be written"),
            move |origin, wid, secret| {
                revoke_calls_d.fetch_add(1, Ordering::SeqCst);
                blackholed_revoke_probe(origin, wid, secret)
            },
            |_, _| panic!("delete must not run on recovery store failure"),
            |_, _, _, _| panic!("activation must not run"),
            |_| panic!("reconcile restore must not run"),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {err}"
        );
        assert!(err.contains("the device was not revoked"), "got: {err}");
        assert!(err.contains("another recovery pairing"), "got: {err}");
        assert!(!err.contains("devsec_"));
        assert!(!err.contains(TEST_CODE));
        assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given an already-paired device and earlier half-finished relay pairing failures | When the opt-in flag is off | Then the existing WSS transport ladder is unchanged, no pairing journal is left on disk, and no half-finished pairing is replayed
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_already_paired_device_and_half_finished_relay_pairing_when_opt_in_disabled_then_keeps_existing_wss_path_and_replays_nothing()
     {
        let pki = TestPki::new("e1c-wss-fallback");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::CommitThenDrop);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let relay_state = FakeRelayState::new(
            "edge.test",
            format!("https://edge.test:{}", edge_server.port),
        );
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        let blocked_origin = format!("https://edge.test:{}", dead_loopback_port());
        let relays = vec![crate::link::ladder::RelayEndpoint {
            id: "deno".to_owned(),
            url: format!("wss://relay.test:{}/v1", relay_server.port),
            priority: 200,
            weight: 100,
            failure_domain: "deno-deploy".to_owned(),
            enabled: true,
        }];
        let opts = test_client_options(&pki.ca_pem);

        let temp_home = env::temp_dir().join(format!(
            "herdr-e1c-home-wss-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let config_dir = temp_home.join(".config").join("herdr-mcp");
        let cred_dir = config_dir.join("isolated-credentials");
        fs::create_dir_all(&cred_dir).unwrap();
        let paths = RuntimePaths {
            config_dir: config_dir.clone(),
            config_file: config_dir.join("config.json"),
            dev_state_dir: config_dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // 1) Already-paired device persisted on disk with its existing workers.dev origin & credential.
        let existing_device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let existing_origin = "https://already-paired.workers.dev";
        let existing_secret =
            "devsec_1111111111111111111111111111111111111111111111111111111111111111";
        let existing_cfg = Config {
            edge_public_origin: Some(existing_origin.to_owned()),
            edge_device_id: Some(existing_device.to_owned()),
            ..Config::default()
        };
        write_config_atomic(&paths, &existing_cfg).unwrap();
        let existing_cred_file =
            cred_dir.join(format!("herdr-edge-link-{existing_device}__existing.cred"));
        fs::write(&existing_cred_file, existing_secret).unwrap();

        let embedded_relays = crate::link::ladder::default_embedded_relays();
        let build_wss_routes = |cfg: &Config| {
            let edge_ws_url = cfg.edge_ws_url().unwrap().expect("edge_ws_url must exist");
            let device_id = cfg.edge_device_id.as_deref().expect("device_id must exist");
            crate::link::ladder::TransportLadder::from_config(
                &edge_ws_url,
                cfg.edge_public_origin.as_deref(),
                cfg.edge_link_upstream_origin.as_deref(),
                device_id,
                None,
                &embedded_relays,
                crate::link::ladder::DEFAULT_MAX_FAILURES_PER_ROUTE,
            )
            .unwrap()
            .routes()
            .to_vec()
        };
        let baseline_routes = build_wss_routes(&existing_cfg);
        assert_eq!(
            baseline_routes[0].kind,
            crate::link::ladder::TransportRouteKind::DirectWorkersDev
        );
        assert_eq!(
            baseline_routes[0].endpoint_url,
            format!("wss://already-paired.workers.dev/ws/{existing_device}")
        );
        assert!(
            baseline_routes.iter().any(|route| route.kind
                == crate::link::ladder::TransportRouteKind::SharedRelay
                && route.endpoint_url.ends_with(&format!(
                    "/v1/already-paired.workers.dev/ws/{existing_device}"
                ))),
            "expected existing WSS shared-relay fallback route, got: {baseline_routes:?}"
        );
        assert!(
            baseline_routes
                .iter()
                .all(|route| !route.endpoint_url.contains("/v1/pairing/")),
            "Link WSS routes must never include HTTP pairing routes"
        );

        // 2) Two half-finished relay-path pairings fail: (a) commit-then-drop -> unknown,
        // (b) relay consume succeeds then local config write fails -> remote_registered_local_not_ready.
        let unknown_err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(
            unknown_err.contains("delivery_state=unknown"),
            "got: {unknown_err}"
        );
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        edge_state.reset(FakeEdgeMode::Healthy);
        relay_state.reset(FakeRelayMode::Forward);
        let cred_store_half = cred_dir.clone();
        let cred_delete_half = cred_dir.clone();
        let half_err = connect_macos_inner(
            &paths,
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            move |service, account, secret| {
                let path = cred_store_half.join(format!("{service}__{account}.cred"));
                fs::write(path, secret.expose_bearer_for_store()).map_err(|e| e.to_string())
            },
            Config::load_for_instance,
            |_, _| Err("simulated config write failure".to_owned()),
            |_, _, _| panic!("revoke_self must not run on relay path"),
            move |service, account| {
                let path = cred_delete_half.join(format!("{service}__{account}.cred"));
                fs::remove_file(path).map_err(|e| e.to_string())
            },
            |_, _, _, _| panic!("activation must not run"),
            |_| panic!("reconcile restore must not run"),
            |origin, pid, code, name| {
                consume_pairing_with_options(origin, pid, code, name, true, &opts, &relays)
            },
            false,
        )
        .unwrap_err();
        assert!(
            half_err.contains("delivery_state=remote_registered_local_not_ready"),
            "got: {half_err}"
        );

        // 3) Without the opt-in flag:
        // - No pairing journal / pending pairing artifact exists in config_dir.
        // - Config and existing credential remain bound to the already-paired device.
        // - Existing WSS transport ladder is byte-for-byte unchanged.
        assert!(!pairing_via_relay_enabled(false, None));
        let mut config_entries: Vec<String> = fs::read_dir(&config_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        config_entries.sort();
        assert_eq!(
            config_entries,
            vec!["config.json".to_owned(), "isolated-credentials".to_owned()],
            "half-finished relay pairings must leave no pending pairing state on disk"
        );
        let cred_entries: Vec<_> = fs::read_dir(&cred_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(cred_entries, vec![existing_cred_file.clone()]);
        assert_eq!(
            fs::read_to_string(&existing_cred_file).unwrap(),
            existing_secret
        );

        let reloaded = Config::load_for_instance(&paths.config_file, &paths.instance).unwrap();
        assert_eq!(reloaded.edge_device_id.as_deref(), Some(existing_device));
        assert_eq!(
            reloaded.edge_public_origin.as_deref(),
            Some(existing_origin)
        );
        assert_eq!(
            build_wss_routes(&reloaded),
            baseline_routes,
            "already-paired device must keep its exact existing WSS path"
        );

        // - Neither reusing worker connect on the already-paired origin nor running without opt-in
        // against the blocked origin replays any half-finished pairing or touches any relay.
        edge_state.reset(FakeEdgeMode::Healthy);
        relay_state.reset(FakeRelayMode::Forward);
        let reuse_result = connect_existing_worker_flow(
            &paths,
            &format!("{existing_origin}/pair#{TEST_PAIRING_ID}"),
            None,
            &reloaded,
            || {
                Ok(json!({
                    "ok": true,
                    "devices": [{"device_id": existing_device, "authorization": "active"}]
                }))
            },
            || panic!("already-paired worker must not read pairing code"),
            |_, _, _, _, _| panic!("already-paired worker must not replay pairing"),
        );
        assert_eq!(reuse_result.unwrap(), ExitCode::SUCCESS);

        let no_opt_in_err = consume_pairing_with_options(
            &blocked_origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            false,
            &opts,
            &relays,
        )
        .unwrap_err();
        assert!(no_opt_in_err.contains("preflight"), "got: {no_opt_in_err}");
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 0);

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given USER is unset in a headless shell | When worker connect runs | Then account resolution falls back safely to passwd or unknown and connect succeeds without failing after consume
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_unset_user_env_when_connecting_worker_then_falls_back_safely_and_never_fails_after_consume()
     {
        let _env_lock = crate::test_env::lock();

        // Pure fallback precedence: valid env -> passwd -> "unknown".
        assert_eq!(resolve_account_name(Some("alice"), Some("bob")), "alice");
        assert_eq!(resolve_account_name(Some("  "), Some("kincli")), "kincli");
        assert_eq!(resolve_account_name(None, Some("kincli")), "kincli");
        assert_eq!(resolve_account_name(Some("bad\nuser"), None), "unknown");
        assert_eq!(resolve_account_name(None, None), "unknown");

        let temp_home = env::temp_dir().join(format!(
            "herdr-pa0-unset-user-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let isolated_dir = temp_home.join("isolated-pa0");
        let std_dir = temp_home.join(".config").join("herdr-mcp");
        fs::create_dir_all(&isolated_dir).unwrap();
        fs::create_dir_all(&std_dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&isolated_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_home.to_str().unwrap())),
            ("USER", None),
            ("USERNAME", None),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let resolved_account = current_account().expect("unset USER must fall back safely");
        assert!(!resolved_account.is_empty());
        #[cfg(unix)]
        assert_eq!(
            resolved_account,
            unix_passwd_username().unwrap_or_else(|| "unknown".to_owned())
        );

        let pki = TestPki::new("pa0-unset-user");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let pairing_address = format!("{edge_origin}/pair#{TEST_PAIRING_ID}");
        let opts = test_client_options(&pki.ca_pem);

        let paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_dir: std_dir.clone(),
            config_file: std_dir.join("config.json"),
            dev_state_dir: temp_home.join("dev-state"),
            herdr_socket: None,
        };
        let prod_dirs = production_config_dirs().unwrap();

        // 1) Isolated connect succeeds with USER unset and persists credential under fallback account.
        let stored_account = Arc::new(std::sync::Mutex::new(None::<String>));
        let stored_account_hook = stored_account.clone();
        let opts_iso = opts.clone();
        let iso_output = connect_isolated_worker_with(
            &paths,
            &isolated_dir,
            &prod_dirs,
            &pairing_address,
            Some("pa0-container"),
            |_, _, _| panic!("fresh isolated connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |service, account, secret| {
                assert_eq!(service, format!("herdr-edge-link-{TEST_DEVICE_ID}"));
                assert_eq!(secret.expose_bearer_for_store(), TEST_DEVICE_SECRET);
                *stored_account_hook.lock().unwrap() = Some(account.to_owned());
                Ok(())
            },
            |_, _, _| panic!("revoke must not run when connect succeeds"),
            |_, _| panic!("delete must not run when connect succeeds"),
            |_, _, _, _| panic!("activate must not run in isolated mode"),
            |_| panic!("reconcile must not run in isolated mode"),
            move |origin, id, code, name| {
                consume_pairing_with_options(origin, id, code, name, false, &opts_iso, &[])
            },
        )
        .expect("isolated worker connect must succeed when USER is unset");
        assert_eq!(iso_output["ok"], json!(true));
        assert_eq!(iso_output["mode"], json!("isolated"));
        assert_eq!(iso_output["pairing_consumed"], json!(true));
        assert_eq!(
            stored_account.lock().unwrap().as_deref(),
            Some(resolved_account.as_str())
        );
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        let iso_cfg =
            Config::load_for_instance(&isolated_dir.join("config.json"), &paths.instance).unwrap();
        assert_eq!(iso_cfg.edge_device_id.as_deref(), Some(TEST_DEVICE_ID));

        // 2) Standard connect flow succeeds on Unix (fallback to passwd/"unknown") and on Windows
        // fails in preflight before consume when USERNAME is unset — never failing after consume.
        edge_state.reset(FakeEdgeMode::Healthy);
        let std_cfg = Config::default();
        let opts_std = opts.clone();
        let std_result = connect_existing_worker_flow(
            &paths,
            &pairing_address,
            Some("pa0-std"),
            &std_cfg,
            || panic!("fresh standard connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |p, origin, pid, code, name| {
                connect_macos_inner(
                    p,
                    origin,
                    pid,
                    code,
                    name,
                    |_, _, _| Ok(()),
                    Config::load_for_instance,
                    write_config_atomic,
                    |_, _, _| panic!("revoke must not run on success"),
                    |_, _| panic!("delete must not run on success"),
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |o, id, c, n| {
                        consume_pairing_with_options(o, id, c, n, false, &opts_std, &[])
                    },
                    false,
                )
            },
        );
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(std_result, Ok(ExitCode::SUCCESS));
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 1);
        }
        #[cfg(target_os = "windows")]
        {
            let err = std_result
                .expect_err("Windows standard connect must fail preflight without USERNAME");
            assert!(err.contains("USERNAME"), "got: {err}");
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        }

        let _ = fs::remove_dir_all(&temp_home);
    }

    /// user operator | Given an unwritable config dir or unusable local credential target | When worker connect starts | Then local preflight fails before reading stdin code and makes zero network consume calls
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_unwritable_config_dir_when_connecting_worker_then_fails_preflight_before_stdin_or_network_consume()
     {
        let _env_lock = crate::test_env::lock();

        struct RestorePermGuard {
            #[cfg(unix)]
            dirs: Vec<PathBuf>,
            root: PathBuf,
        }
        impl Drop for RestorePermGuard {
            fn drop(&mut self) {
                #[cfg(unix)]
                for dir in &self.dirs {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        let temp_root = env::temp_dir().join(format!(
            "herdr-pa0-unwritable-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let readonly_config_dir = temp_root.join("readonly-config");
        let readonly_parent = temp_root.join("readonly-parent");
        let blocking_file_dir = temp_root.join("blocking-file");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let iso_bad_helper_dir = temp_root.join("iso-bad-helper");
        fs::create_dir_all(&readonly_config_dir).unwrap();
        fs::create_dir_all(&readonly_parent).unwrap();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fs::create_dir_all(&iso_bad_helper_dir).unwrap();
        fs::write(&blocking_file_dir, b"not-a-directory").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(&readonly_config_dir, fs::Permissions::from_mode(0o500)).unwrap();
            fs::set_permissions(&readonly_parent, fs::Permissions::from_mode(0o500)).unwrap();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            fs::set_permissions(&iso_bad_helper_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _guard = RestorePermGuard {
            #[cfg(unix)]
            dirs: vec![
                readonly_config_dir.clone(),
                readonly_parent.clone(),
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                iso_bad_helper_dir.clone(),
            ],
            root: temp_root.clone(),
        };

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa0-unwritable");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let pairing_address = format!("{edge_origin}/pair#{TEST_PAIRING_ID}");
        let opts = test_client_options(&pki.ca_pem);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let prod_dirs = production_config_dirs().unwrap();

        let make_paths = |dir: PathBuf| RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: dir.join("config.json"),
            dev_state_dir: temp_root.join("dev-state"),
            herdr_socket: None,
            config_dir: dir,
        };

        // Check whether OS enforces 0o500 (non-root Unix); if running as root, fall back to
        // a file blocking config_dir for the unwritable assertion, and always test blocking_file_dir too.
        #[cfg(unix)]
        let enforces_readonly_dir = unsafe { libc::geteuid() != 0 };
        #[cfg(not(unix))]
        let enforces_readonly_dir = false;

        // (a) Standard flow with unwritable config_dir fails before read_code and before any network call.
        let cfg = Config::default();
        if enforces_readonly_dir {
            let ro_paths = make_paths(readonly_config_dir.clone());
            let read_code_calls = Arc::new(AtomicUsize::new(0));
            let read_code_hook = read_code_calls.clone();
            let opts_a = opts.clone();
            let err = connect_existing_worker_flow(
                &ro_paths,
                &pairing_address,
                None,
                &cfg,
                || panic!("fresh connect must not query inventory"),
                move || {
                    read_code_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(TEST_CODE.to_owned())
                },
                move |p, origin, pid, code, name| {
                    connect_macos_inner(
                        p,
                        origin,
                        pid,
                        code,
                        name,
                        |_, _, _| Ok(()),
                        Config::load_for_instance,
                        write_config_atomic,
                        |_, _, _| Ok(false),
                        |_, _| Ok(()),
                        |_, _, _, _| Ok(()),
                        |_| Ok(()),
                        move |o, id, c, n| {
                            consume_pairing_with_options(o, id, c, n, false, &opts_a, &[])
                        },
                        false,
                    )
                },
            )
            .expect_err("unwritable config_dir must fail in preflight");
            assert!(err.contains("not writable"), "got: {err}");
            assert_eq!(
                read_code_calls.load(Ordering::SeqCst),
                0,
                "must fail before reading pairing code from stdin"
            );
            assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 0);
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);

            // (b) Nonexistent config_dir under an unwritable parent also fails before stdin/network.
            let nested_paths = make_paths(readonly_parent.join("herdr-mcp"));
            let err_nested = connect_existing_worker_flow(
                &nested_paths,
                &pairing_address,
                None,
                &cfg,
                || panic!("fresh connect must not query inventory"),
                || panic!("must not read pairing code when parent config dir is unwritable"),
                |_, _, _, _, _| panic!("must not invoke connect_new"),
            )
            .expect_err("unwritable config_dir parent must fail in preflight");
            assert!(err_nested.contains("not writable"), "got: {err_nested}");
            assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 0);
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);

            // (c) Direct connect_macos_inner defense-in-depth also blocks before consume.
            let opts_c = opts.clone();
            let err_inner = connect_macos_inner(
                &ro_paths,
                &edge_origin,
                TEST_PAIRING_ID,
                TEST_CODE,
                None,
                |_, _, _| panic!("must not store secret when preflight fails"),
                Config::load_for_instance,
                write_config_atomic,
                |_, _, _| panic!("must not revoke when consume never ran"),
                |_, _| panic!("must not delete when store never ran"),
                |_, _, _, _| panic!("must not activate when preflight fails"),
                |_| panic!("must not reconcile when preflight fails"),
                move |o, id, c, n| consume_pairing_with_options(o, id, c, n, false, &opts_c, &[]),
                false,
            )
            .expect_err("connect_macos_inner must fail before consume on unwritable config_dir");
            assert!(err_inner.contains("not writable"), "got: {err_inner}");
            assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 0);
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        }

        // (d) Non-directory path blocking config_dir fails before stdin/network on every OS/UID.
        let blocked_paths = make_paths(blocking_file_dir.clone());
        let err_blocked = connect_existing_worker_flow(
            &blocked_paths,
            &pairing_address,
            None,
            &cfg,
            || panic!("fresh connect must not query inventory"),
            || panic!("must not read pairing code when config_dir is not a directory"),
            |_, _, _, _, _| panic!("must not call connect_new"),
        )
        .expect_err("file blocking config_dir must fail in preflight");
        assert!(
            err_blocked.contains("not a directory"),
            "got: {err_blocked}"
        );
        assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 0);
        assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);

        // (e) Isolated mode with an unusable credential store target (symlinked helper on macOS
        // or symlinked credentials dir on Linux) fails before stdin read and before consume.
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::symlink;
            let bogus = temp_root.join("bogus-helper");
            fs::write(&bogus, b"x").unwrap();
            symlink(
                &bogus,
                crate::macos_credential_helper::helper_path(&iso_bad_helper_dir),
            )
            .unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::symlink;
            let bogus = temp_root.join("bogus-creds");
            fs::create_dir_all(&bogus).unwrap();
            symlink(&bogus, iso_bad_helper_dir.join("credentials")).unwrap();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let iso_paths = make_paths(temp_root.join("unused-std"));
            let err_iso = connect_isolated_worker_with(
                &iso_paths,
                &iso_bad_helper_dir,
                &prod_dirs,
                &pairing_address,
                None,
                |_, _, _| panic!("fresh isolated connect must not query inventory"),
                || panic!("must not read pairing code when credential store preflight fails"),
                |_, _, _| panic!("must not store secret"),
                |_, _, _| panic!("must not revoke"),
                |_, _| panic!("must not delete"),
                |_, _, _, _| panic!("must not activate"),
                |_| panic!("must not reconcile"),
                |_, _, _, _| panic!("must not consume pairing"),
            )
            .expect_err("unusable credential store target must fail before stdin/consume");
            assert!(
                err_iso.contains("symlink") || err_iso.contains("real directory"),
                "got: {err_iso}"
            );
            assert_eq!(edge_state.health_hits.load(Ordering::SeqCst), 0);
            assert_eq!(edge_state.consume_hits.load(Ordering::SeqCst), 0);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    struct EnrollPairingRecord {
        pairing_id: String,
        code: String,
        attempts: usize,
        locked: bool,
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    struct EnrollFakeEdgeState {
        pairings_created: AtomicUsize,
        consume_attempts: AtomicUsize,
        wrong_code_attempts: AtomicUsize,
        active_pairing: Mutex<Option<EnrollPairingRecord>>,
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    impl EnrollFakeEdgeState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pairings_created: AtomicUsize::new(0),
                consume_attempts: AtomicUsize::new(0),
                wrong_code_attempts: AtomicUsize::new(0),
                active_pairing: Mutex::new(None),
            })
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn start_enroll_fake_edge(
        tls_config: Arc<rustls::ServerConfig>,
        state: Arc<EnrollFakeEdgeState>,
    ) -> LocalTlsServer {
        LocalTlsServer::start(tls_config, move |req| {
            match (req.method.as_str(), req.target.as_str()) {
                ("GET", "/health") => {
                    let body = serde_json::to_vec(&json!({
                        "ok": true,
                        "service": "herdr-edge-test",
                        "currentRuntimeContractEpoch": crate::link::daemon::PUBLIC_CONTRACT_EPOCH,
                        "currentRuntimeContractHash": crate::link::daemon::PUBLIC_CONTRACT_HASH,
                    }))
                    .unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                ("POST", "/devices/pairings") => {
                    state.pairings_created.fetch_add(1, Ordering::SeqCst);
                    *state.active_pairing.lock().unwrap() = Some(EnrollPairingRecord {
                        pairing_id: TEST_PAIRING_ID.to_owned(),
                        code: TEST_CODE.to_owned(),
                        attempts: 0,
                        locked: false,
                    });
                    let body = serde_json::to_vec(&json!({
                        "ok": true,
                        "pairing_id": TEST_PAIRING_ID,
                        "code": TEST_CODE,
                        "expires_at_ms": 1_893_456_000_000_u64,
                    }))
                    .unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                ("POST", "/devices/pairings/consume") => {
                    state.consume_attempts.fetch_add(1, Ordering::SeqCst);
                    let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    let req_id = parsed
                        .get("pairing_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let req_code = parsed.get("code").and_then(Value::as_str).unwrap_or("");
                    let mut guard = state.active_pairing.lock().unwrap();
                    let Some(record) = guard.as_mut() else {
                        return HttpAction::Respond {
                            status: 401,
                            reason: "Unauthorized",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"pairing_rejected"}"#.to_vec(),
                        };
                    };
                    if record.pairing_id != req_id || record.locked {
                        return HttpAction::Respond {
                            status: 401,
                            reason: "Unauthorized",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"pairing_rejected"}"#.to_vec(),
                        };
                    }
                    if record.code != req_code {
                        state.wrong_code_attempts.fetch_add(1, Ordering::SeqCst);
                        record.attempts += 1;
                        if record.attempts >= PAIRING_CANCEL_LOCKOUT_ATTEMPTS {
                            record.locked = true;
                        }
                        return HttpAction::Respond {
                            status: 401,
                            reason: "Unauthorized",
                            headers: vec![("Content-Type", "application/json")],
                            body: br#"{"ok":false,"code":"pairing_rejected"}"#.to_vec(),
                        };
                    }
                    *guard = None;
                    let body = serde_json::to_vec(&json!({
                        "ok": true,
                        "device_id": TEST_DEVICE_ID,
                        "workstation_id": TEST_DEVICE_ID,
                        "credential_id": "cred_test_enroll",
                        "device_secret": TEST_DEVICE_SECRET,
                        "recovered_existing": false,
                    }))
                    .unwrap();
                    HttpAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Content-Type", "application/json")],
                        body,
                    }
                }
                _ => HttpAction::Respond {
                    status: 404,
                    reason: "Not Found",
                    headers: vec![("Content-Type", "application/json")],
                    body: br#"{"ok":false,"code":"not_found"}"#.to_vec(),
                },
            }
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    struct RecordedExecCall {
        machine: String,
        argv: Vec<String>,
        stdin: Vec<u8>,
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    struct FakeEnrollChannel<F> {
        machines_json: String,
        recorded: Arc<Mutex<Vec<RecordedExecCall>>>,
        handler: F,
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    impl<F> RemoteEnrollChannel for FakeEnrollChannel<F>
    where
        F: Fn(&RemoteExecRequest) -> Result<RemoteExecResponse, String>,
    {
        fn list_machines(&self) -> Result<Vec<RemoteMachineStatus>, String> {
            parse_hc_machine_list(&self.machines_json)
        }

        fn exec_remote(&self, request: &RemoteExecRequest) -> Result<RemoteExecResponse, String> {
            self.recorded.lock().unwrap().push(RecordedExecCall {
                machine: request.machine.clone(),
                argv: request.argv.clone(),
                stdin: request.stdin.clone(),
            });
            (self.handler)(request)
        }
    }

    /// user operator | Given an enrolled owner default instance and an online hc machine | When `worker enroll --on <machine>` runs | Then it creates a pairing, delivers address and code only on remote stdin (never argv or output), and completes remote connect with forwarded flags
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_online_hc_machine_when_worker_enroll_runs_then_delivers_address_and_code_only_on_stdin_and_enrolls_device()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-enroll-main-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        let remote_iso_dir = temp_root.join("remote-isolated");
        fs::create_dir_all(&owner_cfg_dir).unwrap();
        fs::create_dir_all(&remote_iso_dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&remote_iso_dir, fs::Permissions::from_mode(0o700)).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-main");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let expected_address = format!("{edge_origin}/pair#{TEST_PAIRING_ID}");
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };
        let remote_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: temp_root.join("remote-unused").join("config.json"),
            dev_state_dir: temp_root.join("remote-dev-state"),
            herdr_socket: None,
            config_dir: temp_root.join("remote-unused"),
        };
        let prod_dirs = production_config_dirs().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let remote_iso_for_handler = remote_iso_dir.clone();
        let opts_remote = opts.clone();
        let channel = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    {
                        "id": "m-remote-1",
                        "name": "remote-box",
                        "state": "connected",
                        "version": "0.1.23"
                    }
                ]
            })
            .to_string(),
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if req.argv.get(1..).map(|rest| rest == ["--version"]) == Some(true) {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "herdr-mcp 1.4.2\ncontract epoch 6 / 72 tools\n".to_owned(),
                        stderr: String::new(),
                    });
                }
                if req
                    .argv
                    .get(1..)
                    .map(|rest| rest == ["--lang", "en", "worker", "--help"])
                    == Some(true)
                {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: crate::cli::worker_help().to_owned(),
                        stderr: String::new(),
                    });
                }
                let mut reader = io::BufReader::new(io::Cursor::new(req.stdin.clone()));
                let address = read_pairing_address_from(&mut reader)?;
                let opts_call = opts_remote.clone();
                let output = connect_isolated_worker_with(
                    &remote_paths,
                    &remote_iso_for_handler,
                    &prod_dirs,
                    &address,
                    Some("remote-box"),
                    |_, _, _| panic!("fresh isolated connect must not query inventory"),
                    || read_pairing_code_from(&mut reader),
                    |_, _, _| Ok(()),
                    |_, _, _| Ok(false),
                    |_, _| Ok(()),
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |origin, id, code, name| {
                        consume_pairing_with_options(origin, id, code, name, false, &opts_call, &[])
                    },
                )?;
                Ok(RemoteExecResponse {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: serde_json::to_string(&output).unwrap(),
                    stderr: String::new(),
                })
            },
        };

        let owner_origin = edge_origin.clone();
        let opts_owner = opts.clone();
        let result = enroll_worker_on_machine_with(
            &owner_paths,
            "remote-box",
            300,
            Some("remote-box"),
            None,
            true,
            false,
            Some(&remote_iso_dir),
            None,
            move |_| {
                Ok(FleetLinkIdentity {
                    edge_origin: owner_origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            },
            move |_| crate::worker_bootstrap::build_pairing_http_client(&opts_owner),
            &channel,
        )
        .expect("worker enroll on online machine must succeed");

        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["action"], json!("worker_enroll"));
        assert_eq!(result["machine"], json!("remote-box"));
        assert_eq!(result["edge_origin"], json!(edge_origin));
        assert_eq!(result["device_id"], json!(TEST_DEVICE_ID));
        assert_eq!(result["mode"], json!("isolated"));
        assert_eq!(result["pairing_consumed"], json!(true));
        assert_eq!(result["reused_existing_enrollment"], json!(false));
        assert_eq!(result["secret_printed"], json!(false));

        let serialized_output = serde_json::to_string(&result).unwrap();
        assert!(!serialized_output.contains(TEST_CODE));
        assert!(!serialized_output.contains(&format_pairing_code(TEST_CODE)));
        assert!(!serialized_output.contains(TEST_PAIRING_ID));
        assert!(!serialized_output.contains(&expected_address));
        assert!(!serialized_output.contains(TEST_DEVICE_SECRET));

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].machine, "remote-box");
        assert_eq!(calls[0].argv, vec!["printenv", "HOME"]);
        assert!(calls[0].stdin.is_empty());
        assert_eq!(calls[1].argv, vec!["herdr-mcp", "--version"]);
        assert!(calls[1].stdin.is_empty());
        assert_eq!(calls[2].machine, "remote-box");
        assert_eq!(
            calls[2].argv,
            vec!["herdr-mcp", "--lang", "en", "worker", "--help"]
        );
        assert!(calls[2].stdin.is_empty());
        assert_eq!(calls[3].machine, "remote-box");
        assert_eq!(
            calls[3].argv,
            vec![
                "herdr-mcp",
                "worker",
                "connect",
                "--pairing-stdin",
                "--name",
                "remote-box",
                "--pairing-via-relay",
                "--isolated-config-dir",
                &remote_iso_dir.display().to_string(),
            ]
        );
        let argv_joined = calls[3].argv.join(" ");
        assert!(
            !argv_joined.contains(TEST_CODE)
                && !argv_joined.contains(TEST_PAIRING_ID)
                && !argv_joined.contains("/pair#"),
            "pairing secrets must never appear in remote argv: {argv_joined}"
        );
        assert_eq!(
            String::from_utf8(calls[3].stdin.clone()).unwrap(),
            format!("{expected_address}\n{TEST_CODE}\n")
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 1);
        assert_eq!(edge_state.consume_attempts.load(Ordering::SeqCst), 1);
        let iso_cfg = Config::load_for_instance(
            &remote_iso_dir.join("config.json"),
            &InstanceId::default_instance(),
        )
        .unwrap();
        assert_eq!(iso_cfg.edge_device_id.as_deref(), Some(TEST_DEVICE_ID));
    }

    /// user operator | Given an unknown/offline machine, an active serial lock, or a failing remote connect that leaks secrets | When `worker enroll --on <machine>` runs | Then unknown/offline/locked fail before creating a pairing, and remote failure cancels the pairing on Edge without leaking secrets in the error
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_unknown_offline_or_failing_remote_when_worker_enroll_runs_then_fails_closed_cancels_pairing_and_redacts_secrets()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-enroll-fail-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        fs::create_dir_all(&owner_cfg_dir).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-fail");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let expected_address = format!("{edge_origin}/pair#{TEST_PAIRING_ID}");
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };

        let machines_json = json!({
            "machines": [
                { "id": "m-off", "name": "sleep-box", "state": "unreachable" },
                { "id": "m-on", "name": "remote-box", "state": "connected" }
            ]
        })
        .to_string();
        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let leak_address = expected_address.clone();
        let channel = FakeEnrollChannel {
            machines_json,
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if req.argv.get(1..).map(|rest| rest == ["--version"]) == Some(true) {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "herdr-mcp 1.4.2\ncontract epoch 6 / 72 tools\n".to_owned(),
                        stderr: String::new(),
                    });
                }
                if req
                    .argv
                    .get(1..)
                    .map(|rest| rest == ["--lang", "en", "worker", "--help"])
                    == Some(true)
                {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: crate::cli::worker_help().to_owned(),
                        stderr: String::new(),
                    });
                }
                Ok(RemoteExecResponse {
                    exit_code: Some(1),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: format!(
                        "simulated failure echoing {} {} {} {} {}",
                        leak_address,
                        TEST_PAIRING_ID,
                        TEST_CODE,
                        format_pairing_code(TEST_CODE),
                        TEST_DEVICE_SECRET
                    ),
                })
            },
        };

        let make_owner = || {
            let origin = edge_origin.clone();
            move |_: &RuntimePaths| {
                Ok(FleetLinkIdentity {
                    edge_origin: origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            }
        };
        let make_client = || {
            let opts_c = opts.clone();
            move |_: &str| crate::worker_bootstrap::build_pairing_http_client(&opts_c)
        };

        // 1) Unknown machine fails BEFORE creating any pairing.
        let unknown_err = enroll_worker_on_machine_with(
            &owner_paths,
            "ghost-box",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel,
        )
        .expect_err("unknown hc machine must fail before creating a pairing");
        assert!(unknown_err.contains("not found"), "got: {unknown_err}");
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        assert!(recorded.lock().unwrap().is_empty());

        // 2) Offline machine fails BEFORE creating any pairing.
        let offline_err = enroll_worker_on_machine_with(
            &owner_paths,
            "sleep-box",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel,
        )
        .expect_err("offline hc machine must fail before creating a pairing");
        assert!(
            offline_err.contains("offline") && offline_err.contains("unreachable"),
            "got: {offline_err}"
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        assert!(recorded.lock().unwrap().is_empty());

        // 3) Serial guard: active lock fails BEFORE creating any pairing.
        {
            let _held = EnrollSerialLock::acquire(&owner_cfg_dir.join(ENROLL_LOCK_FILE)).unwrap();
            let lock_err = enroll_worker_on_machine_with(
                &owner_paths,
                "remote-box",
                300,
                None,
                None,
                false,
                false,
                None,
                None,
                make_owner(),
                make_client(),
                &channel,
            )
            .expect_err("concurrent worker enroll must fail serially before creating a pairing");
            assert!(lock_err.contains("serially"), "got: {lock_err}");
            assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
            assert!(recorded.lock().unwrap().is_empty());
        }

        // 4) Remote connect fails after pairing creation -> pairing cancelled & secrets redacted.
        let fail_err = enroll_worker_on_machine_with(
            &owner_paths,
            "remote-box",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel,
        )
        .expect_err("remote worker connect failure must fail worker enroll");
        assert!(
            fail_err.contains("pairing_cancelled=true"),
            "expected pairing cancellation confirmation, got: {fail_err}"
        );
        for secret in [
            TEST_CODE,
            &format_pairing_code(TEST_CODE),
            TEST_PAIRING_ID,
            &expected_address,
            TEST_DEVICE_SECRET,
        ] {
            assert!(
                !fail_err.contains(secret),
                "error leaked secret '{secret}': {fail_err}"
            );
        }

        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 1);
        assert_eq!(
            edge_state.wrong_code_attempts.load(Ordering::SeqCst),
            PAIRING_CANCEL_LOCKOUT_ATTEMPTS
        );
        assert!(
            edge_state
                .active_pairing
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|record| record.locked),
            "pending pairing must be locked on Edge after remote connect failure"
        );

        // 5) Prove the cancelled pairing can no longer be consumed even with the real code.
        let verify_client = crate::worker_bootstrap::build_pairing_http_client(&opts).unwrap();
        let replay = verify_client
            .post(format!("{edge_origin}/devices/pairings/consume"))
            .json(&json!({
                "pairing_id": TEST_PAIRING_ID,
                "code": TEST_CODE,
            }))
            .send()
            .unwrap();
        assert_eq!(replay.status(), reqwest::StatusCode::UNAUTHORIZED);
        let replay_body: Value = replay.json().unwrap();
        assert_eq!(replay_body["code"], json!("pairing_rejected"));
    }

    /// user operator | Given `--remote-binary <ABS_PATH>` and a capable remote binary | When `worker enroll --on <machine>` runs | Then both the capability probe and remote `worker connect --pairing-stdin` invoke that exact absolute binary path via argv
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_remote_binary_when_worker_enroll_runs_then_uses_remote_binary_for_probe_and_connect_argv()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-remote-bin-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        fs::create_dir_all(&owner_cfg_dir).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-remote-bin");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };
        let custom_bin = "/opt/herdr-candidate/herdr-mcp";
        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let channel = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-on", "name": "remote-box", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req
                    .argv
                    .get(1..)
                    .map(|rest| rest == ["--lang", "en", "worker", "--help"])
                    == Some(true)
                {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: crate::cli::worker_help().to_owned(),
                        stderr: String::new(),
                    });
                }
                Ok(RemoteExecResponse {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: json!({
                        "ok": true,
                        "action": "worker_connect",
                        "device_id": TEST_DEVICE_ID,
                        "workstation_id": TEST_DEVICE_ID,
                        "mode": "isolated",
                        "pairing_consumed": true,
                        "reused_existing_enrollment": false,
                    })
                    .to_string(),
                    stderr: String::new(),
                })
            },
        };

        let owner_origin = edge_origin.clone();
        let opts_owner = opts.clone();
        let result = enroll_worker_on_machine_with(
            &owner_paths,
            "remote-box",
            300,
            Some("remote-box"),
            None,
            false,
            false,
            Some(Path::new("/tmp/remote-iso")),
            Some(Path::new(custom_bin)),
            move |_| {
                Ok(FleetLinkIdentity {
                    edge_origin: owner_origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            },
            move |_| crate::worker_bootstrap::build_pairing_http_client(&opts_owner),
            &channel,
        )
        .expect("worker enroll with --remote-binary must succeed");

        assert_eq!(result["ok"], json!(true));
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 1);
        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].argv,
            vec![custom_bin, "--lang", "en", "worker", "--help"]
        );
        assert!(calls[0].stdin.is_empty());
        assert_eq!(
            calls[1].argv,
            vec![
                custom_bin,
                "worker",
                "connect",
                "--pairing-stdin",
                "--name",
                "remote-box",
                "--isolated-config-dir",
                "/tmp/remote-iso",
            ]
        );
    }

    /// user operator | Given an outdated remote herdr-mcp without `--pairing-stdin` or a relative/invalid `--remote-binary` | When `worker enroll --on <machine>` runs | Then it refuses before creating any pairing and reports the remote version plus `herdr-mcp update apply`
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_unsupported_remote_or_invalid_remote_binary_when_worker_enroll_runs_then_refuses_before_creating_pairing()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-unsupported-remote-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        fs::create_dir_all(&owner_cfg_dir).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-unsupported");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };

        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let channel = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-old", "name": "prod-141", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                match req.argv.get(1..) {
                Some([a, b, c, d])
                    if a == "--lang" && b == "en" && c == "worker" && d == "--help" =>
                {
                    Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "Herdr MCP device / worker management\n  herdr-mcp worker connect <pairing-address> [--name NAME]\n".to_owned(),
                        stderr: String::new(),
                    })
                }
                Some([flag]) if flag == "--version" => Ok(RemoteExecResponse {
                    exit_code: Some(0),
                    timed_out: false,
                    stdout: "herdr-mcp 1.4.1\ncontract epoch 5 / 72 tools\n".to_owned(),
                    stderr: String::new(),
                }),
                other => panic!("unexpected remote exec after unsupported capability probe: {other:?}"),
            }
            },
        };

        let make_owner = || {
            let origin = edge_origin.clone();
            move |_: &RuntimePaths| {
                Ok(FleetLinkIdentity {
                    edge_origin: origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            }
        };
        let make_client = || {
            let opts_c = opts.clone();
            move |_: &str| crate::worker_bootstrap::build_pairing_http_client(&opts_c)
        };

        // 1) Relative / shell-metacharacter --remote-binary is refused before touching hc or Edge.
        for bad_path in ["./herdr-mcp", "../herdr-mcp", "/tmp/herdr-mcp;id"] {
            let err = enroll_worker_on_machine_with(
                &owner_paths,
                "prod-141",
                300,
                None,
                None,
                false,
                false,
                None,
                Some(Path::new(bad_path)),
                make_owner(),
                make_client(),
                &channel,
            )
            .expect_err("invalid --remote-binary must fail before hc or pairing");
            assert!(err.contains("--remote-binary"), "got: {err}");
        }
        assert!(recorded.lock().unwrap().is_empty());
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);

        // 2) Unsupported remote 1.4.1 (default PATH binary) fails before creating any pairing.
        let unsupported_err = enroll_worker_on_machine_with(
            &owner_paths,
            "prod-141",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel,
        )
        .expect_err("unsupported remote 1.4.1 must fail before creating a pairing");
        assert!(
            unsupported_err.contains("1.4.1")
                && unsupported_err.contains("--pairing-stdin")
                && unsupported_err.contains("herdr-mcp update apply"),
            "expected remote version + update guidance, got: {unsupported_err}"
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert_eq!(calls[0].argv, vec!["printenv", "HOME"]);
            assert_eq!(calls[1].argv, vec!["herdr-mcp", "--version"]);
            assert_eq!(
                calls[2].argv,
                vec!["herdr-mcp", "--lang", "en", "worker", "--help"]
            );
            assert!(
                calls[0].stdin.is_empty() && calls[1].stdin.is_empty() && calls[2].stdin.is_empty()
            );
        }

        // 3) Unsupported remote via --remote-binary probes that exact path and still creates 0 pairings.
        recorded.lock().unwrap().clear();
        let custom_old_bin = "/opt/old-1.4.1/herdr-mcp";
        let unsupported_custom_err = enroll_worker_on_machine_with(
            &owner_paths,
            "prod-141",
            300,
            None,
            None,
            false,
            false,
            None,
            Some(Path::new(custom_old_bin)),
            make_owner(),
            make_client(),
            &channel,
        )
        .expect_err("unsupported custom --remote-binary must fail before creating a pairing");
        assert!(
            unsupported_custom_err.contains(custom_old_bin)
                && unsupported_custom_err.contains("1.4.1")
                && unsupported_custom_err.contains("herdr-mcp update apply"),
            "got: {unsupported_custom_err}"
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].argv,
            vec![custom_old_bin, "--lang", "en", "worker", "--help"]
        );
        assert_eq!(calls[1].argv, vec![custom_old_bin, "--version"]);
    }

    /// user operator | Given a remote hc exec PATH lacking ~/.local/bin while herdr-mcp is installed under remote $HOME | When `worker enroll --on <machine>` runs without `--remote-binary` | Then it resolves the absolute installed binary path via argv-only probes and uses that exact path for capability probe and `worker connect --pairing-stdin`
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_remote_path_lacking_local_bin_when_worker_enroll_runs_then_resolves_installed_absolute_binary_for_probe_and_connect()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-resolve-abs-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        fs::create_dir_all(&owner_cfg_dir).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-resolve-abs");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };
        let remote_home = "/Users/remote-user";
        let local_bin = format!("{remote_home}/.local/bin/herdr-mcp");
        let runtime_current_bin =
            format!("{remote_home}/.config/herdr-mcp/runtime/current/herdr-mcp");

        let make_owner = || {
            let origin = edge_origin.clone();
            move |_: &RuntimePaths| {
                Ok(FleetLinkIdentity {
                    edge_origin: origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            }
        };
        let make_client = || {
            let opts_c = opts.clone();
            move |_: &str| crate::worker_bootstrap::build_pairing_http_client(&opts_c)
        };

        // 1) PATH lookup fails, $HOME/.local/bin/herdr-mcp exists -> resolved absolute path used for probe and connect.
        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let expected_local_bin = local_bin.clone();
        let channel = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-mac", "name": "macbook-remote", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{remote_home}\n"),
                        stderr: String::new(),
                    });
                }
                let argv0 = req.argv.first().map(String::as_str).unwrap_or("");
                if argv0 != expected_local_bin {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: format!(
                            "spawn_failed: cannot start {argv0}: No such file or directory (os error 2)"
                        ),
                    });
                }
                match req.argv.get(1..) {
                    Some([flag]) if flag == "--version" => Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "herdr-mcp 1.4.2\ncontract epoch 6 / 72 tools\n".to_owned(),
                        stderr: String::new(),
                    }),
                    Some([a, b, c, d])
                        if a == "--lang" && b == "en" && c == "worker" && d == "--help" =>
                    {
                        Ok(RemoteExecResponse {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: crate::cli::worker_help().to_owned(),
                            stderr: String::new(),
                        })
                    }
                    Some(rest)
                        if rest.starts_with(&["worker".to_owned(), "connect".to_owned()]) =>
                    {
                        Ok(RemoteExecResponse {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: json!({
                                "ok": true,
                                "action": "worker_connect",
                                "device_id": TEST_DEVICE_ID,
                                "workstation_id": TEST_DEVICE_ID,
                                "mode": "isolated",
                                "pairing_consumed": true,
                                "reused_existing_enrollment": false,
                            })
                            .to_string(),
                            stderr: String::new(),
                        })
                    }
                    other => panic!("unexpected remote argv: {other:?}"),
                }
            },
        };

        let result = enroll_worker_on_machine_with(
            &owner_paths,
            "macbook-remote",
            300,
            Some("macbook-remote"),
            None,
            false,
            false,
            Some(Path::new("/tmp/remote-iso")),
            None,
            make_owner(),
            make_client(),
            &channel,
        )
        .expect("worker enroll must resolve $HOME/.local/bin/herdr-mcp when PATH lacks it");

        assert_eq!(result["ok"], json!(true));
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 1);
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert_eq!(calls[0].argv, vec!["printenv", "HOME"]);
            assert_eq!(calls[1].argv, vec![local_bin.as_str(), "--version"]);
            assert_eq!(
                calls[2].argv,
                vec![local_bin.as_str(), "--lang", "en", "worker", "--help"]
            );
            assert_eq!(
                calls[3].argv,
                vec![
                    local_bin.as_str(),
                    "worker",
                    "connect",
                    "--pairing-stdin",
                    "--name",
                    "macbook-remote",
                    "--isolated-config-dir",
                    "/tmp/remote-iso",
                ]
            );
            assert!(
                calls[0].stdin.is_empty() && calls[1].stdin.is_empty() && calls[2].stdin.is_empty()
            );
            assert!(!calls[3].stdin.is_empty());
        }

        // 2) $HOME/.local/bin/herdr-mcp missing too -> falls through to runtime/current/herdr-mcp.
        let recorded_rt = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let expected_rt_bin = runtime_current_bin.clone();
        let channel_rt = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-mac", "name": "macbook-remote", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded_rt.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{remote_home}\n"),
                        stderr: String::new(),
                    });
                }
                let argv0 = req.argv.first().map(String::as_str).unwrap_or("");
                if argv0 != expected_rt_bin {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: format!(
                            "spawn_failed: cannot start {argv0}: No such file or directory (os error 2)"
                        ),
                    });
                }
                match req.argv.get(1..) {
                    Some([flag]) if flag == "--version" => Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "herdr-mcp 1.4.2\ncontract epoch 6 / 72 tools\n".to_owned(),
                        stderr: String::new(),
                    }),
                    Some([a, b, c, d])
                        if a == "--lang" && b == "en" && c == "worker" && d == "--help" =>
                    {
                        Ok(RemoteExecResponse {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: crate::cli::worker_help().to_owned(),
                            stderr: String::new(),
                        })
                    }
                    Some(rest)
                        if rest.starts_with(&["worker".to_owned(), "connect".to_owned()]) =>
                    {
                        Ok(RemoteExecResponse {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: json!({
                                "ok": true,
                                "action": "worker_connect",
                                "device_id": TEST_DEVICE_ID,
                                "workstation_id": TEST_DEVICE_ID,
                                "mode": "isolated",
                                "pairing_consumed": true,
                                "reused_existing_enrollment": false,
                            })
                            .to_string(),
                            stderr: String::new(),
                        })
                    }
                    other => panic!("unexpected remote argv: {other:?}"),
                }
            },
        };

        let result_rt = enroll_worker_on_machine_with(
            &owner_paths,
            "macbook-remote",
            300,
            Some("macbook-remote"),
            None,
            false,
            false,
            Some(Path::new("/tmp/remote-iso")),
            None,
            make_owner(),
            make_client(),
            &channel_rt,
        )
        .expect(
            "worker enroll must fall back to $HOME/.config/herdr-mcp/runtime/current/herdr-mcp",
        );

        assert_eq!(result_rt["ok"], json!(true));
        let calls_rt = recorded_rt.lock().unwrap();
        assert_eq!(calls_rt.len(), 5);
        assert_eq!(calls_rt[0].argv, vec!["printenv", "HOME"]);
        assert_eq!(calls_rt[1].argv, vec![local_bin.as_str(), "--version"]);
        assert_eq!(
            calls_rt[2].argv,
            vec![runtime_current_bin.as_str(), "--version"]
        );
        assert_eq!(
            calls_rt[3].argv,
            vec![
                runtime_current_bin.as_str(),
                "--lang",
                "en",
                "worker",
                "--help"
            ]
        );
        assert_eq!(calls_rt[4].argv[0], runtime_current_bin);
    }

    /// user operator | Given a remote machine where herdr-mcp is not installed anywhere or where only an outdated 1.4.1 exists under $HOME/.local/bin | When `worker enroll --on <machine>` runs without `--remote-binary` | Then missing returns a clear `herdr-mcp not installed` error and outdated reports the version/update hint, both with zero pairings created
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    #[cfg_attr(
        windows,
        ignore = "requires openssl CLI in PATH for TLS test fixtures (follow-up: generate certs in-process or install openssl on Windows)"
    )]
    fn user_operator_given_missing_or_outdated_remote_when_path_lacks_local_bin_then_fails_before_creating_pairing()
     {
        let _env_lock = crate::test_env::lock();
        let temp_root = env::temp_dir().join(format!(
            "herdr-pa1-not-installed-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let owner_cfg_dir = temp_root.join("owner-config");
        fs::create_dir_all(&owner_cfg_dir).unwrap();

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp_root.clone());

        let _scoped_env = ScopedEnvGuard::set(&[
            ("HOME", Some(temp_root.to_str().unwrap())),
            ("HERDR_MCP_INSTANCE", None),
            ("HERDR_MCP_CONFIG_DIR", None),
            ("XDG_CONFIG_HOME", None),
        ]);

        let pki = TestPki::new("pa1-not-installed");
        let edge_state = EnrollFakeEdgeState::new();
        let edge_server =
            start_enroll_fake_edge(pki.server_config("edge.test"), edge_state.clone());
        let edge_origin = format!("https://edge.test:{}", edge_server.port);
        let opts = test_client_options(&pki.ca_pem);

        let owner_paths = RuntimePaths {
            instance: InstanceId::default_instance(),
            config_file: owner_cfg_dir.join("config.json"),
            dev_state_dir: temp_root.join("owner-dev-state"),
            herdr_socket: None,
            config_dir: owner_cfg_dir.clone(),
        };
        let remote_home = "/Users/fresh-host";
        let local_bin = format!("{remote_home}/.local/bin/herdr-mcp");
        let runtime_current_bin =
            format!("{remote_home}/.config/herdr-mcp/runtime/current/herdr-mcp");

        let make_owner = || {
            let origin = edge_origin.clone();
            move |_: &RuntimePaths| {
                Ok(FleetLinkIdentity {
                    edge_origin: origin,
                    workstation_id: "dev_01OWNER0000000000000000000".to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                })
            }
        };
        let make_client = || {
            let opts_c = opts.clone();
            move |_: &str| crate::worker_bootstrap::build_pairing_http_client(&opts_c)
        };

        // 1) None of the candidate locations exist -> clear "herdr-mcp not installed" error, 0 pairings.
        let recorded = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let channel_missing = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-fresh", "name": "fresh-box", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{remote_home}\n"),
                        stderr: String::new(),
                    });
                }
                let argv0 = req.argv.first().map(String::as_str).unwrap_or("");
                Ok(RemoteExecResponse {
                    exit_code: Some(1),
                    timed_out: false,
                    stdout: String::new(),
                    stderr: format!(
                        "spawn_failed: cannot start {argv0}: No such file or directory (os error 2)"
                    ),
                })
            },
        };

        let missing_err = enroll_worker_on_machine_with(
            &owner_paths,
            "fresh-box",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel_missing,
        )
        .expect_err("missing remote herdr-mcp must fail before creating a pairing");
        assert!(
            missing_err.contains("herdr-mcp not installed on 'fresh-box'")
                && missing_err.contains("no pairing was created"),
            "expected clear not-installed error, got: {missing_err}"
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert_eq!(calls[0].argv, vec!["printenv", "HOME"]);
            assert_eq!(calls[1].argv, vec![local_bin.as_str(), "--version"]);
            assert_eq!(
                calls[2].argv,
                vec![runtime_current_bin.as_str(), "--version"]
            );
            assert_eq!(calls[3].argv, vec!["herdr-mcp", "--version"]);
            assert!(calls.iter().all(|call| call.stdin.is_empty()));
        }

        // 2) PATH lookup fails, but $HOME/.local/bin/herdr-mcp is outdated 1.4.1 -> reports version + update hint, 0 pairings.
        let recorded_old = Arc::new(Mutex::new(Vec::<RecordedExecCall>::new()));
        let expected_local_bin = local_bin.clone();
        let channel_old = FakeEnrollChannel {
            machines_json: json!({
                "machines": [
                    { "id": "m-old", "name": "macbookair-old", "state": "connected" }
                ]
            })
            .to_string(),
            recorded: recorded_old.clone(),
            handler: move |req: &RemoteExecRequest| {
                if req.argv == ["printenv", "HOME"] {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{remote_home}\n"),
                        stderr: String::new(),
                    });
                }
                let argv0 = req.argv.first().map(String::as_str).unwrap_or("");
                if argv0 != expected_local_bin {
                    return Ok(RemoteExecResponse {
                        exit_code: Some(1),
                        timed_out: false,
                        stdout: String::new(),
                        stderr: format!(
                            "spawn_failed: cannot start {argv0}: No such file or directory (os error 2)"
                        ),
                    });
                }
                match req.argv.get(1..) {
                    Some([flag]) if flag == "--version" => Ok(RemoteExecResponse {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: "herdr-mcp 1.4.1\ncontract epoch 5 / 72 tools\n".to_owned(),
                        stderr: String::new(),
                    }),
                    Some([a, b, c, d])
                        if a == "--lang" && b == "en" && c == "worker" && d == "--help" =>
                    {
                        Ok(RemoteExecResponse {
                            exit_code: Some(0),
                            timed_out: false,
                            stdout: "Herdr MCP device / worker management\n  herdr-mcp worker connect <pairing-address> [--name NAME]\n".to_owned(),
                            stderr: String::new(),
                        })
                    }
                    other => {
                        panic!("unexpected remote exec after outdated capability probe: {other:?}")
                    }
                }
            },
        };

        let outdated_err = enroll_worker_on_machine_with(
            &owner_paths,
            "macbookair-old",
            300,
            None,
            None,
            false,
            false,
            None,
            None,
            make_owner(),
            make_client(),
            &channel_old,
        )
        .expect_err("outdated 1.4.1 installed under $HOME/.local/bin must fail with update hint");
        assert!(
            outdated_err.contains(&local_bin)
                && outdated_err.contains("1.4.1")
                && outdated_err.contains("--pairing-stdin")
                && outdated_err.contains("herdr-mcp update apply")
                && !outdated_err.contains("spawn_failed"),
            "expected resolved absolute path + version + update hint, got: {outdated_err}"
        );
        assert_eq!(edge_state.pairings_created.load(Ordering::SeqCst), 0);
        let calls_old = recorded_old.lock().unwrap();
        assert_eq!(calls_old.len(), 3);
        assert_eq!(calls_old[0].argv, vec!["printenv", "HOME"]);
        assert_eq!(calls_old[1].argv, vec![local_bin.as_str(), "--version"]);
        assert_eq!(
            calls_old[2].argv,
            vec![local_bin.as_str(), "--lang", "en", "worker", "--help"]
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn relay_pairing_with_custom_domain_persists_workers_dev_upstream_and_enables_relay_ladder() {
        let pki = TestPki::new("e1e1-relay-upstream");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let upstream_workers_dev = "https://herdr-edge-test.acct.workers.dev";
        *edge_state.link_upstream_origin.lock().unwrap() =
            Some(json!("https://Herdr-Edge-Test.acct.workers.dev/"));
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());

        let closed_port = dead_loopback_port();
        let blocked_origin = format!("https://edge.test:{closed_port}");
        let direct_origin = format!("https://edge.test:{}", edge_server.port);
        let relay_state = FakeRelayState::new("edge.test", direct_origin.clone());
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        let relays = vec![crate::link::ladder::RelayEndpoint {
            id: "test-relay".to_owned(),
            url: format!("wss://relay.test:{}/v1", relay_server.port),
            priority: 200,
            weight: 100,
            failure_domain: "test".to_owned(),
            enabled: true,
        }];
        let opts = test_client_options(&pki.ca_pem);

        let temp_root = env::temp_dir().join(format!(
            "herdr-e1e1-relay-upstream-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let relay_dir = temp_root.join("relay-std");
        let direct_dir = temp_root.join("direct-std");
        let isolated_dir = temp_root.join("isolated-cfg");
        let old_edge_dir = temp_root.join("old-edge");
        let cred_dir = temp_root.join("creds");
        for dir in [
            &relay_dir,
            &direct_dir,
            &isolated_dir,
            &old_edge_dir,
            &cred_dir,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&isolated_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let make_paths = |dir: PathBuf| RuntimePaths {
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev-state"),
            config_dir: dir,
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };

        // 1) Relay pairing against custom-domain Edge persists edge.link_upstream_origin
        //    and produces a SharedRelay route on E1d's transport ladder.
        let relay_paths = make_paths(relay_dir);
        let initial_cfg =
            Config::load_for_instance(&relay_paths.config_file, &relay_paths.instance).unwrap();
        let cred_store = cred_dir.clone();
        let cred_del = cred_dir.clone();
        let opts_relay = opts.clone();
        let relays_relay = relays.clone();
        let relay_addr = format!("{blocked_origin}/pair#{TEST_PAIRING_ID}");
        let res = connect_existing_worker_flow(
            &relay_paths,
            &relay_addr,
            Some("relay-box"),
            &initial_cfg,
            || panic!("fresh relay connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |paths, edge_origin, pairing_id, code, name| {
                connect_macos_inner(
                    paths,
                    edge_origin,
                    pairing_id,
                    code,
                    name,
                    move |service, account, secret| {
                        fs::write(
                            cred_store.join(format!("{service}__{account}.cred")),
                            secret.expose_bearer_for_store(),
                        )
                        .map_err(|e| e.to_string())
                    },
                    Config::load_for_instance,
                    write_config_atomic,
                    |_, _, _| panic!("revoke_self must not run on successful pairing"),
                    move |service, account| {
                        let _ =
                            fs::remove_file(cred_del.join(format!("{service}__{account}.cred")));
                        Ok(())
                    },
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |o, pid, c, n| {
                        consume_pairing_with_options(o, pid, c, n, true, &opts_relay, &relays_relay)
                    },
                    false,
                )
            },
        );
        assert_eq!(res.unwrap(), ExitCode::SUCCESS);
        assert_eq!(relay_state.consume_hits.load(Ordering::SeqCst), 1);

        let persisted =
            Config::load_for_instance(&relay_paths.config_file, &relay_paths.instance).unwrap();
        assert_eq!(
            persisted.edge_public_origin.as_deref(),
            Some(blocked_origin.as_str())
        );
        assert_eq!(
            persisted.edge_link_upstream_origin.as_deref(),
            Some(upstream_workers_dev),
            "relay pairing must persist validated workers.dev link_upstream_origin"
        );

        let embedded = crate::link::ladder::default_embedded_relays();
        let edge_ws_url = persisted.edge_ws_url().unwrap().unwrap();
        let ladder = crate::link::ladder::TransportLadder::from_config(
            &edge_ws_url,
            persisted.edge_public_origin.as_deref(),
            persisted.edge_link_upstream_origin.as_deref(),
            persisted.edge_device_id.as_deref().unwrap(),
            None,
            &embedded,
            crate::link::ladder::DEFAULT_MAX_FAILURES_PER_ROUTE,
        )
        .unwrap();
        assert!(
            ladder.routes().iter().any(|route| {
                route.kind == crate::link::ladder::TransportRouteKind::SharedRelay
                    && route.endpoint_url.ends_with(&format!(
                        "/v1/herdr-edge-test.acct.workers.dev/ws/{TEST_DEVICE_ID}"
                    ))
            }),
            "persisted config must yield a SharedRelay route targeting the workers.dev upstream, got: {:?}",
            ladder.routes()
        );

        // 2) Direct (non-relay) pairing also persists edge.link_upstream_origin.
        edge_state.reset(FakeEdgeMode::Healthy);
        *edge_state.link_upstream_origin.lock().unwrap() = Some(json!(upstream_workers_dev));
        let direct_paths = make_paths(direct_dir);
        let direct_addr = format!("{direct_origin}/pair#{TEST_PAIRING_ID}");
        let opts_direct = opts.clone();
        let cred_store2 = cred_dir.clone();
        let direct_res = connect_existing_worker_flow(
            &direct_paths,
            &direct_addr,
            Some("direct-box"),
            &Config::default(),
            || panic!("fresh direct connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |paths, edge_origin, pairing_id, code, name| {
                connect_macos_inner(
                    paths,
                    edge_origin,
                    pairing_id,
                    code,
                    name,
                    move |service, account, secret| {
                        fs::write(
                            cred_store2.join(format!("{service}__{account}.cred")),
                            secret.expose_bearer_for_store(),
                        )
                        .map_err(|e| e.to_string())
                    },
                    Config::load_for_instance,
                    write_config_atomic,
                    |_, _, _| panic!("revoke_self must not run"),
                    |_, _| Ok(()),
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |o, pid, c, n| {
                        consume_pairing_with_options(o, pid, c, n, false, &opts_direct, &[])
                    },
                    false,
                )
            },
        );
        assert_eq!(direct_res.unwrap(), ExitCode::SUCCESS);
        let direct_persisted =
            Config::load_for_instance(&direct_paths.config_file, &direct_paths.instance).unwrap();
        assert_eq!(
            direct_persisted.edge_link_upstream_origin.as_deref(),
            Some(upstream_workers_dev)
        );

        // 3) Isolated relay pairing also persists edge.link_upstream_origin into isolated config.
        edge_state.reset(FakeEdgeMode::Healthy);
        *edge_state.link_upstream_origin.lock().unwrap() = Some(json!(upstream_workers_dev));
        let prod_dirs = vec![temp_root.join("fake-prod-dir")];
        let iso_parent = make_paths(temp_root.join("unused-parent"));
        let opts_iso = opts.clone();
        let relays_iso = relays.clone();
        let iso_output = connect_isolated_worker_with(
            &iso_parent,
            &isolated_dir,
            &prod_dirs,
            &relay_addr,
            Some("iso-box"),
            |_, _, _| panic!("fresh isolated connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            |_, _, _| Ok(()),
            |_, _, _| panic!("revoke_self must not run"),
            |_, _| Ok(()),
            |_, _, _, _| Ok(()),
            |_| Ok(()),
            move |o, pid, c, n| {
                consume_pairing_with_options(o, pid, c, n, true, &opts_iso, &relays_iso)
            },
        )
        .unwrap();
        assert_eq!(iso_output.get("ok").and_then(Value::as_bool), Some(true));
        let iso_persisted =
            Config::load_for_instance(&isolated_dir.join("config.json"), &iso_parent.instance)
                .unwrap();
        assert_eq!(
            iso_persisted.edge_link_upstream_origin.as_deref(),
            Some(upstream_workers_dev)
        );

        // 4) Backward compatibility: old Edge omitting link_upstream_origin leaves field unset.
        edge_state.reset(FakeEdgeMode::Healthy);
        let old_paths = make_paths(old_edge_dir);
        let opts_old = opts.clone();
        let old_res = connect_existing_worker_flow(
            &old_paths,
            &direct_addr,
            Some("old-edge-box"),
            &Config::default(),
            || panic!("fresh connect must not query inventory"),
            || Ok(TEST_CODE.to_owned()),
            move |paths, edge_origin, pairing_id, code, name| {
                connect_macos_inner(
                    paths,
                    edge_origin,
                    pairing_id,
                    code,
                    name,
                    |_, _, _| Ok(()),
                    Config::load_for_instance,
                    write_config_atomic,
                    |_, _, _| panic!("revoke_self must not run"),
                    |_, _| Ok(()),
                    |_, _, _, _| Ok(()),
                    |_| Ok(()),
                    move |o, pid, c, n| {
                        consume_pairing_with_options(o, pid, c, n, false, &opts_old, &[])
                    },
                    false,
                )
            },
        );
        assert_eq!(old_res.unwrap(), ExitCode::SUCCESS);
        let old_persisted =
            Config::load_for_instance(&old_paths.config_file, &old_paths.instance).unwrap();
        assert_eq!(old_persisted.edge_link_upstream_origin, None);

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pairing_rejects_invalid_or_non_workers_dev_link_upstream_origin_without_persisting() {
        let pki = TestPki::new("e1e1-invalid-upstream");
        let edge_state = FakeEdgeState::new(FakeEdgeMode::Healthy);
        let edge_server = start_fake_edge(pki.server_config("edge.test"), edge_state.clone());

        let closed_port = dead_loopback_port();
        let blocked_origin = format!("https://edge.test:{closed_port}");
        let direct_origin = format!("https://edge.test:{}", edge_server.port);
        let relay_state = FakeRelayState::new("edge.test", direct_origin.clone());
        let relay_server = start_fake_relay(
            pki.server_config("relay.test"),
            pki.ca_pem.clone(),
            relay_state.clone(),
        );

        let relays = vec![crate::link::ladder::RelayEndpoint {
            id: "test-relay".to_owned(),
            url: format!("wss://relay.test:{}/v1", relay_server.port),
            priority: 200,
            weight: 100,
            failure_domain: "test".to_owned(),
            enabled: true,
        }];
        let opts = test_client_options(&pki.ca_pem);

        let temp_root = env::temp_dir().join(format!(
            "herdr-e1e1-invalid-upstream-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let invalid_cases = vec![
            json!("https://evil.example"),
            json!("http://herdr-edge.acct.workers.dev"),
            json!("https://workers.dev"),
            json!("https://herdr-edge.acct.workers.dev:8443"),
            json!("https://herdr-edge.acct.workers.dev/ws"),
            json!("https://user@herdr-edge.acct.workers.dev"),
            json!(""),
            json!(12345),
        ];

        for (idx, bad_value) in invalid_cases.into_iter().enumerate() {
            edge_state.reset(FakeEdgeMode::Healthy);
            *edge_state.link_upstream_origin.lock().unwrap() = Some(bad_value.clone());

            let case_dir = temp_root.join(format!("case-{idx}"));
            fs::create_dir_all(&case_dir).unwrap();
            let paths = RuntimePaths {
                config_file: case_dir.join("config.json"),
                dev_state_dir: case_dir.join("dev-state"),
                config_dir: case_dir.clone(),
                herdr_socket: None,
                instance: InstanceId::default_instance(),
            };
            let opts_case = opts.clone();
            let relays_case = relays.clone();
            let relay_addr = format!("{blocked_origin}/pair#{TEST_PAIRING_ID}");
            let err = connect_existing_worker_flow(
                &paths,
                &relay_addr,
                Some("bad-upstream"),
                &Config::default(),
                || panic!("fresh connect must not query inventory"),
                || Ok(TEST_CODE.to_owned()),
                move |paths, edge_origin, pairing_id, code, name| {
                    connect_macos_inner(
                        paths,
                        edge_origin,
                        pairing_id,
                        code,
                        name,
                        |_, _, _| {
                            panic!("must not persist credential when upstream origin is invalid")
                        },
                        Config::load_for_instance,
                        write_config_atomic,
                        |_, _, _| Ok(false),
                        |_, _| Ok(()),
                        |_, _, _, _| panic!("must not activate on invalid upstream origin"),
                        |_| Ok(()),
                        move |o, pid, c, n| {
                            consume_pairing_with_options(
                                o,
                                pid,
                                c,
                                n,
                                true,
                                &opts_case,
                                &relays_case,
                            )
                        },
                        false,
                    )
                },
            )
            .expect_err(&format!(
                "invalid link_upstream_origin {bad_value} must be rejected"
            ));
            assert!(
                err.contains("link_upstream_origin") || err.contains("workers.dev"),
                "error should mention link_upstream_origin/workers.dev for {bad_value}, got: {err}"
            );
            assert!(
                !paths.config_file.exists(),
                "rejected link_upstream_origin {bad_value} must not persist config.json"
            );
        }

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn direct_only_pairing_pop_consume_rejection_and_sidecar_lifecycle() {
        use std::io::{BufRead, BufReader, Read, Write};

        // 1) pairing_create_request_body + build_remote_connect_argv direct_only flags.
        let body_direct = pairing_create_request_body(300, Some("w1"), None, true);
        assert_eq!(body_direct["transport_policy"], "direct_only");
        let argv = build_remote_connect_argv("herdr-mcp", Some("w1"), false, true, None);
        assert!(argv.contains(&"--direct-only".to_owned()), "argv: {argv:?}");

        assert_eq!(
            extract_direct_only_worker_context(&json!({
                "service": "herdr-edge-prod",
                "edgeEnv": "prod",
                "stage": "stage-fallback",
                "edge_env": "legacy"
            }))
            .unwrap(),
            "herdr-edge-prod@prod"
        );
        assert_eq!(
            extract_direct_only_worker_context(&json!({
                "service": "herdr-edge",
                "stage": "staging",
                "edge_env": "legacy"
            }))
            .unwrap(),
            "herdr-edge@staging"
        );
        assert_eq!(
            extract_direct_only_worker_context(&json!({ "service": "herdr-edge" })).unwrap(),
            "herdr-edge@dev"
        );

        // 2) consume_pairing_with_direct_only rejects relay flag & HERDR_MCP_PAIRING_VIA_RELAY=1.
        let relay_err = consume_pairing_with_direct_only(
            "https://edge.example",
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            true,
            true,
        )
        .unwrap_err();
        assert!(relay_err.contains("--direct-only"), "got: {relay_err}");

        {
            let _env_lock = crate::test_env::lock();
            let _scoped = ScopedEnvGuard::set(&[("HERDR_MCP_PAIRING_VIA_RELAY", Some("1"))]);
            let env_err = consume_pairing_with_direct_only(
                "https://edge.example",
                TEST_PAIRING_ID,
                TEST_CODE,
                None,
                false,
                true,
            )
            .unwrap_err();
            assert!(
                env_err.contains("HERDR_MCP_PAIRING_VIA_RELAY"),
                "got: {env_err}"
            );
        }

        // 3) Mock Edge HTTP server for consume_direct_only_pairing_with_client:
        //    (a) valid /health + PoP strict verify + credential_id: null -> Ed25519
        //    (b) unexpected device_secret in response -> fail closed
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let srv = std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let path = req_line.split_whitespace().nth(1).unwrap().to_owned();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let t = line.trim_end_matches(['\r', '\n']);
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut req_body = vec![0u8; len];
                if len > 0 {
                    reader.read_exact(&mut req_body).unwrap();
                }
                let resp_body = match idx {
                    0 | 2 => {
                        assert_eq!(path, "/health");
                        r#"{"ok":true,"service":"herdr-edge-prod","edgeEnv":"prod","stage":"prod"}"#
                            .to_owned()
                    }
                    1 => {
                        assert_eq!(path, "/devices/pairings/consume");
                        let v: Value = serde_json::from_slice(&req_body).unwrap();
                        let pk = v["public_key"].as_str().unwrap();
                        let sig = v["public_key_proof"].as_str().unwrap();
                        let pop_input = crate::device_auth::build_direct_pair_pop_signing_input(
                            "127.0.0.1",
                            "herdr-edge-prod@prod",
                            TEST_PAIRING_ID,
                            pk,
                        );
                        crate::device_auth::verify_ed25519_strict(pk, sig, &pop_input)
                            .expect("direct-only PoP must verify strictly");
                        let pk_raw =
                            crate::device_auth::decode_canonical_b64u_fixed::<32>(pk).unwrap();
                        let fp = crate::device_auth::sha256_hex_bytes(&pk_raw);
                        json!({
                            "ok": true,
                            "device_id": dev,
                            "workstation_id": dev,
                            "credential_id": Value::Null,
                            "public_key_bound": true,
                            "transport_policy": "direct_only",
                            "public_key_fingerprint": fp,
                            "recovered_existing": false,
                        })
                        .to_string()
                    }
                    3 => {
                        assert_eq!(path, "/devices/pairings/consume");
                        let v: Value = serde_json::from_slice(&req_body).unwrap();
                        let pk = v["public_key"].as_str().unwrap();
                        let pk_raw =
                            crate::device_auth::decode_canonical_b64u_fixed::<32>(pk).unwrap();
                        let fp = crate::device_auth::sha256_hex_bytes(&pk_raw);
                        json!({
                            "ok": true,
                            "device_id": dev,
                            "workstation_id": dev,
                            "credential_id": Value::Null,
                            "device_secret": "devsec_unexpected",
                            "public_key_bound": true,
                            "transport_policy": "direct_only",
                            "public_key_fingerprint": fp,
                        })
                        .to_string()
                    }
                    _ => unreachable!(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let origin = format!("http://127.0.0.1:{port}");
        let enrolled = consume_direct_only_pairing_with_client(
            &client,
            &origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("direct-box"),
            None,
        )
        .unwrap();
        assert!(matches!(
            enrolled.auth,
            crate::device_auth::DeviceAuthMaterial::Ed25519(_)
        ));

        let bad_secret_err = consume_direct_only_pairing_with_client(
            &client,
            &origin,
            TEST_PAIRING_ID,
            TEST_CODE,
            Some("direct-box"),
            None,
        )
        .unwrap_err();
        assert!(
            bad_secret_err.contains("device_secret"),
            "got: {bad_secret_err}"
        );
        srv.join().unwrap();

        // 4) connect_macos_inner writes device-auth-meta.json on Ed25519,
        //    and a subsequent standard Bearer connect clears stale sidecar/Ed25519 slots.
        let dir = env::temp_dir().join(format!(
            "herdr-direct-sidecar-connect-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths {
            config_dir: dir.clone(),
            config_file: dir.join("config.json"),
            dev_state_dir: dir.join("dev-state"),
            herdr_socket: None,
            instance: InstanceId::default_instance(),
        };
        let kp = crate::device_auth::Ed25519Keypair::generate().unwrap();
        let ed_res = connect_macos_inner(
            &paths,
            "https://edge.example",
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, auth| {
                assert!(matches!(
                    auth,
                    crate::device_auth::DeviceAuthMaterial::Ed25519(_)
                ));
                Ok(())
            },
            Config::load_for_instance,
            write_config_atomic,
            |_, _, _| panic!("must not revoke"),
            |_, _| Ok(()),
            |_, _, _, _| Ok(()),
            |_| Ok(()),
            |_, _, _, _| {
                Ok(EnrolledCredential {
                    device_id: dev.to_owned(),
                    workstation_id: dev.to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::Ed25519(kp.clone()),
                    recovered_existing: false,
                    credential_persisted: false,
                    pairing_transport: Some(PairingTransport::Direct),
                    link_upstream_origin: None,
                })
            },
            false,
        );
        assert!(ed_res.is_ok(), "ed connect failed: {ed_res:?}");
        let meta = crate::device_auth::read_device_auth_meta(&dir)
            .expect("Ed25519 connect must persist device-auth-meta.json");
        assert_eq!(meta.auth_mode, "ed25519");

        let bearer_res = connect_macos_inner(
            &paths,
            "https://edge.example",
            TEST_PAIRING_ID,
            TEST_CODE,
            None,
            |_, _, _| Ok(()),
            Config::load_for_instance,
            write_config_atomic,
            |_, _, _| panic!("must not revoke"),
            |_, _| Ok(()),
            |_, _, _, _| Ok(()),
            |_| Ok(()),
            |_, _, _, _| {
                Ok(EnrolledCredential {
                    device_id: dev.to_owned(),
                    workstation_id: dev.to_owned(),
                    auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                        TEST_DEVICE_SECRET,
                    ),
                    recovered_existing: true,
                    credential_persisted: false,
                    pairing_transport: None,
                    link_upstream_origin: None,
                })
            },
            false,
        );
        assert!(bearer_res.is_ok(), "bearer connect failed: {bearer_res:?}");
        assert!(
            crate::device_auth::read_device_auth_meta(&dir).is_none(),
            "standard Bearer connect must clear stale device-auth-meta.json"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
