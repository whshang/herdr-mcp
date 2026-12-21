//! H1-4: Local daily verbs (`file read|write|edit`, `agent dispatch`, `status`
//! enrichment, `doctor`, `device ls`, `permissions verify|status`).

use super::*;
use crate::durable_request_ledger;
use crate::fs_security;
use crate::herdr;
use crate::local_agent_cli;
#[cfg(any(target_os = "macos", test))]
use crate::macos_permissions::PermissionState;
use crate::macos_permissions::{self, PermissionReport};
use crate::mcp;
use crate::mcp_http::TAILNET_WAIT_CLAMP_MS;
use crate::progressive_skills::{TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD, TERMINAL_RM_METHOD};
use crate::prompt;
use crate::request_ledger;
use crate::runtime_adapter::RuntimeProcessAdmissionObservation;
use crate::snapshot;
use crate::status;
use crate::worker;
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HM_FILE_WRITE_MAX_BYTES: usize = 4 * 1024 * 1024;
const HM_AGENT_WAIT_MAX_TIMEOUT_MS: u64 = TAILNET_WAIT_CLAMP_MS;
const HM_WAIT_POLL_BACKOFF_MS: [u64; 5] = [10, 20, 50, 100, 200];
const HM_EVENTS_DEFAULT_LIMIT: usize = 50;
const HM_EVENTS_MAX_LIMIT: usize = 200;
const HM_LOCAL_LEDGER_SCOPE: &str = "hm-local";

#[derive(Debug, Clone, Default)]
pub(super) struct HmDailyOverrides {
    pub(super) local_mcp_override: Option<(String, String)>,
    pub(super) stdin_override: Option<String>,
    pub(super) permissions_override: Option<Result<PermissionReport, String>>,
    pub(super) doctor_admission_override: Option<RuntimeProcessAdmissionObservation>,
    pub(super) test_isolated: bool,
    #[cfg(test)]
    pub(super) wait_virtual_step_ms: Option<u64>,
}

impl HmDailyOverrides {
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn isolated() -> Self {
        Self {
            test_isolated: true,
            ..Self::default()
        }
    }
}

pub(super) fn hm_unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn backend_label(ctx: &HmLocalCoreContext) -> &'static str {
    match ctx.backend_selection.as_ref().map(|s| s.backend) {
        Some(RuntimeBackend::Tui) => "tui",
        Some(RuntimeBackend::None) => "none",
        Some(RuntimeBackend::HerdrCore) | None => "herdr-core",
    }
}

fn err_raw(code: &str, runtime: &str, msg: impl Into<String>) -> Value {
    json!({
        "ok": false, "code": code, "runtime": runtime,
        "delivery_state": "not_delivered", "retryable": false,
        "fallback_allowed": false, "message": msg.into(),
    })
}

fn err_resp(
    cmd: &str,
    target: Option<&str>,
    code: &str,
    rt: &str,
    msg: impl Into<String>,
    fmt: OutputFormat,
) -> HmResponse {
    project_tool_response(cmd, target, err_raw(code, rt, msg), fmt)
}

fn stamp_defaults(raw: &mut Value, rt: &str) {
    if let Some(obj) = raw.as_object_mut() {
        obj.entry("runtime".to_owned()).or_insert_with(|| json!(rt));
        obj.entry("fallback_allowed".to_owned())
            .or_insert_with(|| json!(false));
    }
}

struct FlagScanner<'a> {
    cmd: &'static str,
    on_device: Option<&'a str>,
    usage: &'static str,
    fmt: OutputFormat,
    rest: &'a [String],
    i: usize,
}

impl<'a> FlagScanner<'a> {
    fn new(
        cmd: &'static str,
        rest: &'a [String],
        on_device: Option<&'a str>,
        usage: &'static str,
        fmt: OutputFormat,
    ) -> Self {
        Self {
            cmd,
            on_device,
            usage,
            fmt,
            rest,
            i: 0,
        }
    }

    fn cur(&self) -> Option<&'a str> {
        self.rest.get(self.i).map(String::as_str)
    }

    fn usage_err(&self, target: Option<&str>, msg: impl Into<String>) -> HmResponse {
        usage_error_response(self.cmd, target, msg, self.usage, self.fmt)
    }

    fn value(
        &mut self,
        names: &[&str],
        seen: bool,
        missing: &str,
    ) -> Result<Option<&'a str>, HmResponse> {
        match_value_flag(
            self.rest,
            &mut self.i,
            names,
            seen,
            self.cmd,
            self.on_device,
            missing,
            self.usage,
            self.fmt,
        )
    }

    fn str_opt(
        &mut self,
        names: &[&str],
        slot: &mut Option<String>,
        missing: &str,
    ) -> Result<bool, HmResponse> {
        let Some(v) = self.value(names, slot.is_some(), missing)? else {
            return Ok(false);
        };
        *slot = Some(v.to_owned());
        Ok(true)
    }

    fn u64_opt(
        &mut self,
        name: &str,
        slot: &mut Option<u64>,
        max: u64,
    ) -> Result<bool, HmResponse> {
        let missing = format!("'{name}' requires an integer");
        let Some(v) = self.value(&[name], slot.is_some(), &missing)? else {
            return Ok(false);
        };
        *slot = Some(parse_u64_flag(self.cmd, name, v, 1, max, self.fmt)?);
        Ok(true)
    }

    fn usize_opt(
        &mut self,
        name: &str,
        slot: &mut Option<usize>,
        max: usize,
    ) -> Result<bool, HmResponse> {
        let missing = format!("'{name}' requires a positive integer");
        let Some(v) = self.value(&[name], slot.is_some(), &missing)? else {
            return Ok(false);
        };
        *slot = Some(parse_usize_flag(self.cmd, name, v, 1, max, self.fmt)?);
        Ok(true)
    }

    fn bool_flag(&mut self, name: &str, slot: &mut bool) -> Result<bool, HmResponse> {
        if self.cur() != Some(name) {
            return Ok(false);
        }
        if *slot {
            return Err(self.usage_err(self.on_device, format!("duplicate '{name}' flag")));
        }
        *slot = true;
        self.i += 1;
        Ok(true)
    }
}

fn ensure_no_extra_args(
    cmd: &str,
    rest: &[String],
    usage: &str,
    fmt: OutputFormat,
) -> Result<(), HmResponse> {
    if let Some(arg) = rest.first() {
        let msg = format!(
            "unexpected argument '{}' for 'hm {cmd}'",
            sanitize_for_message(arg)
        );
        return Err(usage_error_response(cmd, None, msg, usage, fmt));
    }
    Ok(())
}

fn check_cross_device_file(
    cmd: &str,
    on_device: Option<&str>,
    path: Option<&str>,
    fmt: OutputFormat,
) -> Result<(), HmResponse> {
    let Some(dev) = on_device else { return Ok(()) };
    let res = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
    let canon = path.map_or_else(
        || res.normalized_device.clone(),
        |p| format!("{}/{p}", res.normalized_device),
    );
    Err(cross_device_unsupported_response(
        cmd, &res, path, "file", None, &canon, fmt,
    ))
}

fn read_write_stdin(ctx: &HmLocalCoreContext) -> Result<String, (&'static str, String)> {
    let too_large = || {
        (
            "invalid_argument",
            format!(
                "stdin content exceeds maximum allowed size of {HM_FILE_WRITE_MAX_BYTES} bytes"
            ),
        )
    };
    if let Some(content) = ctx.daily.stdin_override.as_ref() {
        return (content.len() <= HM_FILE_WRITE_MAX_BYTES)
            .then(|| content.clone())
            .ok_or_else(too_large);
    }
    let mut bytes = Vec::new();
    let limit = u64::try_from(HM_FILE_WRITE_MAX_BYTES + 1).unwrap_or(u64::MAX);
    std::io::stdin()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            (
                "io_error",
                format!("failed to read file content from stdin: {e}"),
            )
        })?;
    if bytes.len() > HM_FILE_WRITE_MAX_BYTES {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|_| {
        (
            "invalid_argument",
            "stdin content for 'hm file write' must be valid UTF-8".to_owned(),
        )
    })
}

/// Enforce single-writer root mutation leases (`lane_key == "*"`), failing closed.
fn check_root_lease(store: &StateStore, path: &str) -> Option<Value> {
    mcp::check_root_mutation_leases_for_candidates(store, &[path], hm_unix_now_ms())
}

fn is_none_backend(ctx: &HmLocalCoreContext) -> bool {
    ctx.backend_selection
        .as_ref()
        .is_some_and(|s| s.backend == RuntimeBackend::None)
}

pub(super) fn derive_none_topology(
    cmd: &str,
    target: Option<&str>,
    operation: &str,
    ctx: &HmLocalCoreContext,
    fmt: OutputFormat,
) -> Result<projects::ProjectTopology, HmResponse> {
    ensure_local_config_loaded(cmd, target, ctx, fmt)?;
    projects::derive_routing_for_backend(RuntimeBackend::None, None, &ctx.workspace_roots).map_err(
        |message| {
            let raw = json!({
                "ok": false,
                "code": "invalid_workspace_roots",
                "operation": operation,
                "runtime": "none",
                "runtime_backend": RuntimeBackend::None.as_str(),
                "delivery_state": "not_delivered",
                "fallback_allowed": false,
                "retryable": false,
                "message": message,
            });
            project_tool_response(cmd, target, sanitize_context_sockets(raw, ctx), fmt)
        },
    )
}

pub(super) fn check_root_lease_for_none_exec(
    store: &StateStore,
    cwd: Option<&str>,
    topology: &projects::ProjectTopology,
) -> Option<Value> {
    let single_root = (topology.projects.len() == 1)
        .then(|| topology.projects.keys().next())
        .flatten()
        .map(|p| p.to_string_lossy().into_owned());
    let candidates: Vec<&str> = cwd.or(single_root.as_deref()).into_iter().collect();
    mcp::check_root_mutation_leases_for_candidates(store, &candidates, hm_unix_now_ms())
}

/// Acquire a fresh topology snapshot for the selected backend (no Core<->TUI fallback).
fn acquire_fs_snapshot(
    cmd: &str,
    path: &str,
    ctx: &HmLocalCoreContext,
    store: &StateStore,
    fmt: OutputFormat,
) -> Result<(Value, &'static str), HmResponse> {
    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|s| s.backend == RuntimeBackend::None)
    {
        return Err(project_tool_response(
            cmd,
            Some(path),
            runtime_adapter::terminal_runtime_not_configured_error(cmd),
            fmt,
        ));
    }
    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|s| s.backend == RuntimeBackend::Tui)
    {
        return match &ctx.tui_config {
            TuiEndpointConfig::Configured(sock) => snapshot::fetch(&herdr::HerdrClient::new(sock))
                .map(|f| (f.value, "tui"))
                .map_err(|e| {
                    let raw = err_raw(
                        "herdr_tui_unreachable",
                        "tui",
                        format!("cannot fetch Herdr TUI topology snapshot: {e}"),
                    );
                    project_tool_response(cmd, Some(path), sanitize_context_sockets(raw, ctx), fmt)
                }),
            TuiEndpointConfig::Disabled | TuiEndpointConfig::Unconfigured(_) => Err(err_resp(
                cmd,
                Some(path),
                "herdr_tui_socket_unconfigured",
                "tui",
                "Herdr TUI socket is not configured for local file admission (no Core fallback)",
                fmt,
            )),
        };
    }
    let sock = core_socket_from_context(cmd, Some(path), ctx, fmt)?;
    core_topology::fs_snapshot_with_store(&HerdrCoreClient::new(sock), store)
        .map(|snap| (snap, "herdr-core"))
        .map_err(|e| project_tool_response(cmd, Some(path), sanitize_context_sockets(e, ctx), fmt))
}

#[allow(clippy::too_many_arguments)]
fn run_durable_fs_mutation(
    cmd: &str,
    op: &str,
    tool_name: &str,
    ledger_kind: &str,
    path: &str,
    tool_args: Value,
    idem_key: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let rt = backend_label(ctx);
    if let Err(resp) = check_readonly_for_hm(cmd, Some(path), tool_name, rt, fmt) {
        return resp;
    }
    if let Some(key) = idem_key
        && let Err(err) = request_ledger::validate_client_request_id(&Value::String(key.to_owned()))
    {
        return project_tool_response(cmd, Some(path), err, fmt);
    }
    let mut store = match ctx.open_state_store() {
        Ok(s) => s,
        Err(e) => return state_store_unavailable_response(cmd, Some(path), rt, &e, fmt),
    };

    let reservation = if let Some(key) = idem_key {
        let req_id = durable_request_ledger::preferred_client_request_id(None);
        let ids = durable_request_ledger::client_request_ids(
            ledger_kind,
            HM_LOCAL_LEDGER_SCOPE,
            tool_name,
            &tool_args,
            key,
            &req_id,
            false,
        );
        match durable_request_ledger::durable_begin_or_replay(
            &mut store,
            &ids,
            key,
            HM_LOCAL_LEDGER_SCOPE,
            tool_name,
            &tool_args,
            false,
            hm_unix_now_ms(),
        ) {
            outcome @ (durable_request_ledger::ClientRequestOutcome::Replay(_)
            | durable_request_ledger::ClientRequestOutcome::Respond(_)) => {
                let is_replay = matches!(
                    outcome,
                    durable_request_ledger::ClientRequestOutcome::Replay(_)
                );
                let (durable_request_ledger::ClientRequestOutcome::Replay(mut body)
                | durable_request_ledger::ClientRequestOutcome::Respond(mut body)) = outcome
                else {
                    unreachable!()
                };
                stamp_defaults(&mut body, rt);
                if is_replay && body.get("replayed").is_none() {
                    body["replayed"] = json!(true);
                }
                return project_tool_response(
                    cmd,
                    Some(path),
                    sanitize_context_sockets(body, ctx),
                    fmt,
                );
            }
            durable_request_ledger::ClientRequestOutcome::Execute { request_id } => {
                Some((ids, request_id))
            }
        }
    } else {
        None
    };

    let mut raw = if let Some(conflict) = check_root_lease(&store, path) {
        conflict
    } else if is_none_backend(ctx) {
        match derive_none_topology(cmd, Some(path), tool_name, ctx, fmt) {
            Ok(topology) => mcp::route_fs_git_with_topology(op, &topology, &tool_args),
            Err(resp) => {
                if let Some((ids, _)) = &reservation {
                    let code = resp
                        .payload
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("runtime_unavailable");
                    let rel =
                        json!({ "ok": false, "code": code, "delivery_state": "not_delivered" });
                    durable_request_ledger::durable_settle_result(
                        &mut store,
                        ids,
                        &rel,
                        false,
                        hm_unix_now_ms(),
                    );
                }
                return resp;
            }
        }
    } else {
        match acquire_fs_snapshot(cmd, path, ctx, &store, fmt) {
            Ok((snap, backend)) => {
                // Re-check root lease after Core topology IPC (same race fence as mcp.rs).
                if backend == "herdr-core"
                    && let Some(conflict) = check_root_lease(&store, path)
                {
                    conflict
                } else {
                    mcp::route_fs_git(op, &snap, &tool_args)
                }
            }
            Err(resp) => {
                if let Some((ids, _)) = &reservation {
                    let code = resp
                        .payload
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("runtime_unavailable");
                    let rel =
                        json!({ "ok": false, "code": code, "delivery_state": "not_delivered" });
                    durable_request_ledger::durable_settle_result(
                        &mut store,
                        ids,
                        &rel,
                        false,
                        hm_unix_now_ms(),
                    );
                }
                return resp;
            }
        }
    };

    let machine_method = match op {
        "fs_edit" => MACHINE_FILE_EDIT_METHOD,
        _ => MACHINE_FILE_WRITE_METHOD,
    };
    machine_router::attach_native_selection_echo(&mut raw, machine_method);
    stamp_defaults(&mut raw, rt);
    if let Some(obj) = raw.as_object_mut() {
        if obj.get("rollback_failed").and_then(Value::as_bool) == Some(true) {
            obj.insert("delivery_state".to_owned(), json!("unknown"));
            obj.insert("retryable".to_owned(), json!(false));
        } else if obj.get("ok").and_then(Value::as_bool) == Some(true) {
            obj.entry("delivery_state".to_owned())
                .or_insert_with(|| json!("delivered"));
        }
    }
    if let Some((ids, req_id)) = reservation {
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("request_id".to_owned(), json!(req_id));
        }
        let settled = durable_request_ledger::durable_settle_result(
            &mut store,
            &ids,
            &raw,
            false,
            hm_unix_now_ms(),
        );
        if let Some(obj) = raw.as_object_mut() {
            let mode = match settled {
                durable_request_ledger::DurableSettle::Completed => "none",
                durable_request_ledger::DurableSettle::RecordedUnknown
                | durable_request_ledger::DurableSettle::RecordedAccepted => "inspect_before_retry",
                durable_request_ledger::DurableSettle::PersistFailed => {
                    obj.insert("idempotency_persisted".to_owned(), json!(false));
                    "inspect_before_retry"
                }
                durable_request_ledger::DurableSettle::Released => "safe_after_fix",
            };
            obj.insert("safe_retry_mode".to_owned(), json!(mode));
        }
    }
    project_tool_response(cmd, Some(path), sanitize_context_sockets(raw, ctx), fmt)
}

pub(super) fn handle_file(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    match rest.first().map(String::as_str) {
        None => missing_subcommand_response(spec, &["read", "write", "edit"], fmt),
        Some("read") => run_file_read(&rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e),
        Some("write") => {
            run_file_mutation(false, &rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e)
        }
        Some("edit") => {
            run_file_mutation(true, &rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e)
        }
        Some(other) => unknown_command_response(&format!("file {other}"), fmt),
    }
}

fn run_file_read(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const USAGE: &str =
        "Usage: hm file read <path> [--start-line <n>] [--end-line <n>] [--max-bytes <n>]";
    let mut s = FlagScanner::new("file read", rest, on_device, USAGE, fmt);
    let (mut path, mut start_line, mut end_line, mut max_bytes) = (None, None, None, None);
    while let Some(arg) = s.cur() {
        if s.usize_opt("--start-line", &mut start_line, usize::MAX)?
            || s.usize_opt("--end-line", &mut end_line, usize::MAX)?
            || s.usize_opt("--max-bytes", &mut max_bytes, 256 * 1024)?
        {
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm file read'",
                    sanitize_for_message(arg)
                ),
            ));
        }
        if path.is_some() {
            return Err(s.usage_err(
                path.as_deref(),
                format!("unexpected extra argument '{}'", sanitize_for_message(arg)),
            ));
        }
        path = Some(arg.to_owned());
        s.i += 1;
    }
    check_cross_device_file("file read", on_device, path.as_deref(), fmt)?;
    let path = path
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| s.usage_err(None, "'hm file read' requires a <path> argument"))?;
    let mut args = Map::from_iter([("path".to_owned(), json!(path))]);
    if let Some(v) = start_line {
        args.insert("start_line".to_owned(), json!(v));
    }
    if let Some(v) = end_line {
        args.insert("end_line".to_owned(), json!(v));
    }
    if let Some(v) = max_bytes {
        args.insert("max_bytes".to_owned(), json!(v));
    }
    let rt = backend_label(ctx);
    if let Err(mut refusal) = machine_router::admit_machine_call(
        MACHINE_FILE_READ_METHOD,
        &json!({}),
        &Value::Object(args.clone()),
        None,
    ) {
        stamp_defaults(&mut refusal, rt);
        return Err(project_tool_response(
            "file read",
            Some(&path),
            sanitize_context_sockets(refusal, ctx),
            fmt,
        ));
    }
    let (mut raw, backend) = if is_none_backend(ctx) {
        let topology = derive_none_topology("file read", Some(&path), "herdr_fs_read", ctx, fmt)?;
        (
            mcp::route_fs_git_with_topology("fs_read", &topology, &Value::Object(args)),
            "none",
        )
    } else {
        let store = ctx.open_state_store().map_err(|e| {
            state_store_unavailable_response("file read", Some(&path), backend_label(ctx), &e, fmt)
        })?;
        let (snap, backend) = acquire_fs_snapshot("file read", &path, ctx, &store, fmt)?;
        (
            mcp::route_fs_git("fs_read", &snap, &Value::Object(args)),
            backend,
        )
    };
    machine_router::attach_native_selection_echo(&mut raw, MACHINE_FILE_READ_METHOD);
    stamp_defaults(&mut raw, backend);
    Ok(project_tool_response(
        "file read",
        Some(&path),
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn run_file_mutation(
    is_edit: bool,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    let (cmd, usage) = if is_edit {
        (
            "file edit",
            "Usage: hm file edit <path> --old <text> --new <text> [--confirm-dirty] [--confirm-busy] [--idempotency-key <key>]",
        )
    } else {
        (
            "file write",
            "Usage: hm file write <path> [--overwrite] [--confirm-dirty] [--confirm-busy] [--idempotency-key <key>] (reads content from stdin)",
        )
    };
    let mut s = FlagScanner::new(cmd, rest, on_device, usage, fmt);
    let (mut path, mut old_str, mut new_str, mut idem_key) = (None, None, None, None);
    let (mut overwrite, mut confirm_dirty, mut confirm_busy) = (false, false, false);
    while let Some(arg) = s.cur() {
        if (is_edit
            && (s.str_opt(
                &["--old", "--old-string"],
                &mut old_str,
                "'--old' requires the exact text to replace",
            )? || s.str_opt(
                &["--new", "--new-string"],
                &mut new_str,
                "'--new' requires replacement text",
            )?))
            || s.str_opt(
                &["--idempotency-key", "--client-request-id"],
                &mut idem_key,
                "'--idempotency-key' requires a key",
            )?
            || (!is_edit && s.bool_flag("--overwrite", &mut overwrite)?)
            || s.bool_flag("--confirm-dirty", &mut confirm_dirty)?
            || s.bool_flag("--confirm-busy", &mut confirm_busy)?
        {
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm {cmd}'",
                    sanitize_for_message(arg)
                ),
            ));
        } else if path.is_some() {
            let msg = if is_edit {
                format!("unexpected extra argument '{}'", sanitize_for_message(arg))
            } else {
                "unexpected extra positional argument (pass file content via stdin, not argv)"
                    .to_owned()
            };
            return Err(s.usage_err(path.as_deref(), msg));
        } else {
            path = Some(arg.to_owned());
            s.i += 1;
        }
    }
    check_cross_device_file(cmd, on_device, path.as_deref(), fmt)?;
    let path = path
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| s.usage_err(None, format!("'hm {cmd}' requires a <path> argument")))?;

    let rt = backend_label(ctx);
    if is_edit {
        let old = old_str.filter(|t| !t.is_empty()).ok_or_else(|| {
            s.usage_err(
                Some(&path),
                "'hm file edit' requires non-empty '--old <text>'",
            )
        })?;
        let new = new_str
            .ok_or_else(|| s.usage_err(Some(&path), "'hm file edit' requires '--new <text>'"))?;
        let admit_args = json!({
            "path": path, "old_string": old, "new_string": new,
            "confirm_dirty": confirm_dirty,
        });
        if let Err(mut refusal) = machine_router::admit_machine_call(
            MACHINE_FILE_EDIT_METHOD,
            &json!({}),
            &admit_args,
            None,
        ) {
            stamp_defaults(&mut refusal, rt);
            return Err(project_tool_response(
                cmd,
                Some(&path),
                sanitize_context_sockets(refusal, ctx),
                fmt,
            ));
        }
        let tool_args = json!({
            "path": path, "old_string": old, "new_string": new,
            "confirm_dirty": confirm_dirty, "confirm_busy": confirm_busy,
        });
        return Ok(run_durable_fs_mutation(
            cmd,
            "fs_edit",
            "herdr_fs_edit",
            durable_request_ledger::HERDR_FS_EDIT_CLIENT_REQUEST_KIND,
            &path,
            tool_args,
            idem_key.as_deref(),
            fmt,
            ctx,
        ));
    }

    // Check readonly before reading stdin so readonly refusal never blocks on stdin.
    check_readonly_for_hm(cmd, Some(&path), "herdr_fs_write", rt, fmt)?;
    let content = read_write_stdin(ctx)
        .map_err(|(code, msg)| err_resp(cmd, Some(&path), code, rt, msg, fmt))?;
    let admit_args = json!({
        "path": path, "content": content, "overwrite": overwrite,
        "confirm_dirty": confirm_dirty,
    });
    if let Err(mut refusal) =
        machine_router::admit_machine_call(MACHINE_FILE_WRITE_METHOD, &json!({}), &admit_args, None)
    {
        stamp_defaults(&mut refusal, rt);
        return Err(project_tool_response(
            cmd,
            Some(&path),
            sanitize_context_sockets(refusal, ctx),
            fmt,
        ));
    }
    let tool_args = json!({
        "path": path, "content": content, "overwrite": overwrite,
        "confirm_dirty": confirm_dirty, "confirm_busy": confirm_busy,
    });
    Ok(run_durable_fs_mutation(
        cmd,
        "fs_write",
        "herdr_fs_write",
        durable_request_ledger::HERDR_FS_WRITE_CLIENT_REQUEST_KIND,
        &path,
        tool_args,
        idem_key.as_deref(),
        fmt,
        ctx,
    ))
}

pub(super) fn handle_agent(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    match rest.first().map(String::as_str) {
        None => missing_subcommand_response(
            spec,
            &["dispatch", "inbox", "status", "ack", "reclaim"],
            fmt,
        ),
        Some("dispatch") => {
            run_agent_dispatch(&rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e)
        }
        Some("inbox") => run_agent_inbox(&rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e),
        Some("status") => {
            run_agent_task_verb("agent status", true, &rest[1..], on_device, fmt, ctx)
                .unwrap_or_else(|e| e)
        }
        Some("ack") => run_agent_task_verb("agent ack", false, &rest[1..], on_device, fmt, ctx)
            .unwrap_or_else(|e| e),
        Some("reclaim") => {
            run_agent_task_verb("agent reclaim", false, &rest[1..], on_device, fmt, ctx)
                .unwrap_or_else(|e| e)
        }
        Some(other) => unknown_command_response(&format!("agent {other}"), fmt),
    }
}

fn run_agent_inbox(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    if let Some(dev) = on_device {
        let res = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return Err(cross_device_unsupported_response(
            "agent inbox",
            &res,
            None,
            "none",
            None,
            &res.normalized_device,
            fmt,
        ));
    }
    const USAGE: &str = "Usage: hm agent inbox [--workspace-id <id>] [--parent <target>] [--include-acknowledged] [--limit <1..=100>]";
    let mut s = FlagScanner::new("agent inbox", rest, on_device, USAGE, fmt);
    let (mut workspace_id, mut parent_target, mut limit) = (None, None, None);
    let mut include_acknowledged = false;
    while let Some(arg) = s.cur() {
        if s.str_opt(
            &["--workspace-id"],
            &mut workspace_id,
            "'--workspace-id' requires a workspace id",
        )? || s.str_opt(
            &["--parent", "--parent-target"],
            &mut parent_target,
            "'--parent' requires a parent target",
        )? || s.u64_opt("--limit", &mut limit, 100)?
            || s.bool_flag("--include-acknowledged", &mut include_acknowledged)?
        {
            continue;
        }
        return Err(s.usage_err(
            on_device,
            format!(
                "unknown option or unexpected argument '{}' for 'hm agent inbox'",
                sanitize_for_message(arg)
            ),
        ));
    }
    let mut params = Map::new();
    if let Some(ws) = workspace_id {
        params.insert("workspace_id".to_owned(), json!(ws));
    }
    if let Some(parent) = parent_target {
        params.insert("parent_target".to_owned(), json!(parent));
    }
    params.insert(
        "include_acknowledged".to_owned(),
        json!(include_acknowledged),
    );
    params.insert("limit".to_owned(), json!(limit.unwrap_or(20).clamp(1, 100)));
    let override_ep = ctx
        .daily
        .local_mcp_override
        .as_ref()
        .map(|(e, t)| (e.as_str(), t.as_str()));
    let raw = local_agent_cli::call_agent_method_for_hm(
        prompt::AGENT_TASK_INBOX_METHOD,
        "hm-agent-inbox",
        Value::Object(params),
        true,
        override_ep,
    );
    Ok(project_tool_response(
        "agent inbox",
        None,
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn run_agent_task_verb(
    cmd: &'static str,
    read_only: bool,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    if let Some(dev) = on_device {
        let res = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return Err(cross_device_unsupported_response(
            cmd,
            &res,
            None,
            "none",
            None,
            &res.normalized_device,
            fmt,
        ));
    }
    let usage = match cmd {
        "agent status" => "Usage: hm agent status <task_id> | --task-id <task_id>",
        "agent ack" => "Usage: hm agent ack <task_id> | --task-id <task_id>",
        _ => "Usage: hm agent reclaim <task_id> | --task-id <task_id>",
    };
    let mut s = FlagScanner::new(cmd, rest, on_device, usage, fmt);
    let mut task_id = None;
    let mut pos = Vec::new();
    while let Some(arg) = s.cur() {
        if s.str_opt(&["--task-id"], &mut task_id, "'--task-id' requires an id")? {
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm {cmd}'",
                    sanitize_for_message(arg)
                ),
            ));
        }
        pos.push(arg.to_owned());
        s.i += 1;
    }
    let task_id = match (task_id, pos.as_slice()) {
        (Some(id), []) => id,
        (None, [id]) => id.clone(),
        _ => return Err(s.usage_err(on_device, format!("'hm {cmd}' requires <task_id>"))),
    };
    let method = match cmd {
        "agent status" => prompt::AGENT_TASK_STATUS_METHOD,
        "agent ack" => prompt::AGENT_TASK_ACK_METHOD,
        _ => prompt::AGENT_TASK_RECLAIM_METHOD,
    };
    if !read_only {
        check_readonly_for_hm(cmd, Some(&task_id), method, backend_label(ctx), fmt)?;
    }
    let override_ep = ctx
        .daily
        .local_mcp_override
        .as_ref()
        .map(|(e, t)| (e.as_str(), t.as_str()));
    let raw = local_agent_cli::call_agent_method_for_hm(
        method,
        "hm-agent-task",
        json!({ "task_id": task_id }),
        read_only,
        override_ep,
    );
    Ok(project_tool_response(
        cmd,
        Some(&task_id),
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn run_agent_dispatch(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const USAGE: &str = "Usage: hm agent dispatch <tui:<pane>|core:<terminal>> <text> --parent <parent> --idempotency-key <key> [--wait [--timeout-ms <ms>]]";
    let mut s = FlagScanner::new("agent dispatch", rest, on_device, USAGE, fmt);
    let (mut target_flag, mut parent, mut idem_key, mut timeout_ms) = (None, None, None, None);
    let (mut wait, mut pos) = (false, Vec::new());
    while let Some(arg) = s.cur() {
        if arg == "--" {
            pos.extend(rest[s.i + 1..].iter().cloned());
            break;
        }
        if s.str_opt(
            &["--target"],
            &mut target_flag,
            "'--target' requires a target",
        )? || s.str_opt(
            &["--parent", "--parent-target"],
            &mut parent,
            "'--parent' requires a parent target",
        )? || s.str_opt(
            &["--idempotency-key"],
            &mut idem_key,
            "'--idempotency-key' requires a non-empty key",
        )? || s.u64_opt("--timeout-ms", &mut timeout_ms, 60_000)?
            || s.bool_flag("--wait", &mut wait)?
        {
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm agent dispatch'",
                    sanitize_for_message(arg)
                ),
            ));
        } else {
            pos.push(arg.to_owned());
            s.i += 1;
        }
    }

    let (raw_target, text) = match (target_flag, pos.as_slice()) {
        (Some(t), [text]) => (t, text.clone()),
        (None, [t, text]) => (t.clone(), text.clone()),
        _ => return Err(s.usage_err(on_device, "'hm agent dispatch' requires <target> <text>")),
    };
    let parsed = ParsedTarget::parse(&raw_target, on_device).map_err(|e| {
        invalid_target_response("agent dispatch", Some(&e.raw), e.message, e.next_step, fmt)
    })?;
    if let Some(dev) = parsed.device.as_deref() {
        let res = ResolvedDeviceSelector::resolve(
            dev,
            parsed.device_source.unwrap_or(DeviceSelectorSource::FlagOn),
        );
        return Err(cross_device_unsupported_response(
            "agent dispatch",
            &res,
            Some(&parsed.local),
            classify_target_namespace(&parsed.local),
            None,
            &parsed.canonical,
            fmt,
        ));
    }
    if !parsed.local.starts_with("tui:") && !parsed.local.starts_with("core:") {
        return Err(invalid_target_response(
            "agent dispatch",
            Some(&parsed.local),
            "agent dispatch target must explicitly use 'tui:<pane>' or 'core:<terminal>'",
            "Pass 'tui:<pane>' or 'core:<terminal>' to 'hm agent dispatch'.",
            fmt,
        ));
    }
    if text.trim().is_empty() {
        return Err(s.usage_err(
            Some(&parsed.local),
            "agent dispatch <text> must not be empty",
        ));
    }
    let parent = parent.filter(|p| !p.trim().is_empty()).ok_or_else(|| {
        s.usage_err(
            Some(&parsed.local),
            "'--parent <parent>' is required for 'hm agent dispatch'",
        )
    })?;
    let idem_key = idem_key
        .filter(|k| !k.trim().is_empty() && k.chars().count() <= 256)
        .ok_or_else(|| {
            s.usage_err(
                Some(&parsed.local),
                "'--idempotency-key <key>' (1..=256 chars) is required for 'hm agent dispatch'",
            )
        })?;
    if timeout_ms.is_some() && !wait {
        return Err(s.usage_err(
            Some(&parsed.local),
            "'--timeout-ms' requires '--wait' (never invent an implicit wait)",
        ));
    }
    check_readonly_for_hm(
        "agent dispatch",
        Some(&parsed.local),
        prompt::AGENT_TASK_DISPATCH_METHOD,
        backend_label(ctx),
        fmt,
    )?;

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
    {
        return Ok(project_tool_response(
            "agent dispatch",
            Some(&parsed.local),
            runtime_adapter::terminal_runtime_not_configured_error(
                prompt::AGENT_TASK_DISPATCH_METHOD,
            ),
            fmt,
        ));
    }

    // Core local-method refusal MUST happen before any business RPC (H1-design §4/§6).
    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::HerdrCore)
        && let Some((cap, msg)) =
            runtime_adapter::herdr_core_local_method_refusal(prompt::AGENT_TASK_DISPATCH_METHOD)
    {
        let raw =
            runtime_adapter::herdr_core_unsupported(prompt::AGENT_TASK_DISPATCH_METHOD, cap, msg);
        return Ok(project_tool_response(
            "agent dispatch",
            Some(&parsed.local),
            raw,
            fmt,
        ));
    }

    let mut params = json!({
        "target": parsed.local, "text": text,
        "parent_target": parent, "idempotency_key": idem_key,
    });
    let mut clamped_info = None;
    if wait {
        let requested_ms = timeout_ms.unwrap_or(HM_AGENT_WAIT_MAX_TIMEOUT_MS);
        let clamped_ms = requested_ms.min(HM_AGENT_WAIT_MAX_TIMEOUT_MS);
        if requested_ms > HM_AGENT_WAIT_MAX_TIMEOUT_MS {
            clamped_info = Some((requested_ms, clamped_ms));
        }
        params["wait"] = json!({ "until": ["idle", "done", "blocked"], "timeout_ms": clamped_ms });
    }
    let override_ep = ctx
        .daily
        .local_mcp_override
        .as_ref()
        .map(|(e, t)| (e.as_str(), t.as_str()));
    let mut raw = local_agent_cli::dispatch_agent_task_for_hm(params, override_ep);
    if let Some((requested_ms, effective_ms)) = clamped_info
        && let Some(obj) = raw.as_object_mut()
    {
        obj.insert("wait_timeout_clamped".to_owned(), json!(true));
        obj.insert("requested_timeout_ms".to_owned(), json!(requested_ms));
        obj.insert("effective_timeout_ms".to_owned(), json!(effective_ms));
    }
    Ok(project_tool_response(
        "agent dispatch",
        Some(&parsed.local),
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

pub(super) fn handle_device(
    spec: &'static CommandSpec,
    rest: &[String],
    _on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    match rest.first().map(String::as_str) {
        None => missing_subcommand_response(spec, &["ls"], fmt),
        Some("ls") => run_device_ls(&rest[1..], fmt, ctx).unwrap_or_else(|e| e),
        Some(other) => unknown_command_response(&format!("device {other}"), fmt),
    }
}

fn run_device_ls(
    rest: &[String],
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    ensure_no_extra_args("device ls", rest, "Usage: hm device ls [--json]", fmt)?;
    let (inventory, source_id) = if let Some(cfg) = ctx.cross_device_config.as_ref() {
        let inv = if let Some((port, token)) = ctx.daemon_pool_endpoint() {
            match crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
                port,
                token,
                &ctx.local_instance,
                &cfg.source_device_id,
                true,
            ) {
                Ok(resp) => {
                    ctx.daemon_pool_ready.set(Some(true));
                    resp.inventory
                }
                Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                    mcp_stdio_shim::fetch_cross_device_inventory(cfg).map_err(|e| {
                        project_tool_response(
                            "device ls",
                            None,
                            json!({
                                "ok": false, "code": e.code, "runtime": "hm",
                                "delivery_state": e.delivery_state, "retryable": e.retryable,
                                "fallback_allowed": false,
                                "message": format!("cannot list enrolled herdr-mcp devices: {}", e.message),
                            }),
                            fmt,
                        )
                    })?
                }
                Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(e)) => {
                    return Err(project_tool_response(
                        "device ls",
                        None,
                        json!({
                            "ok": false, "code": e.code, "runtime": "hm",
                            "delivery_state": e.delivery_state, "retryable": e.retryable,
                            "fallback_allowed": false,
                            "message": format!("cannot list enrolled herdr-mcp devices: {}", e.message),
                        }),
                        fmt,
                    ));
                }
            }
        } else {
            mcp_stdio_shim::fetch_cross_device_inventory(cfg).map_err(|e| {
                project_tool_response(
                    "device ls",
                    None,
                    json!({
                        "ok": false, "code": e.code, "runtime": "hm",
                        "delivery_state": e.delivery_state, "retryable": e.retryable,
                        "fallback_allowed": false,
                        "message": format!("cannot list enrolled herdr-mcp devices: {}", e.message),
                    }),
                    fmt,
                )
            })?
        };
        (inv, Some(cfg.source_device_id.clone()))
    } else if !ctx.daily.test_isolated {
        let paths = RuntimePaths::discover()
            .map_err(|e| err_resp("device ls", None, "config_unavailable", "hm", e, fmt))?;
        let inv = worker::extension_fleet_snapshot(&paths).map_err(|e| {
            err_resp(
                "device ls",
                None,
                "edge_credential_unsupported",
                "hm",
                format!("enrolled herdr-mcp device inventory unavailable: {e}"),
                fmt,
            )
        })?;
        let cur = inv
            .pointer("/local/device_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        (inv, cur)
    } else {
        return Err(err_resp(
            "device ls",
            None,
            "edge_credential_unsupported",
            "hm",
            "enrolled herdr-mcp Edge identity/credential is unavailable for 'hm device ls'",
            fmt,
        ));
    };

    if inventory.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = inventory
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("device_inventory_unavailable");
        let msg = inventory
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("device inventory returned ok=false");
        return Err(err_resp("device ls", None, code, "hm", msg, fmt));
    }

    // Project strictly non-secret allowlisted fields only (H1-design §4).
    let items: Vec<Value> = inventory
        .get("devices")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(ResolvedInventoryDevice::from_json)
                .map(|d| {
                    let is_current = source_id.as_deref().is_some_and(|src| src == d.device_id);
                    json!({
                        "device_id": d.device_id, "name": d.name, "is_current_device": is_current,
                        "authorization": d.authorization, "scheduling": d.scheduling,
                        "connection": d.connection, "health": d.health,
                        "runtime_version": d.runtime_version, "runtime_generation": d.runtime_generation,
                        "last_seen_at_ms": d.last_seen_at_ms,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(project_tool_response(
        "device ls",
        None,
        json!({ "ok": true, "runtime": "hm", "count": items.len(), "current_device_id": source_id, "devices": items }),
        fmt,
    ))
}

pub(super) fn handle_permissions(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    match rest.first().map(String::as_str) {
        None => missing_subcommand_response(spec, &["status", "verify"], fmt),
        Some("verify") => handle_permissions_sub(true, &rest[1..], fmt, ctx),
        Some("status") => handle_permissions_sub(false, &rest[1..], fmt, ctx),
        Some("grant") => {
            let mut raw = err_raw(
                "unsupported",
                "hm",
                "'permissions grant' is intentionally kept on 'herdr-mcp' and not exposed on 'hm'",
            );
            raw["next_step"] = json!("Run 'herdr-mcp permissions grant' instead.");
            project_tool_response("permissions grant", on_device, raw, fmt)
        }
        Some("setup") => {
            let mut raw = err_raw(
                "unsupported",
                "hm",
                "'permissions setup' is intentionally kept on 'herdr-mcp' and not exposed on 'hm'",
            );
            raw["next_step"] = json!(
                "Run 'herdr-mcp permissions grant' (or 'herdr-mcp permissions setup --upgrade-broker' for broker upgrades) instead."
            );
            project_tool_response("permissions setup", on_device, raw, fmt)
        }
        Some(other) => unknown_command_response(&format!("permissions {other}"), fmt),
    }
}

fn handle_permissions_sub(
    verify: bool,
    rest: &[String],
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let (cmd, usage) = if verify {
        (
            "permissions verify",
            "Usage: hm permissions verify [--json]",
        )
    } else {
        (
            "permissions status",
            "Usage: hm permissions status [--json]",
        )
    };
    if let Err(resp) = ensure_no_extra_args(cmd, rest, usage, fmt) {
        return resp;
    }
    let report = match ctx.daily.permissions_override.as_ref() {
        Some(injected) => injected.clone(),
        None if verify => macos_permissions::verify_status_for_hm(),
        None => macos_permissions::collect_status(),
    };
    let core_path = json!({
        "protected_roots": "refused_unverified",
        "protected_roots_allowed": false,
        "note": "broker file access does not authorize protected-root exec under herdr-core",
    });
    let (mut raw, state_str, verified, broker) = match report {
        Ok(r) => {
            let state_str = r.state.as_str();
            let verified = macos_permissions::report_doctor_pass(&r);
            let payload = if verify && !verified {
                let (code, msg) = match r.state {
                    #[cfg(any(target_os = "macos", test))]
                    PermissionState::Denied => (
                        "tcc_denied",
                        "macOS TCC permission check was denied; protected folders are not ready",
                    ),
                    #[cfg(any(target_os = "macos", test))]
                    PermissionState::NeedsSetup => (
                        "macos_tcc_authorization_required",
                        "macOS TCC authorization setup is required before protected folders are ready",
                    ),
                    #[cfg(any(target_os = "macos", test))]
                    PermissionState::Timeout => (
                        "tcc_unverified",
                        "macOS TCC permission probe timed out; unknown permission state is not ready",
                    ),
                    #[cfg(any(target_os = "macos", test))]
                    PermissionState::Unknown => (
                        "tcc_unverified",
                        "macOS TCC permission state is unknown; unknown permission state is never ready",
                    ),
                    _ => (
                        "tcc_unverified",
                        "permission verification did not confirm granted access",
                    ),
                };
                let mut e = err_raw(code, "hm", msg);
                e["next_step"] = json!(
                    "Run 'herdr-mcp permissions grant' to grant Full Disk Access, then re-run 'hm permissions verify'."
                );
                e
            } else {
                json!({ "ok": true, "runtime": "hm" })
            };
            let broker = json!({
                "status": state_str,
                "verified": verified,
                "broker_installed": r.broker_installed,
                "broker_update_available": r.broker_update_available,
                "probe": r.probe,
                "hint": r.hint,
            });
            (payload, state_str, verified, broker)
        }
        Err(error) => {
            let mut e = err_raw(
                "tcc_unverified",
                "hm",
                format!("cannot verify permissions (unknown state is not ready): {error}"),
            );
            e["next_step"] = json!(
                "Run 'herdr-mcp permissions status' or 'herdr-mcp permissions grant' to inspect/grant TCC access."
            );
            (
                e,
                "unknown",
                false,
                json!({ "status": "unknown", "verified": false, "probe": "error" }),
            )
        }
    };
    raw["tcc_status"] = json!(state_str);
    raw["tcc_verified"] = json!(verified);
    raw["verified"] = json!(verified);
    raw["ready"] = json!(verified);
    raw["broker_file_access"] = broker;
    raw["core_command_path"] = core_path;
    project_tool_response(cmd, None, raw, fmt)
}

pub(super) fn handle_doctor(
    rest: &[String],
    _on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_doctor(rest, fmt, ctx).unwrap_or_else(|e| e)
}

fn run_doctor(
    rest: &[String],
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    ensure_no_extra_args("doctor", rest, "Usage: hm doctor [--json]", fmt)?;
    ensure_local_config_loaded("doctor", None, ctx, fmt)?;
    let mut raw = if !ctx.daily.test_isolated {
        let paths = RuntimePaths::discover()
            .map_err(|e| err_resp("doctor", None, "config_unavailable", "hm", e, fmt))?;
        let (cfg, _) = Config::read_only_for_instance(&paths.config_file, &paths.instance)
            .map_err(|e| err_resp("doctor", None, "config_unavailable", "hm", e, fmt))?;
        status::collect_hm_doctor_snapshot(&paths, &cfg)
    } else {
        let mut cfg = Config::default();
        if let Some(sel) = ctx.backend_selection.as_ref() {
            cfg.runtime_backend = sel.backend;
            cfg.runtime_herdr_core_socket = sel
                .herdr_core_socket
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
        }
        status::build_hm_doctor_snapshot(status::HmDoctorInputs {
            config: &cfg,
            admission: ctx.daily.doctor_admission_override.as_ref(),
            permissions: ctx
                .daily
                .permissions_override
                .as_ref()
                .map(|r| r.as_ref().map_err(String::as_str)),
            documents_ok: true,
            runtime_healthy: None,
            tui_layers_healthy: true,
            link_health: "unknown",
            active_generation: None,
            runtime_tcc_auth: None,
            mutation_leases: None,
        })
    };
    let rt = raw
        .pointer("/runtime_backend/selected")
        .and_then(Value::as_str)
        .unwrap_or("hm")
        .to_owned();
    let ready = raw.get("ready").and_then(Value::as_bool).unwrap_or(false);
    let service_health_fail = raw.get("service_health").and_then(Value::as_str) == Some("fail");
    let tcc_status = raw
        .get("tcc_status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let reasons: Vec<String> = raw
        .get("readiness_reasons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    raw["ok"] = json!(ready);
    raw["runtime"] = json!(rt);
    raw["delivery_state"] = json!("not_delivered");
    raw["retryable"] = json!(false);
    raw["fallback_allowed"] = json!(false);
    if !ready {
        let has_reason = |needle: &str| reasons.iter().any(|r| r == needle);
        let (code, message, next) = if rt == "invalid" {
            (
                "invalid_runtime_backend",
                "configured runtime.backend is invalid".to_owned(),
                "herdr-mcp doctor".to_owned(),
            )
        } else if has_reason("runtime_unhealthy") {
            (
                "runtime_unavailable",
                "local herdr-mcp runtime endpoint is unhealthy".to_owned(),
                "herdr-mcp service start".to_owned(),
            )
        } else if has_reason("core_identity_drift") {
            (
                "runtime_backend_drift",
                "running service admitted a different backend/socket than current config"
                    .to_owned(),
                "herdr-mcp service restart".to_owned(),
            )
        } else if has_reason("core_session_unreachable") {
            (
                "herdr_core_unreachable",
                "configured herdr-core session is unreachable".to_owned(),
                "Start a local herdr-core session (hc), then re-run 'hm doctor'.".to_owned(),
            )
        } else if has_reason("tui_transport_unreachable") {
            (
                "herdr_tui_unreachable",
                "configured Herdr TUI transport is unreachable".to_owned(),
                "Start Herdr TUI, then re-run 'hm doctor'.".to_owned(),
            )
        } else if has_reason("tcc_unverified") {
            let tcc_code = match tcc_status.as_str() {
                "denied" => "tcc_denied",
                "needs_setup" | "required" | "pending_verification" | "authorization_lost" => {
                    "macos_tcc_authorization_required"
                }
                _ => "tcc_unverified",
            };
            (
                tcc_code,
                format!("macOS TCC authorization is not verified (tcc_status={tcc_status})"),
                "herdr-mcp permissions grant".to_owned(),
            )
        } else if has_reason("link_health_not_ready") || service_health_fail {
            (
                "service_unavailable",
                format!(
                    "workstation readiness check failed ({})",
                    if reasons.is_empty() {
                        "service_health_fail".to_owned()
                    } else {
                        reasons.join(", ")
                    }
                ),
                "herdr-mcp link status".to_owned(),
            )
        } else {
            (
                "service_unavailable",
                "workstation readiness check failed".to_owned(),
                "herdr-mcp doctor".to_owned(),
            )
        };
        raw["code"] = json!(code);
        raw["message"] = json!(message);
        raw["next_step"] = json!(next);
    }
    Ok(project_tool_response(
        "doctor",
        None,
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

struct StatusOverlay {
    from_live: bool,
    tcc_status: String,
    tcc_verified: bool,
    link_health: String,
    active_generation: Value,
    backend_status_line: Value,
    core_identity_drift: Value,
    drifted: bool,
}

fn local_status_overlay(ctx: &HmLocalCoreContext) -> StatusOverlay {
    if !ctx.daily.test_isolated
        && let Ok(paths) = RuntimePaths::discover()
        && let Ok((cfg, _)) = Config::read_only_for_instance(&paths.config_file, &paths.instance)
    {
        let doc = status::collect_hm_doctor_snapshot(&paths, &cfg);
        return StatusOverlay {
            from_live: true,
            tcc_status: doc["tcc_status"].as_str().unwrap_or("unknown").to_owned(),
            tcc_verified: doc["tcc_verified"].as_bool().unwrap_or(false),
            link_health: doc["link_health"].as_str().unwrap_or("unknown").to_owned(),
            active_generation: doc
                .pointer("/active_runtime/generation")
                .cloned()
                .unwrap_or(Value::Null),
            backend_status_line: doc
                .get("backend_status_line")
                .cloned()
                .unwrap_or(Value::Null),
            core_identity_drift: doc
                .get("core_identity_drift")
                .cloned()
                .unwrap_or(Value::Null),
            drifted: doc
                .pointer("/core_identity_drift/drifted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
    }
    let (tcc_status, tcc_verified) = match ctx.daily.permissions_override.as_ref() {
        Some(Ok(p)) => (
            p.state.as_str().to_owned(),
            macos_permissions::report_doctor_pass(p),
        ),
        _ => ("unknown".to_owned(), false),
    };
    StatusOverlay {
        from_live: false,
        tcc_status,
        tcc_verified,
        link_health: "unknown".to_owned(),
        active_generation: Value::Null,
        backend_status_line: Value::Null,
        core_identity_drift: Value::Null,
        drifted: false,
    }
}

pub(super) fn enrich_local_core_status_fields(raw: &mut Value, ctx: &HmLocalCoreContext) {
    if !raw.is_object() {
        return;
    }
    let ov = local_status_overlay(ctx);
    raw["runtime_version"] = json!(crate::runtime_meta::runtime_version());
    raw["runtime_channel"] = json!(crate::runtime_meta::runtime_channel());
    raw["tcc_status"] = json!(ov.tcc_status);
    raw["tcc_verified"] = json!(ov.tcc_verified);
    raw["pending_authorizations"] = json!(!ov.tcc_verified);
    if ov.from_live {
        raw["active_runtime_generation"] = ov.active_generation;
        raw["backend_status_line"] = ov.backend_status_line;
        raw["link_health"] = json!(ov.link_health);
        raw["core_identity_drift"] = ov.core_identity_drift;
        raw["ready"] = json!(ov.tcc_verified && !ov.drifted && ov.link_health == "healthy");
    } else {
        raw["ready"] = json!(false);
    }
}

pub(super) fn handle_local_none_status(fmt: OutputFormat, ctx: &HmLocalCoreContext) -> HmResponse {
    if let Err(resp) = ensure_local_config_loaded("status", None, ctx, fmt) {
        return resp;
    }
    let ov = local_status_overlay(ctx);
    let raw = json!({
        "ok": true,
        "runtime": "none",
        "terminal": "not_configured",
        "fallback_allowed": false,
        "runtime_version": crate::runtime_meta::runtime_version(),
        "runtime_channel": crate::runtime_meta::runtime_channel(),
        "active_runtime_generation": ov.active_generation,
        "backend_status_line": ov.backend_status_line,
        "tcc_status": ov.tcc_status,
        "tcc_verified": ov.tcc_verified,
        "pending_authorizations": !ov.tcc_verified,
        "link_health": ov.link_health,
        "ready": ov.from_live && ov.tcc_verified && !ov.drifted && ov.link_health == "healthy",
    });
    project_tool_response("status", None, sanitize_context_sockets(raw, ctx), fmt)
}

pub(super) fn handle_local_tui_status(fmt: OutputFormat, ctx: &HmLocalCoreContext) -> HmResponse {
    if let Err(resp) = ensure_local_config_loaded("status", Some(TUI_BUILTIN_ALIAS), ctx, fmt) {
        return resp;
    }
    let (reachable, version) = match &ctx.tui_config {
        TuiEndpointConfig::Configured(sock) => herdr::HerdrClient::new(sock)
            .ping()
            .map(|p| {
                (
                    true,
                    p.get("version").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .unwrap_or((false, None)),
        _ => (false, None),
    };
    let ov = local_status_overlay(ctx);
    let raw = json!({
        "ok": true, "runtime": "tui", "fallback_allowed": false,
        "runtime_version": crate::runtime_meta::runtime_version(),
        "runtime_channel": crate::runtime_meta::runtime_channel(),
        "active_runtime_generation": ov.active_generation,
        "backend_status_line": ov.backend_status_line,
        "tui_status": if reachable { "reachable" } else { "unreachable" },
        "tui_version": version,
        "tcc_status": ov.tcc_status, "tcc_verified": ov.tcc_verified,
        "pending_authorizations": !ov.tcc_verified,
        "link_health": ov.link_health,
        "ready": reachable && ov.tcc_verified && ov.link_health == "healthy",
    });
    project_tool_response(
        "status",
        Some(TUI_BUILTIN_ALIAS),
        sanitize_context_sockets(raw, ctx),
        fmt,
    )
}

fn ptr_str<'a>(v: &'a Value, ptr: &str, default: &'a str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or(default)
}

fn ptr_bool(v: &Value, ptr: &str) -> bool {
    v.pointer(ptr).and_then(Value::as_bool).unwrap_or(false)
}

pub(super) fn render_text(cmd: &str, payload: &Value) -> Option<String> {
    Some(match cmd {
        "file read" => {
            let mut out = ptr_str(payload, "/data/content", "").to_owned();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if ptr_bool(payload, "/data/truncated") {
                let next = payload
                    .pointer("/data/next_start_line")
                    .and_then(Value::as_u64)
                    .map(|n| format!(" next_start_line={n}"))
                    .unwrap_or_default();
                out.push_str(&format!("[truncated{next}]\n"));
            }
            out
        }
        "file write" => render_file_mutation_text("write", "bytes", payload),
        "file edit" => render_file_mutation_text("edit", "replaced", payload),
        "agent dispatch" => {
            let clamped = if ptr_bool(payload, "/data/wait_timeout_clamped") {
                format!(
                    " (timeout clamped to {}ms)",
                    payload
                        .pointer("/data/effective_timeout_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(HM_AGENT_WAIT_MAX_TIMEOUT_MS)
                )
            } else {
                String::new()
            };
            format!(
                "agent dispatch: target={} task_id={} status={} replayed={}{clamped}\n",
                payload.get("target").and_then(Value::as_str).unwrap_or("-"),
                payload
                    .pointer("/data/task_id")
                    .or_else(|| payload.pointer("/data/task/task_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("-"),
                payload
                    .pointer("/data/status")
                    .or_else(|| payload.pointer("/data/task/status"))
                    .and_then(Value::as_str)
                    .unwrap_or("dispatched"),
                ptr_bool(payload, "/data/replayed"),
            )
        }
        "agent inbox" => {
            let tasks = payload
                .pointer("/data/tasks")
                .or_else(|| payload.pointer("/data/items"))
                .and_then(Value::as_array);
            let Some(tasks) = tasks.filter(|items| !items.is_empty()) else {
                return Some("agent inbox: 0 tasks\n".to_owned());
            };
            let mut out = format!("agent inbox: {} task(s)\n", tasks.len());
            for task in tasks {
                let id = task.get("task_id").and_then(Value::as_str).unwrap_or("-");
                let status = task.get("status").and_then(Value::as_str).unwrap_or("-");
                let target = task.get("target").and_then(Value::as_str).unwrap_or("-");
                out.push_str(&format!("  {id}  {status}  {target}\n"));
            }
            out
        }
        "agent status" | "agent ack" | "agent reclaim" => {
            let task_id = payload
                .pointer("/data/task_id")
                .or_else(|| payload.pointer("/data/task/task_id"))
                .or_else(|| payload.get("target"))
                .and_then(Value::as_str)
                .unwrap_or("-");
            let status = payload
                .pointer("/data/status")
                .or_else(|| payload.pointer("/data/task/status"))
                .and_then(Value::as_str)
                .unwrap_or("ok");
            format!("{cmd}: task_id={task_id} status={status}\n")
        }
        "doctor" => {
            let ready = ptr_bool(payload, "/data/ready");
            let backend = ptr_str(payload, "/data/runtime_backend/selected", "unknown");
            let session = ptr_str(payload, "/data/core_command_path/session_status", "unknown");
            let drift = ptr_str(payload, "/data/core_identity_drift/state", "not_observed");
            let tcc = ptr_str(payload, "/data/tcc_status", "unknown");
            let protected = ptr_str(
                payload,
                "/data/core_command_path/protected_roots",
                "refused_unverified",
            );
            let link = ptr_str(payload, "/data/link_health", "unknown");
            let reasons: Vec<&str> = payload
                .pointer("/data/readiness_reasons")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let ready_line = if ready {
                "Ready:   yes".to_owned()
            } else if reasons.is_empty() {
                "Ready:   no".to_owned()
            } else {
                format!("Ready:   no ({})", reasons.join(", "))
            };
            let backend_line = match backend {
                "herdr-core" => format!("Backend: herdr-core (session={session}, drift={drift})"),
                "tui" => format!(
                    "Backend: tui (terminal={}, drift={drift})",
                    ptr_str(payload, "/data/terminal", "unknown")
                ),
                "none" => "Backend: none (terminal=not_configured)".to_owned(),
                other => format!("Backend: {other} (drift={drift})"),
            };
            let mut out = format!(
                "{ready_line}\n{backend_line}\nTCC:     {tcc} (protected_roots={protected})\nLink:    {link}\n"
            );
            if !ready && let Some(next) = payload.get("next_step").and_then(Value::as_str) {
                out.push_str(&format!("Next:    {next}\n"));
            }
            out
        }
        "device ls" => {
            let Some(devs) = payload
                .pointer("/data/devices")
                .and_then(Value::as_array)
                .filter(|d| !d.is_empty())
            else {
                return Some("0 enrolled devices\n".to_owned());
            };
            devs.iter()
                .map(|d| {
                    let cur = if d.get("is_current_device").and_then(Value::as_bool) == Some(true) {
                        " (current)"
                    } else {
                        ""
                    };
                    format!(
                        "{}  {}{cur}  [{}/{}]\n",
                        d.get("device_id").and_then(Value::as_str).unwrap_or("-"),
                        d.get("name").and_then(Value::as_str).unwrap_or("-"),
                        d.get("connection")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                        d.get("authorization")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                    )
                })
                .collect()
        }
        "permissions verify" | "permissions status" => format!(
            "tcc_status: {}\nverified: {}\nready: {}\ncore_command_path: {}\n",
            ptr_str(payload, "/data/tcc_status", "unknown"),
            ptr_bool(payload, "/data/verified"),
            ptr_bool(payload, "/data/ready"),
            ptr_str(
                payload,
                "/data/core_command_path/protected_roots",
                "refused_unverified"
            ),
        ),
        "wait" => {
            let outcome = ptr_str(payload, "/data/wait/outcome", "checkpoint");
            let reason = ptr_str(payload, "/data/wait/reason", "timeout");
            let polls = payload
                .pointer("/data/wait/polls")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let elapsed_ms = payload
                .pointer("/data/wait/elapsed_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let target = payload.get("target").and_then(Value::as_str).unwrap_or("-");
            format!(
                "wait: target={target} outcome={outcome} reason={reason} polls={polls} elapsed_ms={elapsed_ms}\n"
            )
        }
        "events" => {
            let next_cursor = payload
                .pointer("/data/next_cursor")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let count = payload
                .pointer("/data/event_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let truncated = ptr_bool(payload, "/data/truncated");
            let reset = ptr_bool(payload, "/data/cursor_reset");
            let mut out = format!(
                "events: count={count} next_cursor={next_cursor} truncated={truncated} cursor_reset={reset}\n"
            );
            if let Some(items) = payload.pointer("/data/events").and_then(Value::as_array) {
                for ev in items {
                    let cur = ev.get("cursor").and_then(Value::as_u64).unwrap_or(0);
                    let kind = ev
                        .get("type")
                        .or_else(|| ev.get("kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("event");
                    let ws = ev
                        .get("workspace_id")
                        .and_then(Value::as_str)
                        .unwrap_or("-");
                    out.push_str(&format!("  [{cur}] {kind} workspace={ws}\n"));
                }
            }
            out
        }
        "put" => format!(
            "put: target={} path={} bytes={}\n",
            payload.get("target").and_then(Value::as_str).unwrap_or("-"),
            ptr_str(payload, "/data/path", "-"),
            payload
                .pointer("/data/bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        "rm" => {
            let mut out = render_write_status_header(payload);
            let removed = ptr_bool(payload, "/data/removed");
            let acked = ptr_bool(payload, "/data/remove_acknowledged");
            let ver_state = ptr_str(payload, "/data/verification/state", "-");
            let receipt = ptr_str(payload, "/data/creation_receipt_op_id", "-");
            out.push_str(&format!(
                "removed: {removed}\nremove_acknowledged: {acked}\nverification: {ver_state}\ncreation_receipt_op_id: {receipt}\n"
            ));
            out
        }
        "label" => {
            let mut out = render_write_status_header(payload);
            let label = payload
                .pointer("/data/label")
                .and_then(Value::as_str)
                .unwrap_or("<cleared>");
            let receipt = ptr_str(payload, "/data/creation_receipt_op_id", "-");
            out.push_str(&format!(
                "label: {label}\ncreation_receipt_op_id: {receipt}\n"
            ));
            out
        }
        "interrupt" => {
            let mut out = render_write_status_header(payload);
            let keys_sent = payload
                .pointer("/data/keys_sent")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let receipt = ptr_str(payload, "/data/creation_receipt_op_id", "-");
            out.push_str(&format!(
                "keys_sent: {keys_sent}\ncreation_receipt_op_id: {receipt}\n"
            ));
            out
        }
        "kill" => {
            let mut out = render_write_status_header(payload);
            let killed = ptr_bool(payload, "/data/killed");
            let reclaimed = ptr_bool(payload, "/data/receipt_reclaimed");
            let receipt = ptr_str(payload, "/data/creation_receipt_op_id", "-");
            out.push_str(&format!(
                "killed: {killed}\nreceipt_reclaimed: {reclaimed}\ncreation_receipt_op_id: {receipt}\n"
            ));
            out
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// H1-7: wait / events / put / kill (receipt-owned only)
// ---------------------------------------------------------------------------

/// `hm wait <terminal> --for <text> [--timeout-ms <ms>]`
/// Reuses existing read-only terminal routes (local `terminal_readonly_read_for_cli`;
/// cross-device read-classified `herdr_mcp.terminal.read`), clamps to 20s, and
/// returns a checkpoint (`ok: true`, exit 0) on timeout.
pub(super) fn handle_wait(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_wait(rest, on_device, fmt, ctx).unwrap_or_else(|e| e)
}

fn run_wait(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const USAGE: &str = "Usage: hm wait <target> --for <text> [--timeout-ms <ms>] [--history]";
    let mut s = FlagScanner::new("wait", rest, on_device, USAGE, fmt);
    let (mut pattern, mut timeout_ms, mut endpoint_flag, mut expected_gen) =
        (None, None, None, None);
    let (mut history, mut pos) = (false, Vec::new());
    while let Some(arg) = s.cur() {
        if arg == "--" {
            pos.extend(rest[s.i + 1..].iter().cloned());
            break;
        }
        if s.str_opt(
            &["--for", "--output"],
            &mut pattern,
            "'--for' requires expected output text",
        )? || s.u64_opt("--timeout-ms", &mut timeout_ms, u64::MAX)?
            || s.bool_flag("--history", &mut history)?
        {
            continue;
        }
        if let Some(val) = s.value(
            &["--endpoint"],
            endpoint_flag.is_some(),
            "'--endpoint' requires an endpoint alias",
        )? {
            endpoint_flag = Some(parse_endpoint_flag("wait", val, fmt)?);
            continue;
        }
        if let Some(val) = s.value(
            &["--expected-generation"],
            expected_gen.is_some(),
            "'--expected-generation' requires a value",
        )? {
            expected_gen = Some(parse_expected_generation_flag("wait", val, fmt)?);
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm wait'",
                    sanitize_for_message(arg)
                ),
            ));
        }
        pos.push(arg.to_owned());
        s.i += 1;
    }

    let raw_target = match pos.as_slice() {
        [t] => t.as_str(),
        [] => return Err(s.usage_err(on_device, "'hm wait' requires a terminal target")),
        _ => return Err(s.usage_err(on_device, "too many positional arguments for 'hm wait'")),
    };
    let pattern = pattern
        .filter(|p| !p.is_empty() && p.len() <= HM_SEARCH_MAX_QUERY_BYTES && !p.contains('\0'))
        .ok_or_else(|| {
            s.usage_err(
                Some(raw_target),
                "'hm wait' requires non-empty '--for <text>' (1..=512 bytes, no NUL)",
            )
        })?;

    let requested_timeout_ms = timeout_ms.unwrap_or(TAILNET_WAIT_CLAMP_MS);
    let effective_timeout_ms = requested_timeout_ms.min(TAILNET_WAIT_CLAMP_MS);
    let clamped = requested_timeout_ms > TAILNET_WAIT_CLAMP_MS;
    let source = if history {
        ReadSource::History
    } else {
        ReadSource::Visible
    };

    let dispatch = parse_single_target_maybe_remote(
        "wait",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        fmt,
    )?;

    let mut params = Map::new();
    if let Some(expected) = expected_gen.as_deref() {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    params.insert("source".to_owned(), json!(source.as_str()));
    params.insert(
        "lines".to_owned(),
        json!(HC_TERMINAL_READ_DEFAULT_LINES as usize),
    );
    params.insert(
        "max_bytes".to_owned(),
        json!(HC_TERMINAL_READ_DEFAULT_MAX_BYTES),
    );

    enum WaitReadSource<'a> {
        Local {
            target_label: String,
            params: Value,
        },
        Remote {
            target_label: String,
            cfg: &'a CrossDeviceClientConfig,
            selector: ResolvedDeviceSelector,
            target_device: Box<ResolvedInventoryDevice>,
            args: Map<String, Value>,
        },
    }

    let read_source = match dispatch {
        SingleTargetDispatch::Local(target) => {
            ensure_local_config_loaded("wait", Some(target.raw()), ctx, fmt)?;
            target.insert_into_params(&mut params);
            if let Some(ep) = endpoint_flag.as_deref() {
                params.insert("backend_instance".to_owned(), json!(ep));
            }
            if ctx
                .backend_selection
                .as_ref()
                .is_some_and(|sel| sel.backend == RuntimeBackend::None)
                && let Err(err) = runtime_adapter::none_terminal_endpoint_admission(
                    &ctx.terminals,
                    TERMINAL_READ_METHOD,
                    &Value::Object(params.clone()),
                )
            {
                return Ok(project_tool_response("wait", Some(target.raw()), err, fmt));
            }
            WaitReadSource::Local {
                target_label: target.raw().to_owned(),
                params: Value::Object(params),
            }
        }
        SingleTargetDispatch::Remote(remote) => {
            let (cfg, target_device) = resolve_enrolled_target_device(
                "wait",
                &remote.device,
                Some(&remote.local_target),
                remote.target_namespace,
                endpoint_flag.as_deref(),
                &remote.canonical_target,
                fmt,
                ctx,
            )?;
            let audited_target = format!("{}/{}", target_device.device_id, remote.local_target);
            let resolved_target = resolve_remote_target_for_device(
                "wait",
                &remote,
                endpoint_flag.as_deref(),
                &target_device,
                &audited_target,
                fmt,
            )?;

            // Always use read-classified `herdr_mcp.terminal.read` so both Edge
            // (`READ_HERDR_CALL_METHODS`) and tailnet direct admit the request.
            match resolved_target {
                ResolvedRemoteTarget::Core { address, .. } => {
                    if remote.local_target.starts_with(CORE_REF_PREFIX) {
                        params.insert("terminal_ref".to_owned(), json!(remote.local_target));
                    } else {
                        params.insert("target".to_owned(), json!(format!("core:{address}")));
                    }
                    params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
                }
                ResolvedRemoteTarget::NonCore {
                    canonical_target,
                    terminal_ref,
                    endpoint_alias,
                } => {
                    if let Some(t) = canonical_target {
                        params.insert("target".to_owned(), json!(t));
                    }
                    if let Some(r) = terminal_ref {
                        params.insert("terminal_ref".to_owned(), json!(r));
                    }
                    if let Some(alias) = endpoint_alias {
                        params.insert("backend_instance".to_owned(), json!(alias));
                    }
                }
            }

            let mut args = Map::new();
            args.insert("method".to_owned(), json!(TERMINAL_READ_METHOD));
            args.insert("params".to_owned(), Value::Object(params));
            WaitReadSource::Remote {
                target_label: audited_target,
                cfg,
                selector: remote.device,
                target_device: Box::new(target_device),
                args,
            }
        }
    };

    let target_label = match &read_source {
        WaitReadSource::Local { target_label, .. }
        | WaitReadSource::Remote { target_label, .. } => target_label.as_str(),
    };
    let effective_wait = Duration::from_millis(effective_timeout_ms);
    let started = Instant::now();
    #[cfg(test)]
    let mut virtual_elapsed = Duration::ZERO;
    let mut polls: u64 = 0;
    loop {
        polls += 1;
        let mut raw = match &read_source {
            WaitReadSource::Local { params, .. } => {
                // Each read gets its own per-call budget independent of the
                // overall wait duration so waits >15s never trip core's 15s
                // single-call deadline before reaching the 20s checkpoint.
                let read_deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
                let raw = terminal_router::terminal_readonly_read_for_cli(
                    &ctx.terminals,
                    &ctx.core_config,
                    &ctx.tui_config,
                    params,
                    read_deadline,
                    ctx.tmux_bin_override.as_deref(),
                );
                sanitize_context_sockets(raw, ctx)
            }
            WaitReadSource::Remote {
                target_label,
                cfg,
                selector,
                target_device,
                args,
            } => {
                let (mut raw, route) = execute_remote_readonly_tool_call(
                    "wait",
                    target_label,
                    cfg,
                    selector,
                    target_device,
                    "herdr_call",
                    args.clone(),
                    fmt,
                    ctx,
                )?;
                attach_remote_audit_metadata(&mut raw, cfg, selector, target_device, &route);
                raw
            }
        };
        if raw.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(project_tool_response("wait", Some(target_label), raw, fmt));
        }
        let matched = raw
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(&pattern));
        let elapsed = {
            #[cfg(test)]
            {
                if ctx.daily.wait_virtual_step_ms.is_some() {
                    virtual_elapsed
                } else {
                    started.elapsed()
                }
            }
            #[cfg(not(test))]
            {
                started.elapsed()
            }
        };
        if matched || elapsed >= effective_wait {
            stamp_wait_outcome(
                &mut raw,
                matched,
                &pattern,
                polls,
                elapsed,
                requested_timeout_ms,
                effective_timeout_ms,
                clamped,
            );
            return Ok(project_tool_response("wait", Some(target_label), raw, fmt));
        }
        let remaining = effective_wait.saturating_sub(elapsed);
        #[cfg(test)]
        if let Some(step_ms) = ctx.daily.wait_virtual_step_ms {
            let step = Duration::from_millis(step_ms.max(1)).min(remaining);
            virtual_elapsed = virtual_elapsed.saturating_add(step);
            continue;
        }
        let step = wait_backoff_step(polls, remaining);
        if !step.is_zero() {
            std::thread::sleep(step);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stamp_wait_outcome(
    raw: &mut Value,
    matched: bool,
    pattern: &str,
    polls: u64,
    elapsed: Duration,
    requested_timeout_ms: u64,
    effective_timeout_ms: u64,
    clamped: bool,
) {
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let (outcome, reason, message) = if matched {
        (
            "matched",
            "output",
            format!("matched output after {polls} poll(s) ({elapsed_ms}ms)"),
        )
    } else {
        (
            "checkpoint",
            "timeout",
            format!(
                "wait reached {effective_timeout_ms}ms checkpoint without matching output; target is still active"
            ),
        )
    };
    if let Some(obj) = raw.as_object_mut() {
        obj.insert("delivery_state".to_owned(), json!("delivered"));
        obj.insert("message".to_owned(), json!(message));
        obj.insert(
            "wait".to_owned(),
            json!({
                "outcome": outcome,
                "matched": matched,
                "reason": reason,
                "pattern": pattern,
                "polls": polls,
                "elapsed_ms": elapsed_ms,
                "requested_timeout_ms": requested_timeout_ms,
                "effective_timeout_ms": effective_timeout_ms,
                "clamped": clamped,
            }),
        );
    }
}

fn wait_backoff_step(polls: u64, remaining: Duration) -> Duration {
    let idx = usize::try_from(polls.saturating_sub(1))
        .unwrap_or(usize::MAX)
        .min(HM_WAIT_POLL_BACKOFF_MS.len() - 1);
    Duration::from_millis(HM_WAIT_POLL_BACKOFF_MS[idx]).min(remaining)
}

/// `hm events [--since <cursor>] [--limit <n>]`
/// Reuses existing read-classified `herdr_since` (local MCP or cross-device
/// tailnet/Edge) and returns a bounded page + `next_cursor`.
pub(super) fn handle_events(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_events(rest, on_device, fmt, ctx).unwrap_or_else(|e| e)
}

fn run_events(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const USAGE: &str = "Usage: hm events [--since <cursor>] [--limit <n>]";
    let mut s = FlagScanner::new("events", rest, on_device, USAGE, fmt);
    let mut since: Option<u64> = None;
    let mut limit: Option<usize> = None;
    while let Some(arg) = s.cur() {
        if let Some(v) = s.value(
            &["--since"],
            since.is_some(),
            "'--since' requires a non-negative integer cursor",
        )? {
            since = Some(parse_u64_flag("events", "--since", v, 0, u64::MAX, fmt)?);
            continue;
        }
        if s.usize_opt("--limit", &mut limit, HM_EVENTS_MAX_LIMIT)? {
            continue;
        }
        return Err(s.usage_err(
            on_device,
            format!(
                "unexpected argument '{}' for 'hm events'",
                sanitize_for_message(arg)
            ),
        ));
    }

    let since = since.unwrap_or(0);
    let limit = limit.unwrap_or(HM_EVENTS_DEFAULT_LIMIT);
    let tool_args = Map::from_iter([("cursor".to_owned(), json!(since))]);

    if let Some(dev) = on_device {
        let selector = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        let (cfg, target_device) = resolve_enrolled_target_device(
            "events",
            &selector,
            None,
            "events",
            None,
            &selector.normalized_device,
            fmt,
            ctx,
        )?;
        let (mut raw, route) = execute_remote_readonly_tool_call(
            "events",
            &target_device.device_id,
            cfg,
            &selector,
            &target_device,
            "herdr_since",
            tool_args,
            fmt,
            ctx,
        )?;
        if raw.get("ok").and_then(Value::as_bool) == Some(true) {
            project_events_page(&mut raw, since, limit);
        }
        attach_remote_audit_metadata(&mut raw, cfg, &selector, &target_device, &route);
        return Ok(project_tool_response(
            "events",
            Some(&target_device.device_id),
            raw,
            fmt,
        ));
    }

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
        && ctx.daily.local_mcp_override.is_none()
    {
        return Ok(project_tool_response(
            "events",
            None,
            runtime_adapter::terminal_runtime_not_configured_error("herdr_since"),
            fmt,
        ));
    }

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::HerdrCore)
        && ctx.daily.local_mcp_override.is_none()
    {
        let mut raw = runtime_adapter::unsupported_capability_error(
            RuntimeBackend::HerdrCore,
            "herdr_since",
            "events_subscribe",
        );
        raw["next_step"] = json!(
            "Local herdr-core does not expose 'herdr_since' events; use 'hm wait <target> --for <text>' or 'hm read <target>' locally, or pass '--on <device>' for a remote TUI/MCP host."
        );
        return Ok(project_tool_response("events", None, raw, fmt));
    }

    let override_ep = ctx
        .daily
        .local_mcp_override
        .as_ref()
        .map(|(e, t)| (e.as_str(), t.as_str()));
    let mut raw =
        local_agent_cli::dispatch_local_public_tool_for_hm("herdr_since", tool_args, override_ep);
    if raw.get("ok").and_then(Value::as_bool) == Some(true) {
        project_events_page(&mut raw, since, limit);
    }
    Ok(project_tool_response(
        "events",
        None,
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn project_events_page(raw: &mut Value, since: u64, limit: usize) {
    let Some(obj) = raw.as_object_mut() else {
        return;
    };
    let digest_cursor = obj.get("cursor").and_then(Value::as_u64).unwrap_or(since);
    let mut events = obj
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_events = events.len();
    let truncated = total_events > limit;
    if truncated {
        events.truncate(limit);
    }
    let next_cursor = if truncated {
        events
            .last()
            .and_then(|ev| ev.get("cursor").and_then(Value::as_u64))
            .unwrap_or(digest_cursor)
    } else {
        digest_cursor
    };
    obj.insert("since".to_owned(), json!(since));
    obj.insert("limit".to_owned(), json!(limit));
    obj.insert("cursor".to_owned(), json!(digest_cursor));
    obj.insert("next_cursor".to_owned(), json!(next_cursor));
    obj.insert("event_count".to_owned(), json!(events.len()));
    obj.insert("total_events".to_owned(), json!(total_events));
    obj.insert("truncated".to_owned(), json!(truncated));
    obj.insert("events".to_owned(), Value::Array(events));
    obj.insert("delivery_state".to_owned(), json!("delivered"));
}

/// `hm put <terminal> <file>`
/// Validates `<file>` through the existing `fs_security` allowed-root path gate
/// before calling Core's `terminal.put` sidecar RPC. Cross-device is refused
/// (`unsupported`).
pub(super) fn handle_put(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_put(rest, on_device, fmt, ctx).unwrap_or_else(|e| e)
}

fn run_put(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const USAGE: &str =
        "Usage: hm put <target> <file> [--endpoint <alias>] [--expected-generation <gen>]";
    let mut s = FlagScanner::new("put", rest, on_device, USAGE, fmt);
    let (mut endpoint_flag, mut expected_gen) = (None, None);
    let mut pos = Vec::new();
    while let Some(arg) = s.cur() {
        if arg == "--" {
            pos.extend(rest[s.i + 1..].iter().cloned());
            break;
        }
        if let Some(val) = s.value(
            &["--endpoint"],
            endpoint_flag.is_some(),
            "'--endpoint' requires an endpoint alias",
        )? {
            endpoint_flag = Some(parse_endpoint_flag("put", val, fmt)?);
            continue;
        }
        if let Some(val) = s.value(
            &["--expected-generation"],
            expected_gen.is_some(),
            "'--expected-generation' requires a value",
        )? {
            expected_gen = Some(parse_expected_generation_flag("put", val, fmt)?);
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm put'",
                    sanitize_for_message(arg)
                ),
            ));
        }
        pos.push(arg.to_owned());
        s.i += 1;
    }

    let (raw_target, raw_file) = match pos.as_slice() {
        [t, f] => (t.as_str(), f.as_str()),
        _ => return Err(s.usage_err(on_device, "'hm put' requires <target> <file>")),
    };
    if raw_file.trim().is_empty() {
        return Err(s.usage_err(
            Some(raw_target),
            "'hm put' requires a non-empty <file> path",
        ));
    }

    let target = match parse_single_target_maybe_remote(
        "put",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        fmt,
    )? {
        SingleTargetDispatch::Local(target) => target,
        SingleTargetDispatch::Remote(remote) => {
            return Ok(cross_device_unsupported_response(
                "put",
                &remote.device,
                Some(&remote.local_target),
                remote.target_namespace,
                endpoint_flag.as_deref(),
                &remote.canonical_target,
                fmt,
            ));
        }
    };
    if !is_core_local_target(&target) {
        return Ok(local_write_unsupported_response(
            "put",
            Some(target.raw()),
            local_target_namespace(&target),
            fmt,
        ));
    }
    check_readonly_for_hm(
        "put",
        Some(target.raw()),
        "herdr_mcp.terminal.put",
        "core",
        fmt,
    )?;

    let sock = core_socket_from_context("put", Some(target.raw()), ctx, fmt)?;
    let store = ctx.open_state_store().map_err(|e| {
        state_store_unavailable_response("put", Some(target.raw()), "core", &e, fmt)
    })?;
    let snap = core_topology::fs_snapshot_with_store(&HerdrCoreClient::new(sock), &store).map_err(
        |e| {
            project_tool_response(
                "put",
                Some(target.raw()),
                sanitize_context_sockets(e, ctx),
                fmt,
            )
        },
    )?;
    let managed =
        fs_security::validate_existing_validated(&snap, raw_file).map_err(|mut err| {
            stamp_defaults(&mut err, "core");
            if let Some(obj) = err.as_object_mut() {
                obj.entry("delivery_state".to_owned())
                    .or_insert_with(|| json!("not_delivered"));
            }
            project_tool_response(
                "put",
                Some(target.raw()),
                sanitize_context_sockets(err, ctx),
                fmt,
            )
        })?;

    let file_name = managed
        .resolved
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            err_resp(
                "put",
                Some(target.raw()),
                "invalid_argument",
                "core",
                "put source path must have a valid UTF-8 file name",
                fmt,
            )
        })?;

    let bytes = read_validated_put_file(&managed.real)
        .map_err(|(code, msg)| err_resp("put", Some(target.raw()), code, "core", msg, fmt))?;

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
    if let Some(expected) = expected_gen {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = core_terminal::handle_put(
        &ctx.core_config,
        &params,
        file_name,
        &bytes,
        &managed.root,
        deadline,
    );
    Ok(project_tool_response(
        "put",
        Some(target.raw()),
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn read_validated_put_file(real_path: &Path) -> Result<Vec<u8>, (&'static str, String)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(real_path)
        .map_err(|e| ("read_failed", format!("cannot open put source file: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| ("read_failed", format!("cannot stat put source file: {e}")))?;
    if !meta.is_file() {
        return Err((
            "path_not_file",
            "put source must be a regular file".to_owned(),
        ));
    }
    let max_bytes = core_terminal::CORE_TERMINAL_PUT_MAX_BYTES;
    if meta.len() > max_bytes as u64 {
        return Err((
            "file_too_large",
            format!("put source exceeds Core terminal.put limit of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    let cap = u64::try_from(max_bytes + 1).unwrap_or(u64::MAX);
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(|e| ("read_failed", format!("cannot read put source file: {e}")))?;
    if bytes.len() > max_bytes {
        return Err((
            "file_too_large",
            format!("put source exceeds Core terminal.put limit of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// `hm kill <terminal> --confirm`
/// Ends only herdr-mcp-created terminals carrying a durable creation receipt
/// (B4 Core / B7 tmux). Missing `--confirm` fails closed with
/// `confirmation_required` before any RPC; any unreceipted terminal fails
/// closed with `creation_receipt_missing`. Cross-device is refused
/// (`unsupported`).
pub(super) fn handle_kill(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_kill(rest, on_device, fmt, ctx).unwrap_or_else(|e| e)
}

struct WritePreludeSpec {
    verb: &'static str,
    usage: &'static str,
    require_confirm: bool,
    allow_tmux: bool,
    extra_positionals: usize,
    missing_all_msg: &'static str,
    missing_extra_msg: Option<&'static str>,
}

struct WritePrelude {
    target: LocalSingleTarget,
    runtime_label: &'static str,
    endpoint_flag: Option<String>,
    expected_gen: Option<String>,
    extra_positionals: Vec<String>,
    cmd: &'static str,
    usage: &'static str,
    fmt: OutputFormat,
}

impl WritePrelude {
    fn usage_err(&self, target: Option<&str>, msg: impl Into<String>) -> HmResponse {
        usage_error_response(self.cmd, target, msg, self.usage, self.fmt)
    }
}

type CoreWriteFn = fn(&CoreEndpointConfig, &mut StateStore, &Map<String, Value>, Instant) -> Value;
type TmuxWriteFn =
    fn(&TerminalsConfig, &Path, &mut StateStore, &Map<String, Value>, Instant) -> Value;

fn parse_write_prelude(
    spec: &WritePreludeSpec,
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<WritePrelude, HmResponse> {
    let mut s = FlagScanner::new(spec.verb, rest, on_device, spec.usage, fmt);
    let (mut endpoint_flag, mut expected_gen, mut confirm, mut pos) =
        (None, None, false, Vec::new());
    while let Some(arg) = s.cur() {
        if arg == "--" {
            pos.extend(rest[s.i + 1..].iter().cloned());
            break;
        }
        if spec.require_confirm && s.bool_flag("--confirm", &mut confirm)? {
            continue;
        }
        if let Some(val) = s.value(
            &["--endpoint"],
            endpoint_flag.is_some(),
            "'--endpoint' requires an endpoint alias",
        )? {
            endpoint_flag = Some(parse_endpoint_flag(spec.verb, val, fmt)?);
            continue;
        }
        if let Some(val) = s.value(
            &["--expected-generation"],
            expected_gen.is_some(),
            "'--expected-generation' requires a value",
        )? {
            expected_gen = Some(parse_expected_generation_flag(spec.verb, val, fmt)?);
            continue;
        }
        if arg.starts_with('-') {
            return Err(s.usage_err(
                on_device,
                format!(
                    "unknown option '{}' for 'hm {}'",
                    sanitize_for_message(arg),
                    spec.verb
                ),
            ));
        }
        pos.push(arg.to_owned());
        s.i += 1;
    }

    let expected_len = 1 + spec.extra_positionals;
    if pos.is_empty() {
        return Err(s.usage_err(on_device, spec.missing_all_msg));
    }
    if pos.len() < expected_len {
        return Err(s.usage_err(
            on_device,
            spec.missing_extra_msg.unwrap_or(spec.missing_all_msg),
        ));
    }
    if pos.len() > expected_len {
        return Err(s.usage_err(
            on_device,
            format!("too many positional arguments for 'hm {}'", spec.verb),
        ));
    }

    let raw_target = pos[0].as_str();
    let target = match parse_single_target_maybe_remote(
        spec.verb,
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        fmt,
    )? {
        SingleTargetDispatch::Local(target) => target,
        SingleTargetDispatch::Remote(remote) => {
            return Err(cross_device_unsupported_response(
                spec.verb,
                &remote.device,
                Some(&remote.local_target),
                remote.target_namespace,
                endpoint_flag.as_deref(),
                &remote.canonical_target,
                fmt,
            ));
        }
    };

    let ns = local_target_namespace(&target);
    let runtime_label = if is_core_local_target(&target) {
        "core"
    } else if ns == "pty" {
        "pty"
    } else if ctx.admitted_config.is_some() && matches!(ns, "tui" | "tmux" | "rex") {
        ns
    } else if spec.allow_tmux && ns == "tmux" {
        "tmux"
    } else {
        return Err(local_write_unsupported_response(
            spec.verb,
            Some(target.raw()),
            ns,
            fmt,
        ));
    };

    if spec.require_confirm && !confirm {
        return Err(err_resp(
            spec.verb,
            Some(target.raw()),
            "confirmation_required",
            runtime_label,
            format!(
                "'hm {}' is a high-risk write and requires '--confirm'",
                spec.verb
            ),
            fmt,
        ));
    }

    Ok(WritePrelude {
        target,
        runtime_label,
        endpoint_flag,
        expected_gen,
        extra_positionals: pos.into_iter().skip(1).collect(),
        cmd: spec.verb,
        usage: spec.usage,
        fmt,
    })
}

#[allow(clippy::too_many_arguments)]
fn exec_receipt_write(
    verb: &str,
    method: &str,
    prelude: WritePrelude,
    extra_param: Option<(&str, Value)>,
    core_fn: CoreWriteFn,
    tmux_fn: Option<TmuxWriteFn>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    let target_raw = prelude.target.raw().to_owned();
    check_readonly_for_hm(verb, Some(&target_raw), method, prelude.runtime_label, fmt)?;

    let mut params = Map::new();
    prelude.target.insert_into_params(&mut params);
    if let Some((key, val)) = extra_param {
        params.insert(key.to_owned(), val);
    }
    if let Some(ep) = prelude.endpoint_flag.as_deref() {
        params.insert("backend_instance".to_owned(), json!(ep));
    }
    if let Some(expected) = prelude.expected_gen {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    let router_params_val = Value::Object(params.clone());
    if should_route_terminal_write_via_router(&router_params_val, ctx) {
        let raw = dispatch_terminal_write_via_router(method, &router_params_val, ctx);
        return Ok(project_tool_response(
            verb,
            Some(&target_raw),
            sanitize_context_sockets(raw, ctx),
            fmt,
        ));
    }

    // Single none-admission site in the shared legacy write path, after argument
    // parsing and the readonly guard (same order as `hm agent dispatch`).
    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
    {
        let mut admission_params = Map::new();
        prelude.target.insert_into_params(&mut admission_params);
        if let Some(ep) = prelude.endpoint_flag.as_deref() {
            admission_params.insert("backend_instance".to_owned(), json!(ep));
        }
        if let Err(err) = runtime_adapter::none_terminal_endpoint_admission(
            &ctx.terminals,
            method,
            &Value::Object(admission_params),
        ) {
            return Err(project_tool_response(verb, Some(&target_raw), err, fmt));
        }
    }

    let raw = if prelude.runtime_label == "core" {
        core_socket_from_context(verb, Some(&target_raw), ctx, fmt)?;
        let mut store = ctx.open_state_store().map_err(|e| {
            state_store_unavailable_response(verb, Some(&target_raw), "core", &e, fmt)
        })?;
        params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
        core_fn(&ctx.core_config, &mut store, &params, deadline())
    } else {
        ensure_local_config_loaded(verb, Some(&target_raw), ctx, fmt)?;
        let tmux_bin = match ctx.tmux_bin_override.clone() {
            Some(bin) => bin,
            None => tmux_terminal::resolve_tmux_binary().map_err(|err| {
                project_tool_response(verb, Some(&target_raw), err.into_json(method), fmt)
            })?,
        };
        let mut store = ctx.open_state_store().map_err(|e| {
            state_store_unavailable_response(verb, Some(&target_raw), "tmux", &e, fmt)
        })?;
        if let Some(ep) = prelude.endpoint_flag {
            params.insert("backend_instance".to_owned(), json!(ep));
        }
        let tmux_handler = tmux_fn.ok_or_else(|| {
            local_write_unsupported_response(verb, Some(&target_raw), "tmux", fmt)
        })?;
        tmux_handler(&ctx.terminals, &tmux_bin, &mut store, &params, deadline())
    };

    Ok(project_tool_response(
        verb,
        Some(&target_raw),
        sanitize_context_sockets(raw, ctx),
        fmt,
    ))
}

fn run_kill(
    rest: &[String],
    on_device: Option<&str>,
    fmt: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const SPEC: WritePreludeSpec = WritePreludeSpec {
        verb: "kill",
        usage: "Usage: hm kill <target> --confirm [--endpoint <alias>] [--expected-generation <gen>]",
        require_confirm: true,
        allow_tmux: true,
        extra_positionals: 0,
        missing_all_msg: "'hm kill' requires a terminal target",
        missing_extra_msg: None,
    };
    let prelude = parse_write_prelude(&SPEC, rest, on_device, fmt, ctx)?;
    exec_receipt_write(
        "kill",
        TERMINAL_KILL_METHOD,
        prelude,
        None,
        core_terminal::handle_kill,
        Some(tmux_terminal::handle_kill),
        fmt,
        ctx,
    )
}

/// `hm rm <target> --confirm` — remove a receipt-owned terminal through the
/// same `terminal.rm` backend path as MCP (core only; tmux/rex have no rm verb).
pub(super) fn handle_rm(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_rm(rest, on_device, format, ctx).unwrap_or_else(|e| e)
}

fn run_rm(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const SPEC: WritePreludeSpec = WritePreludeSpec {
        verb: "rm",
        usage: "Usage: hm rm <target> --confirm [--endpoint <alias>] [--expected-generation <gen>]",
        require_confirm: true,
        allow_tmux: false,
        extra_positionals: 0,
        missing_all_msg: "'hm rm' requires a terminal target",
        missing_extra_msg: None,
    };
    let prelude = parse_write_prelude(&SPEC, rest, on_device, format, ctx)?;
    exec_receipt_write(
        "rm",
        TERMINAL_RM_METHOD,
        prelude,
        None,
        core_terminal::handle_rm,
        None,
        format,
        ctx,
    )
}

/// `hm label <target> <label>` — set runtime-managed metadata through
/// the same `terminal.label` backend path as MCP (core + tmux; receipt-gated).
pub(super) fn handle_label(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_label(rest, on_device, format, ctx).unwrap_or_else(|e| e)
}

fn run_label(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const SPEC: WritePreludeSpec = WritePreludeSpec {
        verb: "label",
        usage: "Usage: hm label <target> <label> [--endpoint <alias>] [--expected-generation <gen>]",
        require_confirm: false,
        allow_tmux: true,
        extra_positionals: 1,
        missing_all_msg: "'hm label' requires a terminal target and a label",
        missing_extra_msg: Some("'hm label' requires a label string"),
    };
    let prelude = parse_write_prelude(&SPEC, rest, on_device, format, ctx)?;
    let label = prelude.extra_positionals[0].clone();
    if label.is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
        return Err(prelude.usage_err(
            on_device,
            "label must be a 1..=128 byte string without control characters",
        ));
    }
    exec_receipt_write(
        "label",
        TERMINAL_LABEL_METHOD,
        prelude,
        Some(("label", json!(label))),
        core_terminal::handle_label,
        Some(tmux_terminal::handle_label),
        format,
        ctx,
    )
}

/// `hm interrupt <target>` — explicit interrupt through the existing
/// `hm keys ctrl+c --allow-interrupt` gate; no new backend verb is introduced.
pub(super) fn handle_interrupt(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    run_interrupt(rest, on_device, format, ctx).unwrap_or_else(|e| e)
}

fn run_interrupt(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<HmResponse, HmResponse> {
    const SPEC: WritePreludeSpec = WritePreludeSpec {
        verb: "interrupt",
        usage: "Usage: hm interrupt <target> [--endpoint <alias>] [--expected-generation <gen>]",
        require_confirm: false,
        allow_tmux: false,
        extra_positionals: 0,
        missing_all_msg: "'hm interrupt' requires a terminal target",
        missing_extra_msg: None,
    };
    let prelude = parse_write_prelude(&SPEC, rest, on_device, format, ctx)?;
    let mut key_args = vec![
        prelude.target.raw().to_owned(),
        "ctrl+c".to_owned(),
        "--allow-interrupt".to_owned(),
    ];
    if let Some(ep) = prelude.endpoint_flag {
        key_args.push("--endpoint".to_owned());
        key_args.push(ep);
    }
    if let Some(generation) = prelude.expected_gen {
        key_args.push("--expected-generation".to_owned());
        key_args.push(generation);
    }
    let mut resp = super::handle_keys(&key_args, None, format, ctx);
    if resp.payload.get("command").and_then(Value::as_str) == Some("keys") {
        resp.payload["command"] = json!("interrupt");
        let (stdout, stderr) = super::render_payload(&resp.payload, format);
        resp.stdout = stdout;
        resp.stderr = stderr;
    }
    Ok(resp)
}

fn deadline() -> Instant {
    Instant::now() + TERMINAL_OVERALL_DEADLINE
}

fn render_file_mutation_text(kind: &str, metric: &str, payload: &Value) -> String {
    let path = payload
        .pointer("/data/path")
        .or_else(|| payload.get("target"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let count = payload
        .pointer(&format!("/data/{metric}"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let replay = if ptr_bool(payload, "/data/replayed") {
        ", replayed=true"
    } else {
        ""
    };
    format!("file {kind} ok: {path} ({metric}={count}{replay})\n")
}
