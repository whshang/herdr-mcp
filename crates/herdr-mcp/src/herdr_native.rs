use crate::child_process;
use semver::Version;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const REMOTE_CMD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 32 * 1024;
const REMOTE_MAX_OUTPUT: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSavedMachine {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) session: Option<String>,
}

impl ResolvedSavedMachine {
    pub(crate) fn public_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "session": self.session,
        })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct RemoteTuiAgentSnapshot {
    pub(crate) machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completion_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) state_change_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<u64>,
}

impl RemoteTuiAgentSnapshot {
    pub(crate) fn seq_with_field(&self) -> Option<(u64, &'static str)> {
        if let Some(seq) = self.completion_seq {
            Some((seq, "completion_seq"))
        } else {
            self.state_change_seq.map(|seq| (seq, "state_change_seq"))
        }
    }

    pub(crate) fn is_idle_or_done(&self) -> bool {
        matches!(self.agent_status.as_deref(), Some("idle" | "done"))
    }
}

pub(crate) fn validate_machine_arg(raw: &str) -> Result<&str, Value> {
    if raw.is_empty() || raw.len() > 128 {
        return Err(remote_tui_error(
            "invalid_params",
            "machine must be a non-empty saved machine label or id up to 128 bytes",
            "not_delivered",
            false,
            None,
        ));
    }
    if raw != raw.trim()
        || raw.starts_with('-')
        || raw.chars().any(char::is_control)
        || raw.contains(char::is_whitespace)
        || raw.contains('/')
        || raw.contains(':')
    {
        return Err(remote_tui_error(
            "invalid_params",
            "machine must not contain whitespace, control chars, '/', ':', or leading '-'",
            "not_delivered",
            false,
            None,
        ));
    }
    Ok(raw)
}

fn remote_tui_error(
    code: &str,
    message: impl Into<String>,
    delivery_state: &str,
    retryable: bool,
    machine: Option<&str>,
) -> Value {
    let mut obj = json!({
        "ok": false,
        "code": code,
        "message": message.into(),
        "runtime": "herdr-tui",
        "delivery_state": delivery_state,
        "fallback_allowed": false,
        "retryable": retryable,
    });
    if let Some(m) = machine
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("machine".to_owned(), json!(m));
    }
    obj
}

fn resolve_herdr_binary(machine: &str) -> Result<PathBuf, Value> {
    discover_binary().ok_or_else(|| {
        remote_tui_error(
            "herdr_cli_unavailable",
            "herdr CLI binary not found; cannot forward remote TUI command without local fallback",
            "not_delivered",
            false,
            Some(machine),
        )
    })
}

pub(crate) fn resolve_saved_machine(
    requested: &str,
) -> Result<(PathBuf, ResolvedSavedMachine), Value> {
    let requested = validate_machine_arg(requested)?;
    let binary = resolve_herdr_binary(requested)?;
    let mut cmd = Command::new(&binary);
    cmd.args(["machine", "list", "--json"]);
    let output = child_process::run_bounded_output(&mut cmd, PROBE_TIMEOUT, MAX_OUTPUT)
        .map_err(|err| {
            remote_tui_error(
                "herdr_machine_list_failed",
                format!("failed to run `herdr machine list --json`: {err}"),
                "not_delivered",
                true,
                Some(requested),
            )
        })?
        .ok_or_else(|| {
            remote_tui_error(
                "herdr_machine_list_timeout",
                "timed out running `herdr machine list --json`",
                "not_delivered",
                true,
                Some(requested),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(remote_tui_error(
            "herdr_machine_list_failed",
            if stderr.is_empty() {
                "herdr machine list --json failed".to_owned()
            } else {
                format!("herdr machine list --json failed: {stderr}")
            },
            "not_delivered",
            false,
            Some(requested),
        ));
    }
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).map_err(|err| {
        remote_tui_error(
            "herdr_machine_list_invalid",
            format!("invalid JSON from `herdr machine list --json`: {err}"),
            "not_delivered",
            false,
            Some(requested),
        )
    })?;
    let matched = entries.into_iter().find(|entry| {
        entry.get("label").and_then(Value::as_str) == Some(requested)
            || entry.get("id").and_then(Value::as_str) == Some(requested)
    });
    let Some(entry) = matched else {
        return Err(remote_tui_error(
            "machine_not_found",
            format!("saved Herdr machine '{requested}' was not found; refusing local fallback"),
            "not_delivered",
            false,
            Some(requested),
        ));
    };
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Err(remote_tui_error(
            "machine_disabled",
            format!("saved Herdr machine '{requested}' is disabled; refusing local fallback"),
            "not_delivered",
            false,
            Some(requested),
        ));
    }
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(requested)
        .to_owned();
    let label = entry
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(requested)
        .to_owned();
    let session = entry
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((binary, ResolvedSavedMachine { id, label, session }))
}

fn run_remote_herdr_cli(
    binary: &Path,
    machine: &ResolvedSavedMachine,
    sub_args: &[&str],
    mutating: bool,
) -> Result<(String, bool), Value> {
    let mut cmd = Command::new(binary);
    cmd.arg(format!("--machine={}", machine.label))
        .args(sub_args);
    let output = child_process::run_bounded_output(&mut cmd, REMOTE_CMD_TIMEOUT, REMOTE_MAX_OUTPUT)
        .map_err(|err| {
            remote_tui_error(
                "remote_tui_exec_failed",
                format!("failed to execute herdr --machine {}: {err}", machine.label),
                "not_delivered",
                true,
                Some(&machine.label),
            )
        })?
        .ok_or_else(|| {
            remote_tui_error(
                "remote_tui_timeout",
                format!(
                    "herdr --machine {} timed out after {}s",
                    machine.label,
                    REMOTE_CMD_TIMEOUT.as_secs()
                ),
                if mutating { "unknown" } else { "not_delivered" },
                !mutating,
                Some(&machine.label),
            )
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "remote herdr command failed"
        };
        let lower = detail.to_ascii_lowercase();
        let (code, delivery_state, retryable) = classify_remote_cli_failure(&lower, mutating);
        return Err(remote_tui_error(
            code,
            format!("herdr --machine {} failed: {detail}", machine.label),
            delivery_state,
            retryable,
            Some(&machine.label),
        ));
    }
    Ok((stdout, output.truncated))
}

fn classify_remote_cli_failure(lower: &str, mutating: bool) -> (&'static str, &'static str, bool) {
    if lower.contains("agent_blocked") {
        ("agent_blocked", "not_delivered", true)
    } else if lower.contains("not_found") || lower.contains("not found") {
        ("remote_target_not_found", "not_delivered", false)
    } else if lower.contains("connection")
        || lower.contains("timed out")
        || lower.contains("ssh:")
        || lower.contains("unreachable")
    {
        let delivery_state = if mutating && !lower.contains("connect to host") {
            "unknown"
        } else {
            "not_delivered"
        };
        let retryable = delivery_state != "unknown";
        ("remote_tui_unreachable", delivery_state, retryable)
    } else {
        (
            "remote_tui_command_failed",
            if mutating { "unknown" } else { "not_delivered" },
            false,
        )
    }
}

fn parse_remote_agent_snapshot(machine_label: &str, value: &Value) -> RemoteTuiAgentSnapshot {
    RemoteTuiAgentSnapshot {
        machine: machine_label.to_owned(),
        pane_id: value
            .get("pane_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        workspace_id: value
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        name: value.get("name").and_then(Value::as_str).map(str::to_owned),
        agent: value
            .get("agent")
            .or_else(|| value.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        agent_status: value
            .get("agent_status")
            .or_else(|| value.get("status"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        completion_seq: value.get("completion_seq").and_then(Value::as_u64),
        state_change_seq: value.get("state_change_seq").and_then(Value::as_u64),
        revision: value.get("revision").and_then(Value::as_u64),
    }
}

pub(crate) fn remote_agent_list(requested_machine: &str) -> Value {
    let (binary, machine) = match resolve_saved_machine(requested_machine) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let (stdout, _) = match run_remote_herdr_cli(&binary, &machine, &["agent", "list"], false) {
        Ok(out) => out,
        Err(err) => return err,
    };
    let parsed: Value = match serde_json::from_str(stdout.trim()) {
        Ok(v) => v,
        Err(err) => {
            return remote_tui_error(
                "remote_tui_invalid_response",
                format!("invalid JSON from remote `agent list`: {err}"),
                "not_delivered",
                false,
                Some(&machine.label),
            );
        }
    };
    let agents = parsed
        .pointer("/result/agents")
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({
        "ok": true,
        "runtime": "herdr-tui",
        "fallback_allowed": false,
        "machine": machine.public_json(),
        "agents": agents,
    })
}

pub(crate) fn remote_agent_get(
    requested_machine: &str,
    target: &str,
) -> Result<(ResolvedSavedMachine, RemoteTuiAgentSnapshot, Value), Value> {
    let clean_target = target.strip_prefix("tui:").unwrap_or(target);
    if clean_target.is_empty()
        || clean_target.starts_with('-')
        || clean_target.starts_with("core:")
        || clean_target.contains('/')
        || clean_target.chars().any(char::is_control)
        || clean_target.contains(char::is_whitespace)
    {
        return Err(remote_tui_error(
            "invalid_params",
            "remote TUI target must be a valid pane ID or agent name (e.g. tui:w1:p1)",
            "not_delivered",
            false,
            Some(requested_machine),
        ));
    }
    let (binary, machine) = resolve_saved_machine(requested_machine)?;
    let (stdout, _) =
        run_remote_herdr_cli(&binary, &machine, &["agent", "get", clean_target], false)?;
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|err| {
        remote_tui_error(
            "remote_tui_invalid_response",
            format!("invalid JSON from remote `agent get`: {err}"),
            "not_delivered",
            false,
            Some(&machine.label),
        )
    })?;
    let agent = parsed
        .pointer("/result/agent")
        .or_else(|| parsed.get("agent"))
        .cloned()
        .ok_or_else(|| {
            remote_tui_error(
                "remote_tui_invalid_response",
                "remote `agent get` response missing result.agent",
                "not_delivered",
                false,
                Some(&machine.label),
            )
        })?;
    let snapshot = parse_remote_agent_snapshot(&machine.label, &agent);
    Ok((machine, snapshot, agent))
}

pub(crate) fn remote_agent_get_json(requested_machine: &str, target: &str) -> Value {
    match remote_agent_get(requested_machine, target) {
        Ok((machine, snapshot, agent)) => json!({
            "ok": true,
            "runtime": "herdr-tui",
            "fallback_allowed": false,
            "machine": machine.public_json(),
            "agent": agent,
            "snapshot": snapshot,
        }),
        Err(err) => err,
    }
}

pub(crate) fn remote_pane_read(
    requested_machine: &str,
    pane_id: &str,
    lines: Option<u64>,
    source: Option<&str>,
) -> Value {
    let clean_pane = pane_id.strip_prefix("tui:").unwrap_or(pane_id);
    if clean_pane.is_empty()
        || clean_pane.starts_with('-')
        || clean_pane.starts_with("core:")
        || clean_pane.contains('/')
        || clean_pane.chars().any(char::is_control)
        || clean_pane.contains(char::is_whitespace)
    {
        return remote_tui_error(
            "invalid_params",
            "remote pane.read pane_id must be a valid TUI pane ID (e.g. w1:p1 or tui:w1:p1)",
            "not_delivered",
            false,
            Some(requested_machine),
        );
    }
    if let Some(src) = source
        && !matches!(src, "visible" | "recent" | "recent-unwrapped" | "detection")
    {
        return remote_tui_error(
            "invalid_params",
            "pane.read source must be visible, recent, recent-unwrapped, or detection",
            "not_delivered",
            false,
            Some(requested_machine),
        );
    }
    let (binary, machine) = match resolve_saved_machine(requested_machine) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let mut owned_args: Vec<String> = vec!["pane".to_owned(), "read".to_owned()];
    if let Some(n) = lines {
        owned_args.push("--lines".to_owned());
        owned_args.push(n.clamp(1, 2000).to_string());
    }
    if let Some(src) = source {
        owned_args.push("--source".to_owned());
        owned_args.push(src.to_owned());
    }
    owned_args.push(clean_pane.to_owned());
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let (stdout, truncated) = match run_remote_herdr_cli(&binary, &machine, &arg_refs, false) {
        Ok(out) => out,
        Err(err) => return err,
    };
    json!({
        "ok": true,
        "runtime": "herdr-tui",
        "fallback_allowed": false,
        "machine": machine.public_json(),
        "pane_id": clean_pane,
        "content": stdout,
        "truncated": truncated,
    })
}

pub(crate) fn remote_agent_prompt(requested_machine: &str, target: &str, text: &str) -> Value {
    let clean_target = target.strip_prefix("tui:").unwrap_or(target);
    if clean_target.is_empty()
        || clean_target.starts_with('-')
        || clean_target.starts_with("core:")
        || clean_target.contains('/')
        || clean_target.chars().any(char::is_control)
        || clean_target.contains(char::is_whitespace)
    {
        return remote_tui_error(
            "invalid_params",
            "remote TUI prompt target must be a valid pane ID or agent name",
            "not_delivered",
            false,
            Some(requested_machine),
        );
    }
    if text.trim().is_empty() || text.contains('\0') {
        return remote_tui_error(
            "invalid_params",
            "remote TUI prompt text must be non-empty and NUL-free",
            "not_delivered",
            false,
            Some(requested_machine),
        );
    }
    let (binary, machine) = match resolve_saved_machine(requested_machine) {
        Ok(pair) => pair,
        Err(err) => return err,
    };
    let (stdout, _) = match run_remote_herdr_cli(
        &binary,
        &machine,
        &["agent", "prompt", "--", clean_target, text],
        true,
    ) {
        Ok(out) => out,
        Err(err) => return err,
    };
    let parsed = serde_json::from_str::<Value>(stdout.trim()).unwrap_or_else(|_| json!({}));
    let after_snapshot = parsed
        .pointer("/result/agent")
        .or_else(|| parsed.get("agent"))
        .map(|agent| parse_remote_agent_snapshot(&machine.label, agent));
    json!({
        "ok": true,
        "runtime": "herdr-tui",
        "delivery_state": "delivered",
        "fallback_allowed": false,
        "machine": machine.public_json(),
        "target": clean_target,
        "after": after_snapshot,
        "raw": parsed,
    })
}

#[derive(Debug, Clone, Default)]
pub(crate) struct HerdrCliProbe {
    pub(crate) cli_version: Option<String>,
    pub(crate) machine_forwarding: Option<bool>,
    pub(crate) saved_machine_count: Option<usize>,
    pub(crate) saved_machines: Option<Vec<Value>>,
}

pub(crate) fn probe_cli() -> HerdrCliProbe {
    let Some(binary) = discover_binary() else {
        return HerdrCliProbe::default();
    };

    let cli_version = run_text(&binary, &["--version"])
        .and_then(|text| first_nonempty_line(&text).map(str::to_owned));
    let help = run_text(&binary, &["--help"]);
    let machine_forwarding = help.as_deref().map(machine_forwarding_from_help);

    let (saved_machine_count, saved_machines) = if machine_forwarding == Some(true) {
        machine_inventory(&binary)
    } else {
        (None, None)
    };

    HerdrCliProbe {
        cli_version,
        machine_forwarding,
        saved_machine_count,
        saved_machines,
    }
}

pub(crate) fn project_runtime(
    probe: &HerdrCliProbe,
    server_version: Option<&str>,
    pane_count: usize,
) -> Value {
    let cli_semver = probe.cli_version.as_deref().and_then(extract_semver);
    let server_semver = server_version.and_then(extract_semver);
    let state = match (&cli_semver, &server_semver) {
        (Some(cli), Some(server)) if cli == server => "current",
        (Some(cli), Some(server)) if cli > server => "server_restart_pending",
        (Some(_), Some(_)) => "version_mismatch",
        _ => "unknown",
    };
    let handoff_blocked_reason = match (&cli_semver, &server_semver) {
        (Some(cli), Some(server))
            if *cli >= Version::new(0, 9, 1)
                && *server < Version::new(0, 9, 1)
                && pane_count > 64 =>
        {
            Some("legacy_sender_pane_limit")
        }
        _ => None,
    };

    json!({
        "cli_version": probe.cli_version,
        "server_version": server_version,
        "version_state": state,
        "machine_forwarding": probe.machine_forwarding,
        "saved_machine_count": probe.saved_machine_count,
        "saved_machines": probe.saved_machines,
        "handoff_blocked_reason": handoff_blocked_reason,
        "routing_boundary": "edge_device_and_saved_machine_are_separate",
        "cross_transport_retry": "not_delivered_or_live_proof_only",
    })
}

fn discover_binary() -> Option<PathBuf> {
    // Share one discovery path with the rest of the runtime: it honours
    // HERDR_BIN, Windows `.local/bin/herdr.exe` and the LOCALAPPDATA install.
    crate::workstation::find_herdr_executable()
}

fn run_text(binary: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new(binary);
    command.args(args);
    let output =
        child_process::run_bounded_output(&mut command, PROBE_TIMEOUT, MAX_OUTPUT).ok()??;
    if !output.status.success() || output.truncated {
        return None;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() {
        text = String::from_utf8_lossy(&output.stderr).into_owned();
    }
    Some(text)
}

fn machine_inventory(binary: &Path) -> (Option<usize>, Option<Vec<Value>>) {
    let Some(text) = run_text(binary, &["machine", "list", "--json"]) else {
        return (None, None);
    };
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&text) else {
        return (None, None);
    };
    let projected = project_machine_entries(&entries);
    (Some(projected.len()), Some(projected))
}

fn project_machine_entries(entries: &[Value]) -> Vec<Value> {
    entries
        .iter()
        .map(|entry| {
            json!({
                "id": entry.get("id").cloned().unwrap_or(Value::Null),
                "label": entry.get("label").cloned().unwrap_or(Value::Null),
                "session": entry.get("session").cloned().unwrap_or(Value::Null),
                "enabled": entry.get("enabled").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn extract_semver(text: &str) -> Option<Version> {
    text.split_whitespace()
        .find_map(|token| Version::parse(token.trim_start_matches('v')).ok())
}

fn machine_forwarding_from_help(text: &str) -> bool {
    text.contains("--machine <label-or-id>")
        && text.contains("Run an API command on a saved SSH machine")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_new_server_old_is_restart_pending() {
        let probe = HerdrCliProbe {
            cli_version: Some("herdr 0.9.1".to_owned()),
            machine_forwarding: Some(true),
            saved_machine_count: Some(0),
            saved_machines: Some(vec![]),
        };
        let value = project_runtime(&probe, Some("0.9.0"), 67);
        assert_eq!(value["version_state"], "server_restart_pending");
        assert_eq!(value["handoff_blocked_reason"], "legacy_sender_pane_limit");
    }

    #[test]
    fn unavailable_cli_keeps_capability_unknown() {
        let probe = HerdrCliProbe::default();
        let value = project_runtime(&probe, Some("0.9.0"), 1);
        assert!(value["machine_forwarding"].is_null());
        assert_eq!(value["version_state"], "unknown");
        assert_eq!(
            value["cross_transport_retry"],
            "not_delivered_or_live_proof_only"
        );
    }

    #[test]
    fn older_help_reports_machine_forwarding_false() {
        assert!(!machine_forwarding_from_help(
            "Usage: herdr [options]\n  --remote <target> Attach through SSH"
        ));
    }

    #[test]
    fn current_help_reports_machine_forwarding_true() {
        assert!(machine_forwarding_from_help(
            "Usage: herdr --machine <label-or-id> <command>\n  --machine <label-or-id>  Run an API command on a saved SSH machine"
        ));
    }

    #[test]
    fn saved_machine_projection_redacts_transport_and_credentials() {
        let projected = project_machine_entries(&[json!({
            "id": "machine-1",
            "label": "r5c",
            "target": "user@private-host",
            "session": "default",
            "enabled": true,
            "credential": "must-not-leak"
        })]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0]["id"], "machine-1");
        assert_eq!(projected[0]["label"], "r5c");
        assert_eq!(projected[0]["session"], "default");
        assert!(projected[0].get("target").is_none());
        assert!(projected[0].get("credential").is_none());
    }

    #[test]
    fn older_server_stays_pending_without_claiming_current() {
        let probe = HerdrCliProbe {
            cli_version: Some("herdr 0.9.1".to_owned()),
            machine_forwarding: Some(true),
            saved_machine_count: None,
            saved_machines: None,
        };
        let value = project_runtime(&probe, Some("0.7.0"), 70);
        assert_eq!(value["version_state"], "server_restart_pending");
        assert_eq!(value["handoff_blocked_reason"], "legacy_sender_pane_limit");
    }

    #[cfg(unix)]
    struct HerdrBinEnvGuard {
        root: PathBuf,
        prev_bin: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl HerdrBinEnvGuard {
        fn with_script(tag: &str, script_body: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir().join(format!(
                "herdr-native-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let bin = root.join("herdr");
            std::fs::write(&bin, script_body).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let prev_bin = std::env::var_os("HERDR_BIN");
            unsafe {
                std::env::set_var("HERDR_BIN", &bin);
            }
            Self { root, prev_bin }
        }
    }

    #[cfg(unix)]
    impl Drop for HerdrBinEnvGuard {
        fn drop(&mut self) {
            match &self.prev_bin {
                Some(v) => unsafe { std::env::set_var("HERDR_BIN", v) },
                None => unsafe { std::env::remove_var("HERDR_BIN") },
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_mutating_ssh_failure_unknown_is_never_retryable() {
        let _env = crate::test_env::lock();
        let script = r#"#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  printf '[{"id":"m1","label":"box","session":"default","enabled":true}]\n'
  exit 0
fi
printf 'ssh: connection reset while sending\n' >&2
exit 1
"#;
        let _guard = HerdrBinEnvGuard::with_script("ssh-unknown", script);
        let res = remote_agent_prompt("box", "w1:p1", "hello");
        assert_eq!(res["ok"], json!(false), "{res}");
        assert_eq!(res["code"], json!("remote_tui_unreachable"), "{res}");
        assert_eq!(res["delivery_state"], json!("unknown"), "{res}");
        assert_eq!(res["retryable"], json!(false), "{res}");

        let script_timeout = r#"#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  printf '[{"id":"m1","label":"box","session":"default","enabled":true}]\n'
  exit 0
fi
printf 'Operation timed out\n' >&2
exit 1
"#;
        let _guard2 = HerdrBinEnvGuard::with_script("ssh-timeout", script_timeout);
        let res2 = remote_agent_prompt("box", "w1:p1", "hello");
        assert_eq!(res2["delivery_state"], json!("unknown"), "{res2}");
        assert_eq!(res2["retryable"], json!(false), "{res2}");

        let script_connect = r#"#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  printf '[{"id":"m1","label":"box","session":"default","enabled":true}]\n'
  exit 0
fi
printf 'ssh: connect to host box: Connection refused\n' >&2
exit 1
"#;
        let _guard3 = HerdrBinEnvGuard::with_script("ssh-connect", script_connect);
        let res3 = remote_agent_prompt("box", "w1:p1", "hello");
        assert_eq!(res3["delivery_state"], json!("not_delivered"), "{res3}");
        assert_eq!(res3["retryable"], json!(true), "{res3}");
    }

    #[cfg(unix)]
    #[test]
    fn remote_agent_prompt_inserts_double_dash_before_positional_args() {
        let _env = crate::test_env::lock();
        let root = std::env::temp_dir().join(format!(
            "herdr-native-args-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let args_log = root.join("args.txt");
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  printf '[{{"id":"m1","label":"box","session":"default","enabled":true}}]\n'
  exit 0
fi
printf '%s\n' "$@" > '{}'
printf '{{"ok":true,"result":{{"agent":{{"pane_id":"w1:p1","status":"working"}}}}}}\n'
exit 0
"#,
            args_log.display()
        );
        let _guard = HerdrBinEnvGuard::with_script("prompt-args", &script);
        let res = remote_agent_prompt("box", "w1:p1", "- fix tests");
        assert_eq!(res["ok"], json!(true), "{res}");
        let recorded: Vec<String> = std::fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            recorded,
            vec![
                "--machine=box",
                "agent",
                "prompt",
                "--",
                "w1:p1",
                "- fix tests"
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
