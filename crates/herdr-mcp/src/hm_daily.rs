//! H1-4: Local daily verbs (`file read|write|edit`, `agent dispatch`, `status`
//! enrichment, `doctor`, `device ls`, `permissions verify|status`).

use super::*;
use crate::durable_request_ledger;
use crate::herdr;
use crate::local_agent_cli;
#[cfg(any(target_os = "macos", test))]
use crate::macos_permissions::PermissionState;
use crate::macos_permissions::{self, PermissionReport};
use crate::mcp;
use crate::prompt;
use crate::request_ledger;
use crate::runtime_adapter::RuntimeProcessAdmissionObservation;
use crate::snapshot;
use crate::state_store::MutationLeaseEnforcementVerdict;
use crate::status;
use crate::worker;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

const HM_FILE_WRITE_MAX_BYTES: usize = 4 * 1024 * 1024;
const HM_AGENT_WAIT_MAX_TIMEOUT_MS: u64 = 20_000;
const HM_LOCAL_LEDGER_SCOPE: &str = "hm-local";

#[derive(Debug, Clone, Default)]
pub(super) struct HmDailyOverrides {
    pub(super) local_mcp_override: Option<(String, String)>,
    pub(super) stdin_override: Option<String>,
    pub(super) permissions_override: Option<Result<PermissionReport, String>>,
    pub(super) doctor_admission_override: Option<RuntimeProcessAdmissionObservation>,
    pub(super) test_isolated: bool,
}

impl HmDailyOverrides {
    #[cfg(test)]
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
    let now = hm_unix_now_ms();
    let active = match store.list_active_mutation_leases(None, Some("*"), now) {
        Ok(roots) => roots,
        Err(_) => {
            return Some(mcp::format_mutation_lease_conflict(
                "lease_store_unavailable",
                None,
            ));
        }
    };
    if active.is_empty() {
        return None;
    }
    match store.check_root_mutation_lease_for_path(path, None, None, None, false, now) {
        Ok(MutationLeaseEnforcementVerdict::Allowed { .. }) => None,
        Ok(MutationLeaseEnforcementVerdict::Conflict {
            reason,
            active_lease,
        }) => Some(mcp::format_mutation_lease_conflict(
            reason,
            Some(&active_lease),
        )),
        Err(_) => Some(mcp::format_mutation_lease_conflict(
            "lease_target_path_invalid",
            active.first(),
        )),
    }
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
                durable_request_ledger::DurableSettle::RecordedUnknown => "inspect_before_retry",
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
    let store = ctx.open_state_store().map_err(|e| {
        state_store_unavailable_response("file read", Some(&path), backend_label(ctx), &e, fmt)
    })?;
    let (snap, backend) = acquire_fs_snapshot("file read", &path, ctx, &store, fmt)?;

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
    let mut raw = mcp::route_fs_git("fs_read", &snap, &Value::Object(args));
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

    if is_edit {
        let old = old_str.filter(|t| !t.is_empty()).ok_or_else(|| {
            s.usage_err(
                Some(&path),
                "'hm file edit' requires non-empty '--old <text>'",
            )
        })?;
        let new = new_str
            .ok_or_else(|| s.usage_err(Some(&path), "'hm file edit' requires '--new <text>'"))?;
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
    let rt = backend_label(ctx);
    check_readonly_for_hm(cmd, Some(&path), "herdr_fs_write", rt, fmt)?;
    let content = read_write_stdin(ctx)
        .map_err(|(code, msg)| err_resp(cmd, Some(&path), code, rt, msg, fmt))?;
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
        None => missing_subcommand_response(spec, &["dispatch", "inbox"], fmt),
        Some("dispatch") => {
            run_agent_dispatch(&rest[1..], on_device, fmt, ctx).unwrap_or_else(|e| e)
        }
        Some("inbox") => planned_unsupported_response(spec, "agent inbox", on_device, fmt),
        Some(other) => unknown_command_response(&format!("agent {other}"), fmt),
    }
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
    if wait {
        let clamped_ms = timeout_ms
            .unwrap_or(HM_AGENT_WAIT_MAX_TIMEOUT_MS)
            .min(HM_AGENT_WAIT_MAX_TIMEOUT_MS);
        params["wait"] = json!({ "until": ["idle", "done", "blocked"], "timeout_ms": clamped_ms });
    }
    let override_ep = ctx
        .daily
        .local_mcp_override
        .as_ref()
        .map(|(e, t)| (e.as_str(), t.as_str()));
    let raw = local_agent_cli::dispatch_agent_task_for_hm(params, override_ep);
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
        let inv = mcp_stdio_shim::fetch_cross_device_inventory(cfg).map_err(|e| {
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
        })?;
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
        Some("setup") => {
            let mut raw = err_raw(
                "unsupported",
                "hm",
                "'permissions setup' is intentionally kept on 'herdr-mcp' and not exposed on 'hm'",
            );
            raw["next_step"] = json!("Run 'herdr-mcp permissions setup' instead.");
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
                    "Run 'herdr-mcp permissions setup' to authorize the stable broker, then re-run 'hm permissions verify'."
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
                "Run 'herdr-mcp permissions status' or 'herdr-mcp permissions setup' to inspect broker TCC state."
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
    raw["ok"] = json!(true);
    raw["runtime"] = json!(rt);
    raw["fallback_allowed"] = json!(false);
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
        "agent dispatch" => format!(
            "agent dispatch: target={} task_id={} status={} replayed={}\n",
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
        ),
        "doctor" => format!(
            "backend: {}\nbroker_file_access: {} (verified={})\ncore_command_path: session={} protected_roots={}\ncore_identity_drift: {}\ntcc_status: {}\nlink_health: {}\nready: {}\n",
            ptr_str(payload, "/data/runtime_backend/selected", "unknown"),
            ptr_str(payload, "/data/broker_file_access/status", "unknown"),
            ptr_bool(payload, "/data/broker_file_access/verified"),
            ptr_str(payload, "/data/core_command_path/session_status", "unknown"),
            ptr_str(
                payload,
                "/data/core_command_path/protected_roots",
                "refused_unverified"
            ),
            ptr_str(payload, "/data/core_identity_drift/state", "not_observed"),
            ptr_str(payload, "/data/tcc_status", "unknown"),
            ptr_str(payload, "/data/link_health", "unknown"),
            ptr_bool(payload, "/data/ready"),
        ),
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
        _ => return None,
    })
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
