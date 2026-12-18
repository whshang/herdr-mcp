use crate::config::{Config, normalize_device_id};
use crate::progressive_skills as ps;
use crate::runtime_adapter::{AdmittedBackendConfig, EnvOverrides, RuntimeBackend};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const SELECTION_BACKEND_NATIVE: &str = "native";
pub(crate) const SELECTION_MODE_POLICY_AUTHORITY: &str = "policy_authority";
pub(crate) const SELECTION_WHY_NATIVE: &str = "local_or_enrolled_device_uses_native_policy_plane";
const HC_LIST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MachineVerbAccess {
    ReadOnly,
    Mutating,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MachineVerbDescriptor {
    pub(crate) verb: &'static str,
    pub(crate) method: &'static str,
    pub(crate) access: MachineVerbAccess,
    pub(crate) allowed_params: &'static [&'static str],
}

pub(crate) const MACHINE_VERB_DESCRIPTORS: &[MachineVerbDescriptor] = &[
    MachineVerbDescriptor {
        verb: "list",
        method: ps::MACHINE_LIST_METHOD,
        access: MachineVerbAccess::ReadOnly,
        allowed_params: &[],
    },
    MachineVerbDescriptor {
        verb: "exec",
        method: ps::MACHINE_EXEC_METHOD,
        access: MachineVerbAccess::Mutating,
        allowed_params: &[
            "device",
            "hc_machine",
            "machine",
            "command",
            "steps",
            "project_root",
            "workspace",
            "timeout_ms",
            "lease_holder_id",
            "lease_epoch",
            "lease_token",
        ],
    },
    MachineVerbDescriptor {
        verb: "file.read",
        method: ps::MACHINE_FILE_READ_METHOD,
        access: MachineVerbAccess::ReadOnly,
        allowed_params: &[
            "device",
            "hc_machine",
            "machine",
            "path",
            "start_line",
            "end_line",
            "max_bytes",
        ],
    },
    MachineVerbDescriptor {
        verb: "file.write",
        method: ps::MACHINE_FILE_WRITE_METHOD,
        access: MachineVerbAccess::Mutating,
        allowed_params: &[
            "device",
            "hc_machine",
            "machine",
            "path",
            "content",
            "overwrite",
            "confirm_dirty",
            "lease_holder_id",
            "lease_epoch",
            "lease_token",
        ],
    },
    MachineVerbDescriptor {
        verb: "file.edit",
        method: ps::MACHINE_FILE_EDIT_METHOD,
        access: MachineVerbAccess::Mutating,
        allowed_params: &[
            "device",
            "hc_machine",
            "machine",
            "path",
            "old_string",
            "new_string",
            "confirm_dirty",
            "lease_holder_id",
            "lease_epoch",
            "lease_token",
        ],
    },
];

pub(crate) fn descriptor_for_method(method: &str) -> Option<&'static MachineVerbDescriptor> {
    MACHINE_VERB_DESCRIPTORS
        .iter()
        .find(|desc| desc.method == method)
}

fn refusal_json(method: &str, code: &str, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "plane": "machine",
        "method": method,
        "code": code,
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": message.into(),
    })
}

fn optional_nonempty_str<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    method: &str,
) -> Result<Option<&'a str>, Value> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} parameter '{key}' must not be empty"),
                ))
            } else {
                Ok(Some(trimmed))
            }
        }
        Some(_) => Err(refusal_json(
            method,
            "invalid_params",
            format!("{method} parameter '{key}' must be a string"),
        )),
    }
}

fn read_only_config(admitted_config: Option<&AdmittedBackendConfig>) -> Result<Config, String> {
    if let Some(admitted) = admitted_config {
        return admitted.read_only_config();
    }
    let paths = crate::paths::RuntimePaths::discover()?;
    Config::read_only_for_instance(&paths.config_file, &paths.instance).map(|(cfg, _)| cfg)
}

fn local_workstation_name() -> String {
    for key in ["HERDR_DEVICE_NAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "localhost".to_owned()
}

/// Pre-`public_tool_route` and pre-ledger admission gate for `herdr_mcp.machine.*`.
/// Rejects unknown verbs, cross-plane selectors (`terminal_ref`), unknown parameter
/// keys, `HERDR_MCP_READONLY=1` mutations, S4 `hc_machine` operations, ambiguous
/// `machine` names, outer/inner `device` mismatches against `local_device_id`,
/// and secret paths before any Core socket connect or subprocess launch.
pub(crate) fn admit_machine_call(
    method: &str,
    outer_arguments: &Value,
    params: &Value,
    local_device_id: Option<&str>,
) -> Result<(), Value> {
    let Some(desc) = descriptor_for_method(method) else {
        return Err(refusal_json(
            method,
            "method_not_supported",
            format!("unknown machine plane method '{method}'"),
        ));
    };
    let Some(object) = params.as_object() else {
        return Err(refusal_json(
            method,
            "invalid_params",
            format!("{method} params must be a JSON object"),
        ));
    };

    if outer_arguments
        .get("idempotency_key")
        .is_some_and(|v| !v.is_null())
    {
        return Err(refusal_json(
            method,
            "invalid_params",
            format!(
                "{method} uses top-level client_request_id for idempotency, not idempotency_key"
            ),
        ));
    }
    if object.get("terminal_ref").is_some_and(|v| !v.is_null()) {
        return Err(refusal_json(
            method,
            "cross_plane_target_refused",
            format!("{method} belongs to the machine plane and never accepts terminal_ref"),
        ));
    }
    for forbidden in [
        "target",
        "backend_instance",
        "expected_generation",
        "object_generation",
        "client_request_id",
        "idempotency_key",
    ] {
        if object.get(forbidden).is_some_and(|v| !v.is_null()) {
            return Err(refusal_json(
                method,
                "invalid_params",
                format!("{method} does not accept '{forbidden}' inside params"),
            ));
        }
    }
    for key in object.keys() {
        if !desc.allowed_params.contains(&key.as_str()) {
            return Err(refusal_json(
                method,
                "invalid_params",
                format!("{method} does not accept unknown parameter '{key}'"),
            ));
        }
    }

    if desc.access == MachineVerbAccess::Mutating
        && let Err(mut refusal) = crate::mutation::check_global(method)
    {
        if let Some(obj) = refusal.as_object_mut() {
            obj.insert("plane".to_owned(), json!("machine"));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("fallback_allowed".to_owned(), json!(false));
            obj.insert("retryable".to_owned(), json!(false));
        }
        return Err(refusal);
    }

    let outer_device = outer_arguments
        .as_object()
        .map(|obj| optional_nonempty_str(obj, "device", method))
        .transpose()?
        .flatten();
    let inner_device = optional_nonempty_str(object, "device", method)?;
    let hc_machine = optional_nonempty_str(object, "hc_machine", method)?;
    let bare_machine = optional_nonempty_str(object, "machine", method)?;

    if (outer_device.is_some() || inner_device.is_some()) && hc_machine.is_some() {
        return Err(refusal_json(
            method,
            "invalid_params",
            "device and hc_machine are mutually exclusive; specify only one target namespace",
        ));
    }
    if let Some(name) = bare_machine {
        return Err(refusal_json(
            method,
            "ambiguous_machine",
            format!(
                "ambiguous machine selector '{name}': specify 'device' (dev_*) for enrolled devices or 'hc_machine' for Core machines; namespaces are never merged"
            ),
        ));
    }
    if let Some(hc_name) = hc_machine {
        return Err(json!({
            "ok": false,
            "plane": "machine",
            "method": method,
            "code": "capability_unavailable",
            "requested_verb": desc.verb,
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!(
                "remote hc_machine '{hc_name}' execution/file operations are not enabled in S3; use an enrolled native device or local workstation"
            ),
        }));
    }

    let normalized_outer = outer_device
        .map(|raw| {
            normalize_device_id(raw).map_err(|msg| refusal_json(method, "invalid_params", msg))
        })
        .transpose()?;
    let normalized_inner = inner_device
        .map(|raw| {
            normalize_device_id(raw).map_err(|msg| refusal_json(method, "invalid_params", msg))
        })
        .transpose()?;

    if let (Some(outer), Some(inner)) = (&normalized_outer, &normalized_inner)
        && outer != inner
    {
        return Err(refusal_json(
            method,
            "device_mismatch",
            format!("outer device '{outer}' conflicts with inner device '{inner}'"),
        ));
    }

    if let Some(target_device) = normalized_outer.or(normalized_inner) {
        let trusted_local = local_device_id.and_then(|id| normalize_device_id(id).ok());
        if trusted_local.as_deref() != Some(target_device.as_str()) {
            return Err(refusal_json(
                method,
                "device_mismatch",
                format!(
                    "device '{target_device}' does not match this workstation's trusted local_device_id"
                ),
            ));
        }
    }

    for path_key in ["path", "project_root"] {
        if let Some(raw_path) = optional_nonempty_str(object, path_key, method)?
            && crate::fs_security::denied_secret_path(Path::new(raw_path))
        {
            return Err(refusal_json(
                method,
                "secret_path_denied",
                format!("{method} denied secret path in '{path_key}'"),
            ));
        }
    }

    Ok(())
}

pub(crate) fn prepare_native_params(outer_arguments: &Value, params: &Value) -> Value {
    let Some(object) = params.as_object() else {
        return json!({});
    };
    let mut cleaned = object.clone();
    cleaned.remove("device");
    cleaned.remove("hc_machine");
    cleaned.remove("machine");
    if let Some(outer) = outer_arguments.as_object() {
        for lease_key in ["lease_holder_id", "lease_epoch", "lease_token"] {
            if !cleaned.contains_key(lease_key)
                && let Some(val) = outer.get(lease_key)
                && !val.is_null()
            {
                cleaned.insert(lease_key.to_owned(), val.clone());
            }
        }
    }
    Value::Object(cleaned)
}

pub(crate) fn attach_native_selection_echo(output: &mut Value, method: &str) {
    if let Some(object) = output.as_object_mut() {
        object.insert("plane".to_owned(), json!("machine"));
        object
            .entry("method".to_owned())
            .or_insert_with(|| json!(method));
        object.insert(
            "selected_backend".to_owned(),
            json!(SELECTION_BACKEND_NATIVE),
        );
        object.insert(
            "selection_mode".to_owned(),
            json!(SELECTION_MODE_POLICY_AUTHORITY),
        );
        object.insert("selection_why".to_owned(), json!(SELECTION_WHY_NATIVE));
        object.insert("fallback_allowed".to_owned(), json!(false));
    }
}

fn fetch_enrolled_devices(
    cfg: &Result<Config, String>,
    local_device_id: Option<&str>,
    local_name: &str,
) -> (Vec<Value>, Value) {
    let trusted_local_id = local_device_id.and_then(|id| normalize_device_id(id).ok());
    let local_fallback = |reason: &str| {
        let devices = match &trusted_local_id {
            Some(dev_id) => vec![json!({
                "device_id": dev_id,
                "name": local_name,
                "namespace": "enrolled_device",
                "backend_kind": SELECTION_BACKEND_NATIVE,
                "scope": "local",
                "state": "local_admitted",
                "via": "local_admitted_identity",
                "why": SELECTION_WHY_NATIVE,
            })],
            None => Vec::new(),
        };
        (
            devices,
            json!({
                "available": false,
                "source": "edge_device_inventory",
                "reason": reason,
            }),
        )
    };

    let Ok(loaded_cfg) = cfg else {
        return local_fallback("config_load_failed");
    };
    let Ok(paths) = crate::paths::RuntimePaths::discover() else {
        return local_fallback("runtime_paths_unavailable");
    };
    let Some(cross_cfg) =
        crate::mcp_stdio_shim::CrossDeviceClientConfig::from_paths_and_config(&paths, loaded_cfg)
    else {
        return local_fallback("edge_inventory_unconfigured");
    };
    match crate::mcp_stdio_shim::fetch_cross_device_inventory(&cross_cfg) {
        Ok(payload) => {
            if payload.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("device_inventory_unavailable");
                return local_fallback(reason);
            }
            let Some(rows) = payload.get("devices").and_then(Value::as_array) else {
                return local_fallback("invalid_device_inventory_payload");
            };
            let devices = rows
                .iter()
                .filter_map(|row| {
                    let device_id = row
                        .get("device_id")
                        .and_then(Value::as_str)
                        .and_then(|raw| normalize_device_id(raw).ok())?;
                    let name = row
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&device_id);
                    let authorization = row
                        .get("authorization")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let connection = row
                        .get("connection")
                        .and_then(Value::as_str)
                        .unwrap_or("offline");
                    let runtime_generation = row
                        .get("runtime_generation")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    Some(json!({
                        "device_id": device_id,
                        "name": name,
                        "authorization": authorization,
                        "runtime_generation": runtime_generation,
                        "namespace": "enrolled_device",
                        "backend_kind": SELECTION_BACKEND_NATIVE,
                        "scope": if trusted_local_id.as_deref() == Some(device_id.as_str()) {
                            "local"
                        } else {
                            "remote"
                        },
                        "state": connection,
                        "via": "edge_device_inventory",
                        "why": SELECTION_WHY_NATIVE,
                    }))
                })
                .collect();
            (
                devices,
                json!({
                    "available": true,
                    "source": "edge_device_inventory",
                    "reason": "edge_device_inventory_ok",
                }),
            )
        }
        Err(err) => local_fallback(err.code),
    }
}

pub(crate) fn handle_list(
    admitted_config: Option<&AdmittedBackendConfig>,
    backend: RuntimeBackend,
    local_device_id: Option<&str>,
    _params: &Value,
) -> Value {
    let cfg = read_only_config(admitted_config);
    let local_name = local_workstation_name();
    let trusted_local_id = local_device_id.and_then(|id| normalize_device_id(id).ok());

    let local = json!({
        "name": local_name,
        "device_id": trusted_local_id,
        "runtime_backend": backend.as_str(),
        "backend_kind": SELECTION_BACKEND_NATIVE,
        "namespace": "local",
    });

    let (enrolled_devices, enrolled_probe) =
        fetch_enrolled_devices(&cfg, local_device_id, &local_name);

    let (hc_machines, hc_probe) = match &cfg {
        Ok(loaded_cfg) => {
            let env = if loaded_cfg.runtime_herdr_core_socket.is_some() {
                Ok(EnvOverrides::default())
            } else {
                EnvOverrides::from_process()
            };
            match env.and_then(|env| {
                crate::runtime_adapter::resolve_herdr_core_socket_path(Some(loaded_cfg), &env)
            }) {
                Ok(socket_path) => {
                    match crate::core_terminal::list_hc_machines(
                        &socket_path,
                        Instant::now() + HC_LIST_TIMEOUT,
                    ) {
                        Ok(raw_machines) => {
                            let projected: Vec<Value> = raw_machines
                                .into_iter()
                                .map(|m| {
                                    let name = m
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .or_else(|| m.get("id").and_then(Value::as_str))
                                        .unwrap_or("unknown");
                                    let state =
                                        m.get("state").and_then(Value::as_str).unwrap_or("unknown");
                                    json!({
                                        "name": name,
                                        "state": state,
                                        "via": "herdr_core_unix_socket",
                                        "why": "hc_machine_snapshot_only_s3",
                                        "namespace": "hc_machine",
                                        "backend_kind": "hc",
                                    })
                                })
                                .collect();
                            (
                                projected,
                                json!({
                                    "available": true,
                                    "reason": "core_machine_list_ok",
                                }),
                            )
                        }
                        Err(err) => (
                            Vec::new(),
                            json!({
                                "available": false,
                                "reason": err.code,
                            }),
                        ),
                    }
                }
                Err(_) => (
                    Vec::new(),
                    json!({
                        "available": false,
                        "reason": "herdr_core_unconfigured",
                    }),
                ),
            }
        }
        Err(_) => (
            Vec::new(),
            json!({
                "available": false,
                "reason": "config_load_failed",
            }),
        ),
    };

    json!({
        "ok": true,
        "plane": "machine",
        "method": ps::MACHINE_LIST_METHOD,
        "selected_backend": SELECTION_BACKEND_NATIVE,
        "selection_mode": SELECTION_MODE_POLICY_AUTHORITY,
        "selection_why": SELECTION_WHY_NATIVE,
        "fallback_allowed": false,
        "local": local,
        "enrolled_devices": enrolled_devices,
        "enrolled_probe": enrolled_probe,
        "hc_machines": hc_machines,
        "hc_probe": hc_probe,
    })
}
