use crate::config::{Config, normalize_device_id};
use crate::progressive_skills as ps;
use crate::runtime_adapter::{AdmittedBackendConfig, EnvOverrides, RuntimeBackend};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const SELECTION_BACKEND_NATIVE: &str = "native";
pub(crate) const SELECTION_MODE_POLICY_AUTHORITY: &str = "policy_authority";
pub(crate) const SELECTION_WHY_NATIVE: &str = "local_or_enrolled_device_uses_native_policy_plane";
pub(crate) const SELECTION_BACKEND_HC: &str = "hc";
pub(crate) const SELECTION_MODE_EXPLICIT: &str = "explicit";
pub(crate) const SELECTION_WHY_HC: &str = "hc_machine_without_enrolled_herdr_mcp";
const HC_LIST_TIMEOUT: Duration = Duration::from_secs(3);
const HC_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(5);
const HC_FILE_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const HC_EXEC_DEFAULT_TIMEOUT_MS: u64 = 60_000;
const HC_EXEC_MAX_TIMEOUT_MS: u64 = 600_000;
const HC_EXEC_SOCKET_HEADROOM: Duration = Duration::from_secs(5);
const HC_FILE_MAX_BYTES: usize = 8 * 1024 * 1024;
const HC_EXEC_MAX_ARGV_ITEMS: usize = 64;
const HC_EXEC_MAX_TOTAL_ARGV_BYTES: usize = 64 * 1024;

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
            "argv",
            "steps",
            "cwd",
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
            "cwd",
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
            "cwd",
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
            "cwd",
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
            if trimmed.is_empty() || raw.contains('\0') {
                Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} parameter '{key}' must be non-empty and NUL-free"),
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

pub(crate) fn selected_hc_machine(params: &Value) -> Option<&str> {
    params
        .as_object()
        .and_then(|obj| obj.get("hc_machine"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_valid_hc_machine_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && !raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|' || ch == '/')
}

fn reject_hc_only_or_unsupported_fields(
    object: &Map<String, Value>,
    keys: &[&str],
    method: &str,
    context: &str,
) -> Result<(), Value> {
    for key in keys {
        if object.get(*key).is_some_and(|v| !v.is_null()) {
            return Err(refusal_json(
                method,
                "invalid_params",
                format!("{method} does not support '{key}' when {context}"),
            ));
        }
    }
    Ok(())
}

struct HcRemoteRequestSpec {
    hc_machine: String,
    rpc_method: &'static str,
    rpc_params: Value,
    rpc_timeout: Duration,
    read_path: Option<String>,
    read_max_bytes: Option<usize>,
}

fn parse_hc_remote_request(
    method: &str,
    hc_machine: &str,
    object: &Map<String, Value>,
) -> Result<HcRemoteRequestSpec, Value> {
    if !is_valid_hc_machine_token(hc_machine) {
        return Err(refusal_json(
            method,
            "invalid_params",
            format!(
                "{method} parameter 'hc_machine' must be a 1..=128 byte token without whitespace, '/', '|', or control characters"
            ),
        ));
    }
    if hc_machine.starts_with("dev_") || normalize_device_id(hc_machine).is_ok() {
        return Err(refusal_json(
            method,
            "invalid_params",
            format!(
                "{method} parameter 'hc_machine' cannot target an enrolled dev_* device; use 'device' instead"
            ),
        ));
    }

    match method {
        ps::MACHINE_EXEC_METHOD => {
            reject_hc_only_or_unsupported_fields(
                object,
                &[
                    "steps",
                    "workspace",
                    "lease_holder_id",
                    "lease_epoch",
                    "lease_token",
                ],
                method,
                "targeting hc_machine",
            )?;
            let command = optional_nonempty_str(object, "command", method)?;
            let argv = match object.get("argv") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) => {
                    if items.is_empty() || items.len() > HC_EXEC_MAX_ARGV_ITEMS {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!(
                                "{method} parameter 'argv' must have 1..={HC_EXEC_MAX_ARGV_ITEMS} items"
                            ),
                        ));
                    }
                    let mut total_bytes = 0usize;
                    let mut parsed = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(s) = item.as_str() else {
                            return Err(refusal_json(
                                method,
                                "invalid_params",
                                format!("{method} parameter 'argv' items must be strings"),
                            ));
                        };
                        if s.contains('\0') {
                            return Err(refusal_json(
                                method,
                                "invalid_params",
                                format!(
                                    "{method} parameter 'argv' items must not contain NUL bytes"
                                ),
                            ));
                        }
                        total_bytes = total_bytes.saturating_add(s.len());
                        if total_bytes > HC_EXEC_MAX_TOTAL_ARGV_BYTES {
                            return Err(refusal_json(
                                method,
                                "invalid_params",
                                format!(
                                    "{method} parameter 'argv' exceeds {HC_EXEC_MAX_TOTAL_ARGV_BYTES} bytes"
                                ),
                            ));
                        }
                        parsed.push(s.to_owned());
                    }
                    if parsed[0].is_empty() {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'argv[0]' must not be empty"),
                        ));
                    }
                    Some(parsed)
                }
                Some(_) => {
                    return Err(refusal_json(
                        method,
                        "invalid_params",
                        format!("{method} parameter 'argv' must be an array of strings"),
                    ));
                }
            };
            if command.is_some() == argv.is_some() {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} on hc_machine requires exactly one of 'command' or 'argv'"),
                ));
            }
            let cwd = optional_nonempty_str(object, "cwd", method)?;
            let project_root = optional_nonempty_str(object, "project_root", method)?;
            if cwd.is_some() && project_root.is_some() {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} parameters 'cwd' and 'project_root' are mutually exclusive"),
                ));
            }
            let timeout_ms = match object.get("timeout_ms") {
                None | Some(Value::Null) => HC_EXEC_DEFAULT_TIMEOUT_MS,
                Some(v) => {
                    let Some(ms) = v.as_u64() else {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'timeout_ms' must be a positive integer"),
                        ));
                    };
                    if ms == 0 || ms > HC_EXEC_MAX_TIMEOUT_MS {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!(
                                "{method} parameter 'timeout_ms' must be between 1 and {HC_EXEC_MAX_TIMEOUT_MS}"
                            ),
                        ));
                    }
                    ms
                }
            };

            let mut rpc_params = Map::new();
            rpc_params.insert("on".to_owned(), json!(hc_machine));
            if let Some(cmd) = command {
                rpc_params.insert("line".to_owned(), json!(cmd));
            }
            if let Some(args) = argv {
                rpc_params.insert("argv".to_owned(), json!(args));
            }
            if let Some(dir) = cwd.or(project_root) {
                rpc_params.insert("cwd".to_owned(), json!(dir));
            }
            rpc_params.insert("timeout".to_owned(), json!((timeout_ms as f64) / 1000.0));

            Ok(HcRemoteRequestSpec {
                hc_machine: hc_machine.to_owned(),
                rpc_method: "machine.exec",
                rpc_params: Value::Object(rpc_params),
                rpc_timeout: Duration::from_millis(timeout_ms) + HC_EXEC_SOCKET_HEADROOM,
                read_path: None,
                read_max_bytes: None,
            })
        }
        ps::MACHINE_FILE_READ_METHOD => {
            let path = optional_nonempty_str(object, "path", method)?.ok_or_else(|| {
                refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires non-empty 'path'"),
                )
            })?;
            let cwd = optional_nonempty_str(object, "cwd", method)?;
            let start_line = match object.get("start_line") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(line) = v.as_u64() else {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'start_line' must be an integer >= 1"),
                        ));
                    };
                    if line == 0 {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'start_line' must be >= 1"),
                        ));
                    }
                    Some(line)
                }
            };
            let end_line = match object.get("end_line") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(line) = v.as_u64() else {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'end_line' must be an integer >= 1"),
                        ));
                    };
                    let min_line = start_line.unwrap_or(1);
                    if line < min_line {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'end_line' must be >= {min_line}"),
                        ));
                    }
                    Some(line)
                }
            };
            let max_bytes = match object.get("max_bytes") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(n) = v.as_u64().and_then(|u| usize::try_from(u).ok()) else {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!("{method} parameter 'max_bytes' must be a positive integer"),
                        ));
                    };
                    if n == 0 || n > HC_FILE_MAX_BYTES {
                        return Err(refusal_json(
                            method,
                            "invalid_params",
                            format!(
                                "{method} parameter 'max_bytes' must be between 1 and {HC_FILE_MAX_BYTES}"
                            ),
                        ));
                    }
                    Some(n)
                }
            };

            let mut rpc_params = Map::new();
            rpc_params.insert("on".to_owned(), json!(hc_machine));
            rpc_params.insert("path".to_owned(), json!(path));
            if let Some(dir) = cwd {
                rpc_params.insert("cwd".to_owned(), json!(dir));
            }
            if let Some(offset) = start_line {
                rpc_params.insert("offset".to_owned(), json!(offset));
            }
            if let Some(end) = end_line {
                let first = start_line.unwrap_or(1);
                rpc_params.insert("limit".to_owned(), json!(end - first + 1));
            }

            Ok(HcRemoteRequestSpec {
                hc_machine: hc_machine.to_owned(),
                rpc_method: "file.read",
                rpc_params: Value::Object(rpc_params),
                rpc_timeout: HC_FILE_RPC_TIMEOUT,
                read_path: Some(path.to_owned()),
                read_max_bytes: max_bytes,
            })
        }
        ps::MACHINE_FILE_WRITE_METHOD => {
            use base64::Engine as _;
            reject_hc_only_or_unsupported_fields(
                object,
                &[
                    "confirm_dirty",
                    "lease_holder_id",
                    "lease_epoch",
                    "lease_token",
                ],
                method,
                "targeting hc_machine",
            )?;
            let path = optional_nonempty_str(object, "path", method)?.ok_or_else(|| {
                refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires non-empty 'path'"),
                )
            })?;
            let Some(content) = object.get("content").and_then(Value::as_str) else {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires string 'content'"),
                ));
            };
            if content.len() > HC_FILE_MAX_BYTES {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} parameter 'content' exceeds {HC_FILE_MAX_BYTES} bytes"),
                ));
            }
            match object.get("overwrite") {
                None | Some(Value::Null) | Some(Value::Bool(true)) => {}
                Some(Value::Bool(false)) => {
                    return Err(refusal_json(
                        method,
                        "invalid_params",
                        format!(
                            "{method} on hc_machine does not support overwrite=false (Core file.write always replaces atomically)"
                        ),
                    ));
                }
                Some(_) => {
                    return Err(refusal_json(
                        method,
                        "invalid_params",
                        format!("{method} parameter 'overwrite' must be a boolean"),
                    ));
                }
            }
            let cwd = optional_nonempty_str(object, "cwd", method)?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
            let mut rpc_params = Map::new();
            rpc_params.insert("on".to_owned(), json!(hc_machine));
            rpc_params.insert("path".to_owned(), json!(path));
            rpc_params.insert("data".to_owned(), json!(encoded));
            if let Some(dir) = cwd {
                rpc_params.insert("cwd".to_owned(), json!(dir));
            }

            Ok(HcRemoteRequestSpec {
                hc_machine: hc_machine.to_owned(),
                rpc_method: "file.write",
                rpc_params: Value::Object(rpc_params),
                rpc_timeout: HC_FILE_RPC_TIMEOUT,
                read_path: None,
                read_max_bytes: None,
            })
        }
        ps::MACHINE_FILE_EDIT_METHOD => {
            reject_hc_only_or_unsupported_fields(
                object,
                &[
                    "confirm_dirty",
                    "lease_holder_id",
                    "lease_epoch",
                    "lease_token",
                ],
                method,
                "targeting hc_machine",
            )?;
            let path = optional_nonempty_str(object, "path", method)?.ok_or_else(|| {
                refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires non-empty 'path'"),
                )
            })?;
            let Some(old_string) = object.get("old_string").and_then(Value::as_str) else {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires string 'old_string'"),
                ));
            };
            if old_string.is_empty() {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} parameter 'old_string' must not be empty"),
                ));
            }
            let Some(new_string) = object.get("new_string").and_then(Value::as_str) else {
                return Err(refusal_json(
                    method,
                    "invalid_params",
                    format!("{method} requires string 'new_string'"),
                ));
            };
            let cwd = optional_nonempty_str(object, "cwd", method)?;
            let mut rpc_params = Map::new();
            rpc_params.insert("on".to_owned(), json!(hc_machine));
            rpc_params.insert("path".to_owned(), json!(path));
            rpc_params.insert(
                "edits".to_owned(),
                json!([{"old": old_string, "new": new_string}]),
            );
            if let Some(dir) = cwd {
                rpc_params.insert("cwd".to_owned(), json!(dir));
            }

            Ok(HcRemoteRequestSpec {
                hc_machine: hc_machine.to_owned(),
                rpc_method: "file.edit",
                rpc_params: Value::Object(rpc_params),
                rpc_timeout: HC_FILE_RPC_TIMEOUT,
                read_path: None,
                read_max_bytes: None,
            })
        }
        _ => Err(refusal_json(
            method,
            "method_not_supported",
            format!("{method} does not support hc_machine"),
        )),
    }
}

/// Pre-`public_tool_route` and pre-ledger admission gate for `herdr_mcp.machine.*`.
/// Rejects unknown verbs, cross-plane selectors (`terminal_ref`), unknown parameter
/// keys, `HERDR_MCP_READONLY=1` mutations, invalid `hc_machine` parameters, ambiguous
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
        for path_key in ["path", "project_root", "cwd"] {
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
        parse_hc_remote_request(method, hc_name, object)?;
        return Ok(());
    }

    reject_hc_only_or_unsupported_fields(
        object,
        &["argv", "cwd"],
        method,
        "targeting native workstation",
    )?;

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

fn resolve_core_socket_for_machine(
    admitted_config: Option<&AdmittedBackendConfig>,
    route_core_socket: Option<&Path>,
) -> Result<std::path::PathBuf, String> {
    if let Some(path) = route_core_socket {
        return Ok(path.to_path_buf());
    }
    let loaded_cfg = read_only_config(admitted_config)?;
    let env = if loaded_cfg.runtime_herdr_core_socket.is_some() {
        EnvOverrides::default()
    } else {
        EnvOverrides::from_process()?
    };
    crate::runtime_adapter::resolve_herdr_core_socket_path(Some(&loaded_cfg), &env)
}

fn hc_selection_fields(
    object: &mut Map<String, Value>,
    method: &str,
    hc_machine: &str,
    info: Option<&crate::core_terminal::CoreEndpointInfo>,
) {
    object.insert("plane".to_owned(), json!("machine"));
    object.insert("method".to_owned(), json!(method));
    object.insert("selected_backend".to_owned(), json!(SELECTION_BACKEND_HC));
    object.insert("selection_mode".to_owned(), json!(SELECTION_MODE_EXPLICIT));
    object.insert("selection_why".to_owned(), json!(SELECTION_WHY_HC));
    object.insert("fallback_allowed".to_owned(), json!(false));
    object.insert("hc_machine".to_owned(), json!(hc_machine));
    if let Some(info) = info {
        object.insert(
            "endpoint_identity".to_owned(),
            json!(info.endpoint_identity),
        );
        object.insert(
            "endpoint_generation".to_owned(),
            json!(info.endpoint_generation),
        );
    }
}

fn hc_protocol_error(
    method: &str,
    hc_machine: &str,
    info: &crate::core_terminal::CoreEndpointInfo,
    delivery_state: &str,
    message: impl Into<String>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("ok".to_owned(), json!(false));
    obj.insert("code".to_owned(), json!("protocol_error"));
    obj.insert("delivery_state".to_owned(), json!(delivery_state));
    if delivery_state == "unknown" {
        obj.insert("delivery_uncertain".to_owned(), json!(true));
    }
    obj.insert("retryable".to_owned(), json!(false));
    obj.insert("message".to_owned(), json!(message.into()));
    hc_selection_fields(&mut obj, method, hc_machine, Some(info));
    Value::Object(obj)
}

pub(crate) fn handle_hc_remote_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    route_core_socket: Option<&Path>,
    method: &str,
    params: &Value,
) -> Value {
    let Some(object) = params.as_object() else {
        return refusal_json(
            method,
            "invalid_params",
            format!("{method} params must be a JSON object"),
        );
    };
    let Some(hc_machine) = selected_hc_machine(params) else {
        return refusal_json(
            method,
            "invalid_params",
            format!("{method} missing non-empty 'hc_machine'"),
        );
    };
    let spec = match parse_hc_remote_request(method, hc_machine, object) {
        Ok(spec) => spec,
        Err(refusal) => return refusal,
    };

    let socket_path = match resolve_core_socket_for_machine(admitted_config, route_core_socket) {
        Ok(path) => path,
        Err(reason) => {
            let mut obj = Map::new();
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!("capability_unavailable"));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert("message".to_owned(), json!(reason));
            hc_selection_fields(&mut obj, method, &spec.hc_machine, None);
            return Value::Object(obj);
        }
    };

    match crate::core_terminal::call_hc_remote_machine_rpc(
        &socket_path,
        &spec.hc_machine,
        spec.rpc_method,
        spec.rpc_params,
        HC_PREFLIGHT_TIMEOUT,
        spec.rpc_timeout,
    )
    .map_err(|err| *err)
    {
        Ok(outcome) => {
            let info = outcome.info;
            let result = outcome.result;
            match method {
                ps::MACHINE_EXEC_METHOD => {
                    use base64::Engine as _;
                    let code = match result.get("code") {
                        None | Some(Value::Null) => None,
                        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                            Some(n) => Some(n),
                            None => {
                                return hc_protocol_error(
                                    method,
                                    &spec.hc_machine,
                                    &info,
                                    "unknown",
                                    "herdr-core machine.exec reply has invalid 'code'",
                                );
                            }
                        },
                    };
                    let signal = match result.get("signal") {
                        None | Some(Value::Null) => None,
                        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                            Some(n) => Some(n),
                            None => {
                                return hc_protocol_error(
                                    method,
                                    &spec.hc_machine,
                                    &info,
                                    "unknown",
                                    "herdr-core machine.exec reply has invalid 'signal'",
                                );
                            }
                        },
                    };
                    let Some(stdout_b64) = result.get("stdout").and_then(Value::as_str) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply missing string 'stdout'",
                        );
                    };
                    let Some(stderr_b64) = result.get("stderr").and_then(Value::as_str) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply missing string 'stderr'",
                        );
                    };
                    let Ok(stdout_raw) =
                        base64::engine::general_purpose::STANDARD.decode(stdout_b64)
                    else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply contained invalid base64 'stdout'",
                        );
                    };
                    let Ok(stderr_raw) =
                        base64::engine::general_purpose::STANDARD.decode(stderr_b64)
                    else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply contained invalid base64 'stderr'",
                        );
                    };
                    let Some(truncated) = result.get("truncated").and_then(Value::as_bool) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply missing boolean 'truncated'",
                        );
                    };
                    let Some(timed_out) = result.get("timed_out").and_then(Value::as_bool) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply missing boolean 'timed_out'",
                        );
                    };
                    let Some(ms) = result.get("ms").and_then(Value::as_u64) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core machine.exec reply missing integer 'ms'",
                        );
                    };

                    let stdout_text = String::from_utf8_lossy(&stdout_raw).into_owned();
                    let stderr_text = String::from_utf8_lossy(&stderr_raw).into_owned();
                    let command_succeeded = code == Some(0) && signal.is_none() && !timed_out;

                    let mut obj = Map::new();
                    obj.insert("ok".to_owned(), json!(true));
                    obj.insert("delivery_state".to_owned(), json!("delivered"));
                    obj.insert("code".to_owned(), json!(code));
                    obj.insert("exit_code".to_owned(), json!(code));
                    obj.insert("signal".to_owned(), json!(signal));
                    obj.insert("truncated".to_owned(), json!(truncated));
                    obj.insert("timed_out".to_owned(), json!(timed_out));
                    obj.insert("ms".to_owned(), json!(ms));
                    obj.insert("command_succeeded".to_owned(), json!(command_succeeded));
                    obj.insert("stdout".to_owned(), json!(stdout_text));
                    obj.insert("stderr".to_owned(), json!(stderr_text));
                    obj.insert("stdout_base64".to_owned(), json!(stdout_b64));
                    obj.insert("stderr_base64".to_owned(), json!(stderr_b64));
                    obj.insert("stdout_bytes".to_owned(), json!(stdout_raw.len()));
                    obj.insert("stderr_bytes".to_owned(), json!(stderr_raw.len()));
                    hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
                    Value::Object(obj)
                }
                ps::MACHINE_FILE_READ_METHOD => {
                    let Some(raw_text) = result.get("text").and_then(Value::as_str) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "not_delivered",
                            "herdr-core file.read reply missing string 'text'",
                        );
                    };
                    let Some(first) = result.get("first").and_then(Value::as_u64) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "not_delivered",
                            "herdr-core file.read reply missing integer 'first'",
                        );
                    };
                    let Some(last) = result.get("last").and_then(Value::as_u64) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "not_delivered",
                            "herdr-core file.read reply missing integer 'last'",
                        );
                    };
                    let Some(lines) = result.get("lines").and_then(Value::as_u64) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "not_delivered",
                            "herdr-core file.read reply missing integer 'lines'",
                        );
                    };

                    let (text, truncated) = match spec.read_max_bytes {
                        Some(limit) if raw_text.len() > limit => (
                            crate::tmux_terminal::truncate_utf8_prefix(raw_text, limit),
                            true,
                        ),
                        _ => (raw_text.to_owned(), false),
                    };
                    let bytes = text.len();
                    let mut obj = Map::new();
                    obj.insert("ok".to_owned(), json!(true));
                    obj.insert(
                        "path".to_owned(),
                        json!(spec.read_path.as_deref().unwrap_or_default()),
                    );
                    obj.insert("text".to_owned(), json!(text));
                    obj.insert("content".to_owned(), json!(text));
                    obj.insert("first".to_owned(), json!(first));
                    obj.insert("last".to_owned(), json!(last));
                    obj.insert("lines".to_owned(), json!(lines));
                    obj.insert("bytes".to_owned(), json!(bytes));
                    obj.insert("truncated".to_owned(), json!(truncated));
                    hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
                    Value::Object(obj)
                }
                ps::MACHINE_FILE_WRITE_METHOD | ps::MACHINE_FILE_EDIT_METHOD => {
                    let Some(path) = result.get("path").and_then(Value::as_str) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core file reply missing string 'path'",
                        );
                    };
                    let Some(bytes) = result.get("bytes").and_then(Value::as_u64) else {
                        return hc_protocol_error(
                            method,
                            &spec.hc_machine,
                            &info,
                            "unknown",
                            "herdr-core file reply missing integer 'bytes'",
                        );
                    };
                    let mut obj = Map::new();
                    obj.insert("ok".to_owned(), json!(true));
                    obj.insert("delivery_state".to_owned(), json!("delivered"));
                    obj.insert("path".to_owned(), json!(path));
                    obj.insert("bytes".to_owned(), json!(bytes));
                    hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
                    Value::Object(obj)
                }
                _ => refusal_json(
                    method,
                    "method_not_supported",
                    format!("unsupported machine plane method '{method}'"),
                ),
            }
        }
        Err(crate::core_terminal::HcRemoteRpcError::CapabilityUnavailable {
            info,
            missing_method,
        }) => {
            let requested_verb = descriptor_for_method(method)
                .map(|d| d.verb)
                .unwrap_or("unknown");
            let mut obj = Map::new();
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!("capability_unavailable"));
            obj.insert("requested_verb".to_owned(), json!(requested_verb));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert(
                "message".to_owned(),
                json!(format!(
                    "herdr-core hello did not advertise '{missing_method}'"
                )),
            );
            hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
            Value::Object(obj)
        }
        Err(crate::core_terminal::HcRemoteRpcError::MachineUnknown { info }) => {
            let mut obj = Map::new();
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!("machine_unknown"));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert(
                "message".to_owned(),
                json!(format!(
                    "hc_machine '{}' was not found in Core machine.list",
                    spec.hc_machine
                )),
            );
            hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
            Value::Object(obj)
        }
        Err(crate::core_terminal::HcRemoteRpcError::MachineNotConnected {
            info,
            state,
            state_reason,
            message,
        }) => {
            let code = if state == "unreachable" {
                "hc_machine_unreachable"
            } else {
                "hc_machine_not_connected"
            };
            let mut obj = Map::new();
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!(code));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("retryable".to_owned(), json!(false));
            obj.insert("machine_state".to_owned(), json!(state));
            obj.insert("state_reason".to_owned(), json!(state_reason));
            obj.insert("message".to_owned(), json!(message));
            hc_selection_fields(&mut obj, method, &spec.hc_machine, Some(&info));
            Value::Object(obj)
        }
        Err(crate::core_terminal::HcRemoteRpcError::RpcFailed { info, error }) => {
            let mut obj = Map::new();
            obj.insert("ok".to_owned(), json!(false));
            obj.insert("code".to_owned(), json!(error.code));
            obj.insert("delivery_state".to_owned(), json!(error.delivery_state));
            if error.delivery_state == "unknown" {
                obj.insert("delivery_uncertain".to_owned(), json!(true));
            }
            obj.insert("retryable".to_owned(), json!(error.retryable));
            obj.insert("message".to_owned(), json!(error.message));
            hc_selection_fields(&mut obj, method, &spec.hc_machine, info.as_ref());
            Value::Object(obj)
        }
    }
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
                                    let mut entry = json!({
                                        "name": name,
                                        "state": state,
                                        "via": "herdr_core_unix_socket",
                                        "why": SELECTION_WHY_HC,
                                        "namespace": "hc_machine",
                                        "backend_kind": SELECTION_BACKEND_HC,
                                    });
                                    if let Some(obj) = entry.as_object_mut() {
                                        if let Some(reason) = m.get("why").and_then(Value::as_str) {
                                            obj.insert("state_reason".to_owned(), json!(reason));
                                        }
                                        for field in
                                            ["id", "host", "version", "temporary", "since_ms"]
                                        {
                                            if let Some(val) = m.get(field)
                                                && !val.is_null()
                                            {
                                                obj.insert(field.to_owned(), val.clone());
                                            }
                                        }
                                    }
                                    entry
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

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn parse_hc_remote_request_validation_and_exec_contract_tests() {
        // Invalid hc_machine tokens and enrolled dev_* rejection
        for bad in ["", "bad space", "bad/slash", "bad|pipe", "dev_abc123"] {
            let err = parse_hc_remote_request(
                ps::MACHINE_EXEC_METHOD,
                bad,
                &map(json!({"command": "echo hi"})),
            )
            .err()
            .unwrap();
            assert_eq!(err["code"], json!("invalid_params"), "{bad}: {err}");
        }

        // exec: command vs argv mutual exclusion, cwd vs project_root, timeout_ms, unsupported fields, NUL
        let both = parse_hc_remote_request(
            ps::MACHINE_EXEC_METHOD,
            "r5c",
            &map(json!({"command": "echo", "argv": ["echo"]})),
        )
        .err()
        .unwrap();
        assert_eq!(both["code"], json!("invalid_params"));

        let neither = parse_hc_remote_request(ps::MACHINE_EXEC_METHOD, "r5c", &map(json!({})))
            .err()
            .unwrap();
        assert_eq!(neither["code"], json!("invalid_params"));

        let cwd_conflict = parse_hc_remote_request(
            ps::MACHINE_EXEC_METHOD,
            "r5c",
            &map(json!({"command": "pwd", "cwd": "/tmp", "project_root": "/tmp"})),
        )
        .err()
        .unwrap();
        assert_eq!(cwd_conflict["code"], json!("invalid_params"));

        for bad_to in [json!(0), json!(HC_EXEC_MAX_TIMEOUT_MS + 1), json!("1000")] {
            let err = parse_hc_remote_request(
                ps::MACHINE_EXEC_METHOD,
                "r5c",
                &map(json!({"command": "pwd", "timeout_ms": bad_to})),
            )
            .err()
            .unwrap();
            assert_eq!(err["code"], json!("invalid_params"));
        }

        let nul_cmd = parse_hc_remote_request(
            ps::MACHINE_EXEC_METHOD,
            "r5c",
            &map(json!({"command": "echo\0hi"})),
        )
        .err()
        .unwrap();
        assert_eq!(nul_cmd["code"], json!("invalid_params"), "{nul_cmd}");

        let nul_argv = parse_hc_remote_request(
            ps::MACHINE_EXEC_METHOD,
            "r5c",
            &map(json!({"argv": ["echo", "a\0b"]})),
        )
        .err()
        .unwrap();
        assert_eq!(nul_argv["code"], json!("invalid_params"), "{nul_argv}");

        let ok_exec = parse_hc_remote_request(
            ps::MACHINE_EXEC_METHOD,
            "r5c",
            &map(json!({"argv": ["echo", "ok"], "cwd": "/tmp", "timeout_ms": 5000})),
        )
        .unwrap_or_else(|e| panic!("unexpected err: {e}"));
        assert_eq!(ok_exec.rpc_method, "machine.exec");
        assert_eq!(ok_exec.rpc_params["on"], json!("r5c"));

        // file.read bounds & NUL
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_READ_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "start_line": 0})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_READ_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "start_line": 5, "end_line": 3})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_READ_METHOD,
                "r5c",
                &map(json!({"path": "a\0.txt"})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );

        // file.write overwrite=false & NUL cwd
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_WRITE_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "content": "hi", "overwrite": false})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_WRITE_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "content": "hi", "cwd": "/tmp\0x"})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );

        // file.edit empty old_string & unsupported confirm_dirty
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_EDIT_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "old_string": "", "new_string": "x"})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );
        assert_eq!(
            parse_hc_remote_request(
                ps::MACHINE_FILE_EDIT_METHOD,
                "r5c",
                &map(json!({"path": "a.txt", "old_string": "a", "new_string": "b", "confirm_dirty": true})),
            )
            .err()
            .unwrap()["code"],
            json!("invalid_params")
        );
    }
}
