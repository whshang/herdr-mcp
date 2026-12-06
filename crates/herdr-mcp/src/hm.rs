//! `hm` everyday terminal and workstation CLI entrypoint, output contract (H1-0),
//! and local Core read-only verbs (H1-1: `ls`, `get`, `read`, `search`, `schema`, `status`).
//!
//! `hm` is not a second runtime binary. It is a symlink alias
//! (`~/.local/bin/hm -> ~/.config/herdr-mcp/runtime/current/herdr-mcp`) that
//! dispatches on `argv[0]` into a narrow command tree modeled on `hc`.
//!
//! Contract invariants:
//! - Invoking the binary as `herdr-mcp` never enters this module.
//! - Global `--json` is accepted before or after the verb (stopped at `--`);
//!   JSON is the default when stdout is not a TTY, text otherwise.
//! - `--help` / `-h` prints human-readable grouped help by default unless
//!   `--json` is explicitly specified; `hm help` follows the TTY/piped rule.
//! - Local Core read-only verbs reuse `core_terminal` (`list_endpoint_with_all`,
//!   `resolve_single_terminal`, `handle_read`, `handle_search_single`,
//!   `handle_search_endpoint`, `capabilities_json`) and `runtime_adapter`
//!   (`resolve_herdr_core_socket_path`, `HerdrCoreClient`, `herdr_core_methods`,
//!   `herdr_core_explicit_readonly_call`, `RuntimeCapabilities`,
//!   `herdr_core_local_method_refusal`) with zero silent TUI fallback.
//! - All errors reuse the existing `herdr-mcp` tool JSON response shape
//!   (`ok`, `code`, `message`, `delivery_state`, `retryable`,
//!   `fallback_allowed`, plus `next_step`) and map deterministically to exit
//!   codes `0..=5`. `delivery_state == "unknown"` never exits `0`.
//! - Outputs redact secret-like keys and raw socket paths before printing.

use crate::config::Config;
use crate::core_terminal::{self, CORE_BUILTIN_ALIAS, CORE_REF_PREFIX, CoreEndpointConfig};
use crate::paths::RuntimePaths;
use crate::progressive_skills::{CORE_STATUS_METHOD, TERMINAL_LIST_METHOD, TERMINAL_SEARCH_METHOD};
use crate::runtime_adapter::{
    self, EnvOverrides, HC_TERMINAL_READ_DEFAULT_LINES, HC_TERMINAL_READ_DEFAULT_MAX_BYTES,
    HC_TERMINAL_READ_MAX_BYTES, HC_TERMINAL_READ_MAX_LINES, HerdrCoreClient, RuntimeBackend,
    RuntimeBackendSelection, RuntimeCapabilities,
};
use crate::terminal_router::TERMINAL_OVERALL_DEADLINE;
use crate::tmux_terminal::ReadSource;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

const HM_SEARCH_MAX_QUERY_BYTES: usize = 512;
const HM_SEARCH_DEFAULT_MAX_MATCHES: usize = 50;
const HM_SEARCH_MAX_MATCHES: usize = 200;
const HM_SEARCH_DEFAULT_MAX_PANES: usize = 25;
const HM_SEARCH_MAX_PANES: usize = 50;

pub mod exit_code {
    /// Success; valid empty queries and wait checkpoints also exit 0.
    pub const OK: u8 = 0;
    /// Confirmed business failure or target refusal (no target write occurred).
    pub const FAILED: u8 = 1;
    /// Argument, target syntax, schema, or usage error.
    pub const USAGE: u8 = 2;
    /// Permission, safety gate, capability unsupported, or confirmation missing.
    pub const PERMISSION_OR_UNSUPPORTED: u8 = 3;
    /// Delivery unknown, transport interrupted, or deadline exceeded; never auto-retry writes.
    pub const DELIVERY_UNKNOWN_OR_TRANSPORT: u8 = 4;
    /// Local CLI/runtime configuration or active-runtime ownership unavailable.
    pub const RUNTIME_UNAVAILABLE: u8 = 5;
}

/// Returns `true` only when `argv[0]` resolves to the `hm` entrypoint name.
pub fn invoked_as_hm(argv0: Option<&OsStr>) -> bool {
    let Some(raw) = argv0 else {
        return false;
    };
    let Some(name) = Path::new(raw).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case("hm")
            || name.eq_ignore_ascii_case("hm.exe")
            || name.eq_ignore_ascii_case("hm.cmd")
    }
    #[cfg(not(windows))]
    {
        name == "hm"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
}

impl OutputFormat {
    pub fn resolve(explicit_json: bool, stdout_is_tty: bool) -> Self {
        if explicit_json || !stdout_is_tty {
            Self::Json
        } else {
            Self::Text
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandGroupId {
    Terminals,
    Talk,
    NoTerminal,
    More,
}

impl CommandGroupId {
    pub const ALL: [Self; 4] = [Self::Terminals, Self::Talk, Self::NoTerminal, Self::More];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Terminals => "terminals",
            Self::Talk => "talk",
            Self::NoTerminal => "no_terminal",
            Self::More => "more",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Terminals => "Terminals",
            Self::Talk => "Talk to programs",
            Self::NoTerminal => "No terminal",
            Self::More => "More",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    Implemented,
    Planned,
}

impl CommandStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Planned => "planned",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub group: CommandGroupId,
    pub name: &'static str,
    pub alias: Option<&'static str>,
    pub usage: &'static str,
    pub summary: &'static str,
    pub status: CommandStatus,
    pub mutating: bool,
    pub allows_on_device: bool,
}

pub const COMMAND_CATALOG: &[CommandSpec] = &[
    // Terminals
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "run",
        alias: Some("terminal run"),
        usage: "run [--cwd <path>] -- <cmd...>",
        summary: "run a command in a terminal",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "ls",
        alias: Some("terminal ls"),
        usage: "ls [--all] [selector]",
        summary: "list terminals (metadata only; no screen body)",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "get",
        alias: Some("terminal get"),
        usage: "get <target>",
        summary: "show one terminal and its generation",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "attach",
        alias: Some("terminal attach"),
        usage: "attach <target>",
        summary: "attach to a terminal (local or cross-device interactive PTY)",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "read",
        alias: Some("terminal read"),
        usage: "read <target> [--history]",
        summary: "print terminal screen or bounded scrollback",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "search",
        alias: Some("terminal search"),
        usage: "search [selector] <query>",
        summary: "search terminal output (explicit selector for Core/TUI)",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "kill",
        alias: Some("terminal kill"),
        usage: "kill <target> --confirm",
        summary: "end a receipt-owned terminal created by hm/herdr-mcp",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "rm",
        alias: Some("terminal rm"),
        usage: "rm <target> --confirm",
        summary: "remove a receipt-owned terminal created by hm/herdr-mcp",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "label",
        alias: Some("terminal label"),
        usage: "label <target> k=v...",
        summary: "set labels on a receipt-owned terminal",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "keep",
        alias: Some("terminal keep"),
        usage: "keep <target> [--off]",
        summary: "toggle recovery on a receipt-owned terminal",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    // Talk to programs
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "send",
        alias: Some("terminal send"),
        usage: "send <target> <text> [--if idle|working]",
        summary: "send text to a receipt-owned terminal",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "keys",
        alias: Some("terminal keys"),
        usage: "keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
        summary: "press keys with explicit submit/interrupt gates",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "interrupt",
        alias: Some("terminal interrupt"),
        usage: "interrupt <target>",
        summary: "send stop key through the keys interrupt gate",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "wait",
        alias: Some("terminal wait"),
        usage: "wait <target> [--output <text>] [--children]",
        summary: "wait with 20s cap and checkpoint semantics",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "put",
        alias: Some("terminal put"),
        usage: "put <target> <file>",
        summary: "send a file beside a terminal",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "agent",
        alias: None,
        usage: "agent dispatch|inbox ...",
        summary: "dispatch an agent task or read agent inbox",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    // No terminal
    CommandSpec {
        group: CommandGroupId::NoTerminal,
        name: "exec",
        alias: None,
        usage: "exec [--on <device>] -- <cmd...>",
        summary: "run a command without a terminal (non-protected roots only)",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::NoTerminal,
        name: "file",
        alias: None,
        usage: "file read|write|edit [--on <device>] <path>",
        summary: "read, write (stdin), or edit a file through runtime gates",
        status: CommandStatus::Planned,
        mutating: true,
        allows_on_device: true,
    },
    // More
    CommandSpec {
        group: CommandGroupId::More,
        name: "templates",
        alias: Some("terminal templates"),
        usage: "templates",
        summary: "list Core templates (read-only)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "events",
        alias: None,
        usage: "events",
        summary: "follow bounded runtime events with cursor checkpoints",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "schema",
        alias: None,
        usage: "schema [query]",
        summary: "print admitted backend method schema",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "device",
        alias: None,
        usage: "device ls",
        summary: "list enrolled herdr-mcp devices (non-secret inventory)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "machine",
        alias: None,
        usage: "machine ls",
        summary: "list enrolled herdr-mcp devices (no SSH profiles)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "status",
        alias: None,
        usage: "status",
        summary: "show active runtime, backend, generation, and device health",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "doctor",
        alias: None,
        usage: "doctor",
        summary: "diagnose runtime, permissions, and backend admission",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "permissions",
        alias: None,
        usage: "permissions status|verify",
        summary: "inspect/verify permissions (setup stays on herdr-mcp)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "server",
        alias: None,
        usage: "server status",
        summary: "read-only runtime status (lifecycle stays on herdr-mcp)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "update",
        alias: None,
        usage: "update check",
        summary: "check for updates (apply stays on herdr-mcp)",
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "help",
        alias: None,
        usage: "help [command]",
        summary: "show this help or command help",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: false,
    },
];

/// Operational/internal commands intentionally retained on `herdr-mcp` only.
const HERDR_MCP_ONLY_COMMANDS: &[&str] = &[
    "install",
    "reinstall",
    "uninstall",
    "rollback",
    "service",
    "herdr-supervisor",
    "link",
    "tcc-broker",
    "native-host",
    "extension-host",
    "worker",
    "connector",
    "automation",
    "candidate",
    "dev",
    "artifact",
    "browser-page",
    "semantic",
    "continuity",
    "qualification",
    "instance",
    "config",
    "scan",
    "network",
    "webchat",
    "memory",
    "mcp-stdio",
    "lang",
    "profile",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTarget {
    pub device: Option<String>,
    pub local: String,
    pub canonical: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetError {
    pub raw: String,
    pub message: String,
    pub next_step: String,
}

impl ParsedTarget {
    /// Parse and validate a terminal target address together with an optional
    /// `--on <device>` selector.
    ///
    /// Rules (H1-design §2 & §6):
    /// - Local short address: `t7`, `t1b`
    /// - Canonical typed targets: `core:<addr>`, `tui:<w:p>`, `tmux:<pane>`,
    ///   `rex:<session>/<block>`
    /// - Opaque generation-bound refs: `core_ref_v1|*`, `tui_ref_v1|*`,
    ///   `tmux_ref_v1|*`, `rex_ref_v1|*`, `herdr_ref_*`
    /// - Cross-device: `<device>/<target>` or `--on <device> <target>`
    /// - Providing BOTH `--on <device>` and `<device>/<target>` is rejected.
    /// - Bare `w1:p1` is rejected (`tui:w1:p1` is required).
    pub fn parse(raw: &str, on_device: Option<&str>) -> Result<Self, TargetError> {
        let default_next = "Use a local target like 't7', 'core:t7', 'tui:w1:p1', or a cross-device target '<device>/<target>' (or '--on <device> <target>').".to_owned();

        if raw.is_empty() || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(TargetError {
                raw: raw.to_owned(),
                message: format!(
                    "invalid target '{}': target must be non-empty without whitespace or control characters",
                    sanitize_for_message(raw)
                ),
                next_step: default_next,
            });
        }
        if raw.starts_with('-') {
            return Err(TargetError {
                raw: raw.to_owned(),
                message: format!(
                    "invalid target '{}': target cannot start with '-'",
                    sanitize_for_message(raw)
                ),
                next_step: default_next,
            });
        }

        if let Some(device) = on_device {
            validate_device_selector(device).map_err(|reason| TargetError {
                raw: device.to_owned(),
                message: format!(
                    "invalid --on device '{}': {reason}",
                    sanitize_for_message(device)
                ),
                next_step:
                    "Pass an enrolled device_id (dev_...) or unique non-secret device name to --on."
                        .to_owned(),
            })?;
        }

        let (inline_device, local_part) = split_inline_device(raw);
        if let Some(dev) = inline_device {
            if on_device.is_some() {
                return Err(TargetError {
                    raw: raw.to_owned(),
                    message: format!(
                        "conflicting target routing: cannot combine '--on' with explicit device target '{}'",
                        sanitize_for_message(raw)
                    ),
                    next_step:
                        "Specify either '--on <device> <target>' or '<device>/<target>', not both."
                            .to_owned(),
                });
            }
            validate_device_selector(dev).map_err(|reason| TargetError {
                raw: raw.to_owned(),
                message: format!(
                    "invalid target '{}': invalid device prefix '{}': {reason}",
                    sanitize_for_message(raw),
                    sanitize_for_message(dev)
                ),
                next_step: default_next.clone(),
            })?;
        }

        validate_local_target(local_part).map_err(|(reason, custom_next)| TargetError {
            raw: raw.to_owned(),
            message: format!("invalid target '{}': {reason}", sanitize_for_message(raw)),
            next_step: custom_next.unwrap_or(default_next),
        })?;

        let device = inline_device
            .map(str::to_owned)
            .or_else(|| on_device.map(str::to_owned));
        let canonical = match &device {
            Some(dev) => format!("{dev}/{local_part}"),
            None => local_part.to_owned(),
        };
        Ok(Self {
            device,
            local: local_part.to_owned(),
            canonical,
        })
    }
}

fn split_inline_device(raw: &str) -> (Option<&str>, &str) {
    // Opaque refs and `rex:<session>/<block>` own their own `/` if any.
    if is_opaque_ref_prefix(raw) || raw.starts_with("rex:") {
        return (None, raw);
    }
    match raw.split_once('/') {
        Some((device, rest)) => (Some(device), rest),
        None => (None, raw),
    }
}

fn is_opaque_ref_prefix(value: &str) -> bool {
    value.starts_with("core_ref_v1|")
        || value.starts_with("tui_ref_v1|")
        || value.starts_with("tmux_ref_v1|")
        || value.starts_with("rex_ref_v1|")
        || value.starts_with("herdr_ref_")
}

pub fn validate_device_selector(device: &str) -> Result<(), &'static str> {
    if device.is_empty() {
        return Err("device selector must not be empty");
    }
    if device.len() > 128 {
        return Err("device selector exceeds 128 characters");
    }
    if device.contains('/') || device.contains(':') {
        return Err("device selector must not contain '/' or ':'");
    }
    if device
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("device selector must not contain whitespace or control characters");
    }
    let Some(first) = device.chars().next() else {
        return Err("device selector must not be empty");
    };
    if !first.is_ascii_alphanumeric() {
        return Err("device selector must start with an ASCII letter or digit");
    }
    if !device
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err("device selector may only contain ASCII letters, digits, '_', '-', or '.'");
    }
    Ok(())
}

fn validate_local_target(local: &str) -> Result<(), (&'static str, Option<String>)> {
    if local.is_empty() {
        return Err(("terminal address must not be empty", None));
    }
    if local.len() > 512 {
        return Err(("terminal address is too long", None));
    }
    if local
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err((
            "terminal address must not contain whitespace or control characters",
            None,
        ));
    }
    if is_opaque_ref_prefix(local) {
        let rest = if let Some(after) = local.strip_prefix("herdr_ref_") {
            after
        } else {
            local.split_once('|').map(|(_, r)| r).unwrap_or("")
        };
        if rest.is_empty() {
            return Err(("opaque reference payload must not be empty", None));
        }
        return Ok(());
    }
    if let Some(addr) = local.strip_prefix("core:") {
        if addr.is_empty() || addr.contains('/') || addr.contains(':') || !is_short_id(addr) {
            return Err((
                "core target must be 'core:<address>' with an alphanumeric address like 'core:t7'",
                None,
            ));
        }
        return Ok(());
    }
    if let Some(pane) = local.strip_prefix("tui:") {
        if pane.is_empty() || pane.contains('/') {
            return Err(("tui target must be 'tui:<workspace>:<pane>'", None));
        }
        let Some((ws, pn)) = pane.split_once(':') else {
            return Err((
                "tui target must include '<workspace>:<pane>', e.g. 'tui:w1:p1'",
                None,
            ));
        };
        if ws.is_empty()
            || pn.is_empty()
            || pn.contains(':')
            || !is_short_id(ws)
            || !is_short_id(pn)
        {
            return Err((
                "tui target must be 'tui:<workspace>:<pane>', e.g. 'tui:w1:p1'",
                None,
            ));
        }
        return Ok(());
    }
    if let Some(pane) = local.strip_prefix("tmux:") {
        if pane.is_empty() || pane.contains('/') {
            return Err((
                "tmux target must be 'tmux:%<pane>' or 'tmux:<session>:<window>.<pane>'",
                None,
            ));
        }
        return Ok(());
    }
    if let Some(rest) = local.strip_prefix("rex:") {
        let Some((session, block)) = rest.split_once('/') else {
            return Err(("rex target must be 'rex:<session>/<block>'", None));
        };
        if session.is_empty() || block.is_empty() || block.contains('/') {
            return Err(("rex target must be 'rex:<session>/<block>'", None));
        }
        return Ok(());
    }
    if local.contains('/') {
        return Err((
            "unexpected '/' in terminal address (use '<device>/<target>' or 'rex:<session>/<block>')",
            None,
        ));
    }
    if let Some((prefix, suffix)) = local.split_once(':') {
        if prefix.starts_with('w') && suffix.starts_with('p') {
            return Err((
                "bare '<workspace>:<pane>' target is not allowed; specify the 'tui:' namespace",
                Some(format!(
                    "Use 'tui:{}' for a TUI pane or 'core:<terminal>' for a Core terminal.",
                    sanitize_for_message(local)
                )),
            ));
        }
        return Err((
            "unknown target namespace (supported namespaces: 'core:', 'tui:', 'tmux:', 'rex:')",
            None,
        ));
    }
    if !is_short_id(local) {
        return Err((
            "short terminal address must start with an ASCII letter or digit and contain only ASCII letters, digits, '_', '-', or '.'",
            None,
        ));
    }
    Ok(())
}

fn is_short_id(value: &str) -> bool {
    let Some(first) = value.chars().next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

fn sanitize_for_message(raw: &str) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(128)
        .collect()
}

/// Canonical projected response for every `hm` invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct HmResponse {
    pub exit_code: u8,
    pub format: OutputFormat,
    pub payload: Value,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable local Core endpoint context for `hm` read-only verbs (H1-1).
///
/// Reuses the same socket resolution path as `terminal_router::resolve_builtin_core_config`
/// (`config.runtime.herdr_core_socket` -> `HC_SOCKET` -> `<XDG_STATE_HOME|~/.local/state>/herdr-core/<HC_SESSION|default>/<session>.sock`)
/// without mutating config, service state, or falling back to TUI.
#[derive(Debug, Clone)]
pub(crate) struct HmLocalCoreContext {
    pub(crate) core_config: CoreEndpointConfig,
    pub(crate) backend_selection: Option<RuntimeBackendSelection>,
    pub(crate) config_error: Option<String>,
}

impl HmLocalCoreContext {
    pub(crate) fn from_process() -> Self {
        let paths = match RuntimePaths::discover() {
            Ok(paths) => paths,
            Err(error) => {
                return Self {
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                };
            }
        };
        let config = match Config::read_only_for_instance(&paths.config_file, &paths.instance) {
            Ok((cfg, _)) => cfg,
            Err(error) => {
                return Self {
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                };
            }
        };
        let env = match EnvOverrides::from_process() {
            Ok(env) => env,
            Err(error) => {
                return Self {
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                };
            }
        };
        let explicit = config.runtime_backend != RuntimeBackend::Tui
            || config.runtime_herdr_core_socket.is_some();
        let backend_selection =
            runtime_adapter::resolve_backend_selection_with_env(Some(&config), explicit, &env).ok();
        let resolved_socket = if config.runtime_herdr_core_socket.is_some() {
            runtime_adapter::resolve_herdr_core_socket_path(Some(&config), &EnvOverrides::default())
        } else {
            runtime_adapter::resolve_herdr_core_socket_path(Some(&config), &env)
        };
        let core_config = match resolved_socket {
            Ok(socket) => CoreEndpointConfig::Configured(socket),
            Err(reason) => CoreEndpointConfig::Unconfigured(reason),
        };
        Self {
            core_config,
            backend_selection,
            config_error: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_core_socket(socket_path: std::path::PathBuf) -> Self {
        Self {
            core_config: CoreEndpointConfig::Configured(socket_path.clone()),
            backend_selection: Some(RuntimeBackendSelection {
                backend: RuntimeBackend::HerdrCore,
                source: "hm_test",
                herdr_core_socket: Some(socket_path),
            }),
            config_error: None,
        }
    }
}

/// Top-level process entrypoint for `hm`.
pub fn run(args: &[String], stdout_is_tty: bool) -> ExitCode {
    let response = execute(args, stdout_is_tty);
    if !response.stdout.is_empty() {
        print!("{}", response.stdout);
    }
    if !response.stderr.is_empty() {
        eprint!("{}", response.stderr);
    }
    ExitCode::from(response.exit_code)
}

/// Pure, testable execution entrypoint for `hm`.
pub fn execute(args: &[String], stdout_is_tty: bool) -> HmResponse {
    execute_inner(args, stdout_is_tty, None)
}

#[cfg(test)]
pub(crate) fn execute_with_context(
    args: &[String],
    stdout_is_tty: bool,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    execute_inner(args, stdout_is_tty, Some(ctx))
}

fn execute_inner(
    args: &[String],
    stdout_is_tty: bool,
    injected_ctx: Option<&HmLocalCoreContext>,
) -> HmResponse {
    let extracted = match extract_global_flags(args) {
        Ok(flags) => flags,
        Err(err) => {
            let format = OutputFormat::resolve(err.explicit_json, stdout_is_tty);
            let raw = json!({
                "ok": false,
                "code": err.code,
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": err.message,
                "next_step": err.next_step,
            });
            return project_tool_response("hm", err.target.as_deref(), raw, format);
        }
    };

    // `--help` / `-h` flag defaults to human-readable text even when piped,
    // unless `--json` was explicitly passed. `hm help` (verb form) follows the
    // standard TTY/piped rule.
    let help_flag_format = if extracted.explicit_json {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    };
    let standard_format = OutputFormat::resolve(extracted.explicit_json, stdout_is_tty);

    if extracted.help_flag {
        return handle_help(&extracted.positionals, help_flag_format);
    }

    let Some(first) = extracted.positionals.first().map(String::as_str) else {
        return handle_help(&[], standard_format);
    };

    if first == "help" {
        return handle_help(&extracted.positionals[1..], standard_format);
    }

    if first.starts_with('-') {
        let raw = json!({
            "ok": false,
            "code": "invalid_argument",
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!("unknown option '{}'", sanitize_for_message(first)),
            "next_step": "Run 'hm --help' to see supported global options and commands.",
        });
        return project_tool_response("hm", None, raw, standard_format);
    }

    dispatch_verb(
        first,
        &extracted.positionals[1..],
        extracted.on_device.as_deref(),
        standard_format,
        injected_ctx,
    )
}

#[derive(Debug)]
struct GlobalFlags {
    explicit_json: bool,
    help_flag: bool,
    on_device: Option<String>,
    positionals: Vec<String>,
}

#[derive(Debug)]
struct FlagParseError {
    explicit_json: bool,
    code: &'static str,
    target: Option<String>,
    message: String,
    next_step: String,
}

fn extract_global_flags(args: &[String]) -> Result<GlobalFlags, FlagParseError> {
    let mut explicit_json = false;
    let mut help_flag = false;
    let mut on_device: Option<String> = None;
    let mut positionals = Vec::with_capacity(args.len());
    let mut index = 0;

    // Pre-scan `--json` before `--` so even a flag parse error honors `--json`.
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--json" {
            explicit_json = true;
            break;
        }
    }

    let mut seen_json = false;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            positionals.extend(args[index..].iter().cloned());
            break;
        }
        match arg {
            "--json" => {
                if seen_json {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--json' flag".to_owned(),
                        next_step: "Pass '--json' at most once.".to_owned(),
                    });
                }
                seen_json = true;
                index += 1;
            }
            "-h" | "--help" => {
                help_flag = true;
                index += 1;
            }
            "--on" => {
                if on_device.is_some() {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--on' flag".to_owned(),
                        next_step: "Specify '--on <device>' at most once.".to_owned(),
                    });
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "'--on' requires a device id or unique device name".to_owned(),
                        next_step:
                            "Pass an enrolled device id or name, e.g. 'hm --on <device> ls'."
                                .to_owned(),
                    });
                };
                if let Err(reason) = validate_device_selector(value) {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_target",
                        target: Some(value.clone()),
                        message: format!(
                            "invalid --on device '{}': {reason}",
                            sanitize_for_message(value)
                        ),
                        next_step: "Pass an enrolled device_id (dev_...) or unique non-secret device name to --on."
                            .to_owned(),
                    });
                }
                on_device = Some(value.clone());
                index += 2;
            }
            value if value.starts_with("--on=") => {
                if on_device.is_some() {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--on' flag".to_owned(),
                        next_step: "Specify '--on <device>' at most once.".to_owned(),
                    });
                }
                let device = &value["--on=".len()..];
                if let Err(reason) = validate_device_selector(device) {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_target",
                        target: Some(device.to_owned()),
                        message: format!(
                            "invalid --on device '{}': {reason}",
                            sanitize_for_message(device)
                        ),
                        next_step: "Pass an enrolled device_id (dev_...) or unique non-secret device name to --on."
                            .to_owned(),
                    });
                }
                on_device = Some(device.to_owned());
                index += 1;
            }
            _ => {
                positionals.push(args[index].clone());
                index += 1;
            }
        }
    }

    Ok(GlobalFlags {
        explicit_json: seen_json,
        help_flag,
        on_device,
        positionals,
    })
}

fn find_spec(verb: &str) -> Option<&'static CommandSpec> {
    COMMAND_CATALOG.iter().find(|spec| spec.name == verb)
}

fn find_terminal_subverb_spec(subverb: &str) -> Option<&'static CommandSpec> {
    let expected = format!("terminal {subverb}");
    COMMAND_CATALOG
        .iter()
        .find(|spec| spec.alias == Some(expected.as_str()))
}

fn handle_help(topic: &[String], format: OutputFormat) -> HmResponse {
    if topic.is_empty() {
        let payload = help_overview_json();
        return project_tool_response("help", None, payload, format);
    }

    let spec = match topic {
        [verb] => find_spec(verb.as_str()),
        [ns, sub] if ns == "terminal" => find_terminal_subverb_spec(sub.as_str()),
        [verb, _] => {
            // Allow `hm help file read` style lookup on multi-subcommand verbs.
            if matches!(
                verb.as_str(),
                "file" | "agent" | "device" | "machine" | "permissions" | "server" | "update"
            ) {
                find_spec(verb.as_str())
            } else {
                None
            }
        }
        _ => {
            let raw = json!({
                "ok": false,
                "code": "invalid_argument",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": "too many arguments for 'help'",
                "next_step": "Run 'hm --help' or 'hm help <command>'.",
            });
            return project_tool_response("help", None, raw, format);
        }
    };

    let Some(spec) = spec else {
        let name = topic.join(" ");
        return unknown_command_response(&name, format);
    };

    let raw = json!({
        "ok": true,
        "runtime": "hm",
        "message": format!("hm {}: {}", spec.usage, spec.summary),
        "data": {
            "command": spec.name,
            "group": spec.group.id(),
            "group_title": spec.group.title(),
            "alias": spec.alias,
            "usage": format!("hm {}", spec.usage),
            "summary": spec.summary,
            "status": spec.status.as_str(),
            "mutating": spec.mutating,
            "allows_on_device": spec.allows_on_device,
        },
    });
    project_tool_response("help", None, raw, format)
}

fn dispatch_verb(
    verb: &str,
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    injected_ctx: Option<&HmLocalCoreContext>,
) -> HmResponse {
    if verb == "terminal" {
        let Some(subverb) = rest.first().map(String::as_str) else {
            let raw = json!({
                "ok": false,
                "code": "invalid_argument",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": "'hm terminal' requires a subcommand (run, ls, get, attach, read, search, kill, rm, label, keep, send, keys, interrupt, wait, put, templates)",
                "next_step": "Run 'hm --help' to see terminal commands.",
            });
            return project_tool_response("terminal", None, raw, format);
        };
        let Some(spec) = find_terminal_subverb_spec(subverb) else {
            return unknown_command_response(&format!("terminal {subverb}"), format);
        };
        return dispatch_spec(spec, &rest[1..], on_device, format, injected_ctx);
    }

    if let Some(spec) = find_spec(verb) {
        return dispatch_spec(spec, rest, on_device, format, injected_ctx);
    }

    unknown_command_response(verb, format)
}

fn dispatch_spec(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    injected_ctx: Option<&HmLocalCoreContext>,
) -> HmResponse {
    if on_device.is_some() && !spec.allows_on_device {
        let raw = json!({
            "ok": false,
            "code": "invalid_argument",
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!("'--on' is not supported with 'hm {}'", spec.name),
            "next_step": format!("Run 'hm {}' locally without '--on'.", spec.name),
        });
        return project_tool_response(spec.name, on_device, raw, format);
    }

    if spec.status == CommandStatus::Implemented {
        let owned_ctx;
        let ctx = match injected_ctx {
            Some(ctx) => ctx,
            None => {
                owned_ctx = HmLocalCoreContext::from_process();
                &owned_ctx
            }
        };
        return match spec.name {
            "ls" => handle_ls(rest, on_device, format, ctx),
            "get" => handle_get(rest, on_device, format, ctx),
            "read" => handle_read(rest, on_device, format, ctx),
            "search" => handle_search(rest, on_device, format, ctx),
            "schema" => handle_schema(rest, on_device, format, ctx),
            "status" => handle_status(rest, on_device, format, ctx),
            _ => planned_unsupported_response(spec, spec.name, on_device, format),
        };
    }

    dispatch_planned_spec(spec, rest, on_device, format)
}

fn dispatch_planned_spec(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
) -> HmResponse {
    // Validate subcommand groups first so typos produce exit 2 (`unknown_command` / `invalid_argument`).
    match spec.name {
        "file" => {
            return dispatch_subcommand(
                spec,
                rest,
                &["read", "write", "edit"],
                &[],
                on_device,
                format,
            );
        }
        "agent" => {
            let Some(sub) = rest.first().map(String::as_str) else {
                return missing_subcommand_response(spec, &["dispatch", "inbox"], format);
            };
            if sub == "dispatch" {
                let target_arg = first_non_flag_before_dash(&rest[1..]);
                let target =
                    match validate_optional_target("agent dispatch", target_arg, on_device, format)
                    {
                        Ok(target) => target,
                        Err(err_resp) => return err_resp,
                    };
                return planned_unsupported_response(
                    spec,
                    "agent dispatch",
                    target.as_deref(),
                    format,
                );
            }
            if sub == "inbox" {
                return planned_unsupported_response(spec, "agent inbox", on_device, format);
            }
            return unknown_command_response(&format!("agent {sub}"), format);
        }
        "device" => {
            return dispatch_subcommand(spec, rest, &["ls"], &[], on_device, format);
        }
        "machine" => {
            return dispatch_subcommand(spec, rest, &["ls"], &[], on_device, format);
        }
        "permissions" => {
            return dispatch_subcommand(
                spec,
                rest,
                &["status", "verify"],
                &[("setup", "herdr-mcp permissions setup")],
                on_device,
                format,
            );
        }
        "server" => {
            return dispatch_subcommand(
                spec,
                rest,
                &["status"],
                &[
                    ("start", "herdr-mcp service start"),
                    ("stop", "herdr-mcp service stop"),
                    ("restart", "herdr-mcp service restart"),
                ],
                on_device,
                format,
            );
        }
        "update" => {
            return dispatch_subcommand(
                spec,
                rest,
                &["check"],
                &[("apply", "herdr-mcp update apply")],
                on_device,
                format,
            );
        }
        _ => {}
    }

    // Validate target syntax before reporting `unsupported` so invalid target
    // syntax always fails with exit 2 (`invalid_target`).
    let target = if verb_takes_target(spec.name) || spec.name == "ls" {
        let candidate = first_non_flag_before_dash(rest);
        match validate_optional_target(spec.name, candidate, on_device, format) {
            Ok(target) => target,
            Err(err_resp) => return err_resp,
        }
    } else {
        on_device.map(str::to_owned)
    };

    planned_unsupported_response(spec, spec.name, target.as_deref(), format)
}

fn dispatch_subcommand(
    spec: &'static CommandSpec,
    rest: &[String],
    allowed: &[&str],
    herdr_mcp_only: &[(&str, &str)],
    on_device: Option<&str>,
    format: OutputFormat,
) -> HmResponse {
    let Some(sub) = rest.first().map(String::as_str) else {
        return missing_subcommand_response(spec, allowed, format);
    };
    if allowed.contains(&sub) {
        let command = format!("{} {sub}", spec.name);
        return planned_unsupported_response(spec, &command, on_device, format);
    }
    if let Some((_, replacement)) = herdr_mcp_only.iter().find(|(name, _)| *name == sub) {
        let command = format!("{} {sub}", spec.name);
        let raw = json!({
            "ok": false,
            "code": "unsupported",
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!("'{command}' is intentionally kept on 'herdr-mcp' and not exposed on 'hm'"),
            "next_step": format!("Run '{replacement}' instead."),
        });
        return project_tool_response(&command, on_device, raw, format);
    }
    unknown_command_response(&format!("{} {sub}", spec.name), format)
}

fn missing_subcommand_response(
    spec: &'static CommandSpec,
    allowed: &[&str],
    format: OutputFormat,
) -> HmResponse {
    let joined = allowed.join("|");
    let raw = json!({
        "ok": false,
        "code": "invalid_argument",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!("'hm {}' requires a subcommand ({joined})", spec.name),
        "next_step": format!("Run 'hm {} <{joined}>' or 'hm help {}'.", spec.name, spec.name),
    });
    project_tool_response(spec.name, None, raw, format)
}

fn verb_takes_target(name: &str) -> bool {
    matches!(
        name,
        "get"
            | "attach"
            | "read"
            | "kill"
            | "rm"
            | "label"
            | "keep"
            | "send"
            | "keys"
            | "interrupt"
            | "wait"
            | "put"
    )
}

fn first_non_flag_before_dash(args: &[String]) -> Option<&str> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return None;
        }
        if arg.starts_with('-') {
            // Skip known value-taking flags on planned verbs.
            if matches!(arg, "--if" | "--output" | "--cwd") {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        return Some(arg);
    }
    None
}

fn validate_optional_target(
    command: &str,
    candidate: Option<&str>,
    on_device: Option<&str>,
    format: OutputFormat,
) -> Result<Option<String>, HmResponse> {
    let Some(raw_target) = candidate else {
        return Ok(on_device.map(str::to_owned));
    };
    match ParsedTarget::parse(raw_target, on_device) {
        Ok(parsed) => Ok(Some(parsed.canonical)),
        Err(err) => {
            let raw = json!({
                "ok": false,
                "code": "invalid_target",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": err.message,
                "next_step": err.next_step,
            });
            Err(project_tool_response(command, Some(&err.raw), raw, format))
        }
    }
}

fn planned_unsupported_response(
    spec: &'static CommandSpec,
    command: &str,
    target: Option<&str>,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "unsupported",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!("command '{command}' is planned for hm and not yet implemented in this runtime"),
        "next_step": "Run 'hm --help' to inspect planned hm commands, or use 'herdr-mcp --help' for currently available operations.",
        "data": {
            "group": spec.group.id(),
            "status": spec.status.as_str(),
        },
    });
    project_tool_response(command, target, raw, format)
}

fn unknown_command_response(name: &str, format: OutputFormat) -> HmResponse {
    let sanitized = sanitize_for_message(name);
    let is_herdr_mcp_only = HERDR_MCP_ONLY_COMMANDS.contains(&name);
    let (message, next_step) = if is_herdr_mcp_only {
        (
            format!(
                "command '{sanitized}' is not part of the hm surface; lifecycle and administrative commands stay on 'herdr-mcp'"
            ),
            format!("Run 'herdr-mcp {sanitized}' instead, or run 'hm --help' to see hm commands."),
        )
    } else {
        (
            format!("unknown hm command '{sanitized}'"),
            "Run 'hm --help' to see available and planned commands.".to_owned(),
        )
    };
    let raw = json!({
        "ok": false,
        "code": "unknown_command",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": message,
        "next_step": next_step,
    });
    project_tool_response(&sanitized, None, raw, format)
}

// ---------------------------------------------------------------------------
// H1-1: Local Core read-only verbs (`ls`, `get`, `read`, `search`, `schema`, `status`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalCoreTarget {
    /// Local short address (`t7`) or explicit Core target (`core:t7`),
    /// normalized to canonical `core:<address>` while retaining original raw text.
    Target { raw: String, canonical: String },
    /// Generation-bound opaque `core_ref_v1|...` reference validated by
    /// `core_terminal::parse_core_terminal_ref`.
    Ref { raw: String },
}

impl LocalCoreTarget {
    fn raw(&self) -> &str {
        match self {
            Self::Target { raw, .. } | Self::Ref { raw } => raw,
        }
    }

    fn insert_into_params(&self, params: &mut Map<String, Value>) {
        match self {
            Self::Target { canonical, .. } => {
                params.insert("target".to_owned(), json!(canonical));
            }
            Self::Ref { raw } => {
                params.insert("terminal_ref".to_owned(), json!(raw));
            }
        }
    }
}

fn usage_error_response(
    command: &str,
    target: Option<&str>,
    message: impl Into<String>,
    next_step: impl Into<String>,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "invalid_argument",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": message.into(),
        "next_step": next_step.into(),
    });
    project_tool_response(command, target, raw, format)
}

fn cross_device_unsupported_response(
    command: &str,
    target: Option<&str>,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "cross_machine_unsupported",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!(
            "cross-device routing is not yet implemented for 'hm {command}'; local fallback is forbidden"
        ),
        "next_step": "Run against the local Core endpoint without '--on' or '<device>/' (cross-device read arrives in H1-5).",
    });
    project_tool_response(command, target, raw, format)
}

fn non_core_backend_unsupported_response(
    command: &str,
    target: &str,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "unsupported",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!(
            "non-Core target '{}' is not implemented in this local Core read-only slice; no TUI fallback was attempted",
            sanitize_for_message(target)
        ),
        "next_step": "Target a local Core terminal ('t7', 'core:t7', or 'core_ref_v1|...'); TUI/tmux/Rex routing arrives in H1-2.",
    });
    project_tool_response(command, Some(target), raw, format)
}

fn core_socket_from_context<'a>(
    command: &str,
    target: Option<&str>,
    ctx: &'a HmLocalCoreContext,
    format: OutputFormat,
) -> Result<&'a Path, HmResponse> {
    if let Some(error) = ctx.config_error.as_deref() {
        let raw = json!({
            "ok": false,
            "code": "config_invalid",
            "runtime": "core",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!("cannot load local runtime configuration: {error}"),
            "next_step": "Run 'herdr-mcp doctor' to inspect local configuration and active runtime ownership.",
        });
        return Err(project_tool_response(command, target, raw, format));
    }
    match &ctx.core_config {
        CoreEndpointConfig::Configured(path) => Ok(path.as_path()),
        CoreEndpointConfig::Unconfigured(reason) => {
            let raw = json!({
                "ok": false,
                "code": "herdr_core_socket_unconfigured",
                "runtime": "core",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": reason,
                "next_step": "Configure runtime.herdr_core_socket, set HC_SOCKET, or start a local herdr-core session.",
            });
            Err(project_tool_response(command, target, raw, format))
        }
        CoreEndpointConfig::Disabled => {
            let raw = json!({
                "ok": false,
                "code": "endpoint_not_registered",
                "runtime": "core",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": "local Core endpoint is disabled in this context; no TUI fallback was attempted",
            });
            Err(project_tool_response(command, target, raw, format))
        }
    }
}

fn is_non_core_local_target(local: &str) -> bool {
    local.starts_with("tui:")
        || local.starts_with("tmux:")
        || local.starts_with("rex:")
        || local.starts_with("tui_ref_v1|")
        || local.starts_with("tmux_ref_v1|")
        || local.starts_with("rex_ref_v1|")
        || local.starts_with("herdr_ref_")
}

fn parse_local_core_target(
    command: &str,
    raw: &str,
    on_device: Option<&str>,
    format: OutputFormat,
) -> Result<LocalCoreTarget, HmResponse> {
    let parsed = match ParsedTarget::parse(raw, on_device) {
        Ok(parsed) => parsed,
        Err(err) => {
            let raw_err = json!({
                "ok": false,
                "code": "invalid_target",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": err.message,
                "next_step": err.next_step,
            });
            return Err(project_tool_response(
                command,
                Some(&err.raw),
                raw_err,
                format,
            ));
        }
    };
    if parsed.device.is_some() {
        return Err(cross_device_unsupported_response(
            command,
            Some(&parsed.canonical),
            format,
        ));
    }
    if parsed.local.starts_with(CORE_REF_PREFIX) {
        if let Err(err) = core_terminal::parse_core_terminal_ref(&parsed.local) {
            let raw_err = json!({
                "ok": false,
                "code": "invalid_target",
                "runtime": "core",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": err.message,
                "next_step": "Pass a valid 6-segment core_ref_v1|core|<core_id>|<endpoint_generation>|<address>|<created_ms> returned by 'hm ls' or 'hm get'.",
            });
            return Err(project_tool_response(
                command,
                Some(&parsed.local),
                raw_err,
                format,
            ));
        }
        return Ok(LocalCoreTarget::Ref { raw: parsed.local });
    }
    if is_non_core_local_target(&parsed.local) {
        return Err(non_core_backend_unsupported_response(
            command,
            &parsed.local,
            format,
        ));
    }
    let canonical = if parsed.local.starts_with("core:") {
        parsed.local.clone()
    } else {
        format!("core:{}", parsed.local)
    };
    if let Err(err) = core_terminal::parse_core_target(&canonical) {
        let raw_err = json!({
            "ok": false,
            "code": "invalid_target",
            "runtime": "core",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": err.message,
        });
        return Err(project_tool_response(command, Some(raw), raw_err, format));
    }
    Ok(LocalCoreTarget::Target {
        raw: parsed.local,
        canonical,
    })
}

fn parse_usize_flag(
    command: &str,
    flag: &str,
    raw_value: &str,
    min: usize,
    max: usize,
    format: OutputFormat,
) -> Result<usize, HmResponse> {
    match raw_value.parse::<usize>() {
        Ok(value) if (min..=max).contains(&value) => Ok(value),
        _ => Err(usage_error_response(
            command,
            None,
            format!(
                "invalid value '{}' for '{flag}': expected an integer in {min}..={max}",
                sanitize_for_message(raw_value)
            ),
            format!("Pass an integer in {min}..={max} to '{flag}'."),
            format,
        )),
    }
}

fn parse_expected_generation_flag(
    command: &str,
    raw_value: &str,
    format: OutputFormat,
) -> Result<String, HmResponse> {
    let trimmed = raw_value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(usage_error_response(
            command,
            None,
            "invalid '--expected-generation': must be 1..=256 non-whitespace, control-free characters",
            "Pass an endpoint_generation or object_generation returned by 'hm ls' or 'hm get'.",
            format,
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_socket_in_value(value: Value, socket_path: &Path) -> Value {
    let raw_socket = socket_path.to_string_lossy();
    if raw_socket.is_empty() {
        return value;
    }
    sanitize_socket_in_value_str(value, raw_socket.as_ref())
}

fn sanitize_socket_in_value_str(value: Value, raw_socket: &str) -> Value {
    match value {
        Value::String(text) if text.contains(raw_socket) => {
            Value::String(text.replace(raw_socket, "<core-socket>"))
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, sanitize_socket_in_value_str(v, raw_socket)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| sanitize_socket_in_value_str(item, raw_socket))
                .collect(),
        ),
        other => other,
    }
}

/// `hm ls [--all] [selector]` / `hm terminal ls [--all] [selector]`
///
/// Reuses `core_terminal::list_endpoint_with_all` (wrapping
/// `runtime_adapter::herdr_core_explicit_readonly_call` for `CORE_TERMINALS_LIST_METHOD`)
/// and `CoreTerminalRecord::to_list_json` to return metadata only (no screen body/preview).
fn handle_ls(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut show_all = false;
    let mut selector: Option<String> = None;
    let mut index = 0usize;
    let mut after_double_dash = false;
    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg == "--all" {
            if show_all {
                return usage_error_response(
                    "ls",
                    on_device,
                    "duplicate '--all' flag",
                    "Pass '--all' at most once.",
                    format,
                );
            }
            show_all = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return usage_error_response(
                "ls",
                on_device,
                format!("unknown option '{}' for 'hm ls'", sanitize_for_message(arg)),
                "Usage: hm ls [--all] [selector]",
                format,
            );
        }
        if selector.is_some() {
            return usage_error_response(
                "ls",
                on_device,
                "too many positional arguments for 'hm ls'",
                "Usage: hm ls [--all] [selector]",
                format,
            );
        }
        selector = Some(arg.to_owned());
        index += 1;
    }

    let target_display = match selector.as_deref() {
        None => {
            if let Some(dev) = on_device {
                return cross_device_unsupported_response("ls", Some(dev), format);
            }
            CORE_BUILTIN_ALIAS.to_owned()
        }
        Some(raw_sel) => {
            let parsed = match ParsedTarget::parse(raw_sel, on_device) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let raw_err = json!({
                        "ok": false,
                        "code": "invalid_target",
                        "runtime": "hm",
                        "delivery_state": "not_delivered",
                        "retryable": false,
                        "fallback_allowed": false,
                        "message": err.message,
                        "next_step": err.next_step,
                    });
                    return project_tool_response("ls", Some(&err.raw), raw_err, format);
                }
            };
            if parsed.device.is_some() {
                return cross_device_unsupported_response("ls", Some(&parsed.canonical), format);
            }
            if parsed.local == CORE_BUILTIN_ALIAS {
                CORE_BUILTIN_ALIAS.to_owned()
            } else if matches!(parsed.local.as_str(), "tui" | "tmux" | "rex")
                || is_non_core_local_target(&parsed.local)
            {
                return non_core_backend_unsupported_response("ls", &parsed.local, format);
            } else {
                let raw_err = json!({
                    "ok": false,
                    "code": "endpoint_not_registered",
                    "runtime": "hm",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": format!(
                        "unknown endpoint selector '{}': only local '{}' is available in this slice (no TUI fallback)",
                        sanitize_for_message(&parsed.local),
                        CORE_BUILTIN_ALIAS
                    ),
                    "next_step": "Run 'hm ls' or 'hm ls core' to list local Core terminals.",
                });
                return project_tool_response("ls", Some(&parsed.local), raw_err, format);
            }
        }
    };

    let socket_path = match core_socket_from_context("ls", Some(&target_display), ctx, format) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let all_param = show_all.then_some(true);
    let listed = match core_terminal::list_endpoint_with_all(socket_path, all_param, deadline) {
        Ok(listed) => listed,
        Err(err) => {
            let raw = sanitize_socket_in_value(err.into_json(TERMINAL_LIST_METHOD), socket_path);
            return project_tool_response("ls", Some(&target_display), raw, format);
        }
    };

    let terminals: Vec<Value> = listed
        .terminals
        .iter()
        .map(|record| record.to_list_json(&listed.info))
        .collect();
    let count = terminals.len();
    let raw = json!({
        "ok": true,
        "runtime": "core",
        "fallback_allowed": false,
        "endpoint_identity": listed.info.endpoint_identity,
        "endpoint_generation": listed.info.endpoint_generation,
        "core_name": listed.info.core_name,
        "core_version": listed.info.version,
        "protocol_generation": listed.info.protocol_generation,
        "all": show_all,
        "terminals": terminals,
        "count": count,
        "total_count": listed.total_count,
        "truncated": listed.truncated,
        "hidden_finished": listed.hidden_finished,
        "metadata_only": true,
        "capabilities": core_terminal::capabilities_json(),
    });
    project_tool_response("ls", Some(&target_display), raw, format)
}

/// `hm get <target> [--expected-generation <gen>]` / `hm terminal get <target>`
///
/// Reuses `core_terminal::resolve_single_terminal` (enforcing `core_ref_v1`
/// generation checks, stale ref refusal, and Core restart re-resolution).
fn handle_get(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut raw_target: Option<String> = None;
    let mut expected_generation: Option<String> = None;
    let mut index = 0usize;
    let mut after_double_dash = false;
    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg == "--expected-generation" {
            if expected_generation.is_some() {
                return usage_error_response(
                    "get",
                    on_device,
                    "duplicate '--expected-generation' flag",
                    "Pass '--expected-generation' at most once.",
                    format,
                );
            }
            let Some(val) = rest.get(index + 1) else {
                return usage_error_response(
                    "get",
                    on_device,
                    "'--expected-generation' requires a value",
                    "Usage: hm get <target> [--expected-generation <generation>]",
                    format,
                );
            };
            match parse_expected_generation_flag("get", val, format) {
                Ok(parsed) => expected_generation = Some(parsed),
                Err(resp) => return resp,
            }
            index += 2;
            continue;
        }
        if !after_double_dash && let Some(val) = arg.strip_prefix("--expected-generation=") {
            if expected_generation.is_some() {
                return usage_error_response(
                    "get",
                    on_device,
                    "duplicate '--expected-generation' flag",
                    "Pass '--expected-generation' at most once.",
                    format,
                );
            }
            match parse_expected_generation_flag("get", val, format) {
                Ok(parsed) => expected_generation = Some(parsed),
                Err(resp) => return resp,
            }
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return usage_error_response(
                "get",
                on_device,
                format!(
                    "unknown option '{}' for 'hm get'",
                    sanitize_for_message(arg)
                ),
                "Usage: hm get <target> [--expected-generation <generation>]",
                format,
            );
        }
        if raw_target.is_some() {
            return usage_error_response(
                "get",
                on_device,
                "too many positional arguments for 'hm get'",
                "Usage: hm get <target> [--expected-generation <generation>]",
                format,
            );
        }
        raw_target = Some(arg.to_owned());
        index += 1;
    }

    let Some(raw_target) = raw_target else {
        if let Some(dev) = on_device {
            return cross_device_unsupported_response("get", Some(dev), format);
        }
        return usage_error_response(
            "get",
            None,
            "'hm get' requires a terminal target",
            "Usage: hm get <target> (e.g. 'hm get t7', 'hm get core:t7', or 'hm get <terminal_ref>')",
            format,
        );
    };

    let target = match parse_local_core_target("get", &raw_target, on_device, format) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    let socket_path = match core_socket_from_context("get", Some(target.raw()), ctx, format) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let resolved = match core_terminal::resolve_single_terminal(socket_path, &params, deadline) {
        Ok(resolved) => resolved,
        Err(err) => {
            let raw = sanitize_socket_in_value(
                err.into_json(crate::progressive_skills::CORE_TERMINALS_GET_METHOD),
                socket_path,
            );
            return project_tool_response("get", Some(target.raw()), raw, format);
        }
    };

    let mut projected = resolved.record.to_list_json(&resolved.info);
    if let Some(obj) = projected.as_object_mut() {
        obj.insert("ok".to_owned(), json!(true));
        obj.insert("fallback_allowed".to_owned(), json!(false));
        obj.insert(
            "object_generation".to_owned(),
            json!(
                resolved
                    .record
                    .object_generation(&resolved.info.endpoint_identity)
            ),
        );
        obj.insert(
            "endpoint_generation_changed".to_owned(),
            json!(resolved.endpoint_generation_changed),
        );
        obj.insert(
            "previous_endpoint_generation".to_owned(),
            json!(resolved.previous_endpoint_generation),
        );
    }
    project_tool_response("get", Some(target.raw()), projected, format)
}

/// `hm read <target> [--history] [--lines <n>] [--max-bytes <n>] [--expected-generation <gen>]`
/// / `hm terminal read ...`
///
/// Reuses `core_terminal::handle_read` directly.
fn handle_read(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut raw_target: Option<String> = None;
    let mut history = false;
    let mut lines: Option<usize> = None;
    let mut max_bytes: Option<usize> = None;
    let mut expected_generation: Option<String> = None;
    let mut index = 0usize;
    let mut after_double_dash = false;

    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash {
            match arg {
                "--history" => {
                    if history {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--history' flag",
                            "Pass '--history' at most once.",
                            format,
                        );
                    }
                    history = true;
                    index += 1;
                    continue;
                }
                "--lines" => {
                    if lines.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--lines' flag",
                            "Pass '--lines' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "read",
                            on_device,
                            "'--lines' requires an integer value",
                            "Usage: hm read <target> [--history] [--lines <n>] [--max-bytes <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "read",
                        "--lines",
                        val,
                        1,
                        HC_TERMINAL_READ_MAX_LINES as usize,
                        format,
                    ) {
                        Ok(parsed) => lines = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--lines=") => {
                    if lines.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--lines' flag",
                            "Pass '--lines' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "read",
                        "--lines",
                        &value["--lines=".len()..],
                        1,
                        HC_TERMINAL_READ_MAX_LINES as usize,
                        format,
                    ) {
                        Ok(parsed) => lines = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--max-bytes" => {
                    if max_bytes.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--max-bytes' flag",
                            "Pass '--max-bytes' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "read",
                            on_device,
                            "'--max-bytes' requires an integer value",
                            "Usage: hm read <target> [--history] [--lines <n>] [--max-bytes <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "read",
                        "--max-bytes",
                        val,
                        1,
                        HC_TERMINAL_READ_MAX_BYTES,
                        format,
                    ) {
                        Ok(parsed) => max_bytes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--max-bytes=") => {
                    if max_bytes.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--max-bytes' flag",
                            "Pass '--max-bytes' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "read",
                        "--max-bytes",
                        &value["--max-bytes=".len()..],
                        1,
                        HC_TERMINAL_READ_MAX_BYTES,
                        format,
                    ) {
                        Ok(parsed) => max_bytes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--expected-generation" => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "read",
                            on_device,
                            "'--expected-generation' requires a value",
                            "Usage: hm read <target> [--history] [--expected-generation <gen>]",
                            format,
                        );
                    };
                    match parse_expected_generation_flag("read", val, format) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--expected-generation=") => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    match parse_expected_generation_flag(
                        "read",
                        &value["--expected-generation=".len()..],
                        format,
                    ) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return usage_error_response(
                        "read",
                        on_device,
                        format!(
                            "unknown option '{}' for 'hm read'",
                            sanitize_for_message(other)
                        ),
                        "Usage: hm read <target> [--history] [--lines <n>] [--max-bytes <n>] [--expected-generation <gen>]",
                        format,
                    );
                }
                _ => {}
            }
        }
        if raw_target.is_some() {
            return usage_error_response(
                "read",
                on_device,
                "too many positional arguments for 'hm read'",
                "Usage: hm read <target> [--history]",
                format,
            );
        }
        raw_target = Some(arg.to_owned());
        index += 1;
    }

    let Some(raw_target) = raw_target else {
        if let Some(dev) = on_device {
            return cross_device_unsupported_response("read", Some(dev), format);
        }
        return usage_error_response(
            "read",
            None,
            "'hm read' requires a terminal target",
            "Usage: hm read <target> [--history] (e.g. 'hm read t7' or 'hm read core:t7')",
            format,
        );
    };

    let target = match parse_local_core_target("read", &raw_target, on_device, format) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    let socket_path = match core_socket_from_context("read", Some(target.raw()), ctx, format) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    let source = if history {
        ReadSource::History
    } else {
        ReadSource::Visible
    };
    let lines = lines.unwrap_or(HC_TERMINAL_READ_DEFAULT_LINES as usize);
    let max_bytes = max_bytes.unwrap_or(HC_TERMINAL_READ_DEFAULT_MAX_BYTES);
    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;

    let raw = core_terminal::handle_read(
        &ctx.core_config,
        &params,
        source,
        lines,
        max_bytes,
        deadline,
    );
    let sanitized = sanitize_socket_in_value(raw, socket_path);
    project_tool_response("read", Some(target.raw()), sanitized, format)
}

/// `hm search [selector] <query> [--history] [--case-sensitive] [--lines <n>] [--max-bytes <n>] [--max-matches <n>] [--max-panes <n>] [--expected-generation <gen>]`
/// / `hm terminal search ...`
///
/// Enforces B1 G6 / H1-design §2: bare `hm search <query>` never implicitly
/// searches Core or TUI; explicit `core`, `t7`, `core:t7`, or `core_ref_v1|...`
/// routes through `core_terminal::handle_search_endpoint` / `handle_search_single`.
fn handle_search(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut positionals: Vec<String> = Vec::new();
    let mut history = false;
    let mut case_sensitive = false;
    let mut lines: Option<usize> = None;
    let mut max_bytes: Option<usize> = None;
    let mut max_matches: Option<usize> = None;
    let mut max_panes: Option<usize> = None;
    let mut expected_generation: Option<String> = None;
    let mut index = 0usize;
    let mut after_double_dash = false;

    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash {
            match arg {
                "--history" => {
                    if history {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--history' flag",
                            "Pass '--history' at most once.",
                            format,
                        );
                    }
                    history = true;
                    index += 1;
                    continue;
                }
                "--case-sensitive" => {
                    if case_sensitive {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--case-sensitive' flag",
                            "Pass '--case-sensitive' at most once.",
                            format,
                        );
                    }
                    case_sensitive = true;
                    index += 1;
                    continue;
                }
                "--lines" => {
                    if lines.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--lines' flag",
                            "Pass '--lines' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--lines' requires an integer value",
                            "Usage: hm search <selector> <query> [--history] [--lines <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "search",
                        "--lines",
                        val,
                        1,
                        HC_TERMINAL_READ_MAX_LINES as usize,
                        format,
                    ) {
                        Ok(parsed) => lines = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--lines=") => {
                    if lines.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--lines' flag",
                            "Pass '--lines' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "search",
                        "--lines",
                        &value["--lines=".len()..],
                        1,
                        HC_TERMINAL_READ_MAX_LINES as usize,
                        format,
                    ) {
                        Ok(parsed) => lines = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--max-bytes" => {
                    if max_bytes.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-bytes' flag",
                            "Pass '--max-bytes' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--max-bytes' requires an integer value",
                            "Usage: hm search <selector> <query> [--max-bytes <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "search",
                        "--max-bytes",
                        val,
                        1,
                        HC_TERMINAL_READ_MAX_BYTES,
                        format,
                    ) {
                        Ok(parsed) => max_bytes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--max-bytes=") => {
                    if max_bytes.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-bytes' flag",
                            "Pass '--max-bytes' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "search",
                        "--max-bytes",
                        &value["--max-bytes=".len()..],
                        1,
                        HC_TERMINAL_READ_MAX_BYTES,
                        format,
                    ) {
                        Ok(parsed) => max_bytes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--max-matches" => {
                    if max_matches.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-matches' flag",
                            "Pass '--max-matches' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--max-matches' requires an integer value",
                            "Usage: hm search <selector> <query> [--max-matches <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "search",
                        "--max-matches",
                        val,
                        1,
                        HM_SEARCH_MAX_MATCHES,
                        format,
                    ) {
                        Ok(parsed) => max_matches = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--max-matches=") => {
                    if max_matches.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-matches' flag",
                            "Pass '--max-matches' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "search",
                        "--max-matches",
                        &value["--max-matches=".len()..],
                        1,
                        HM_SEARCH_MAX_MATCHES,
                        format,
                    ) {
                        Ok(parsed) => max_matches = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--max-panes" => {
                    if max_panes.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-panes' flag",
                            "Pass '--max-panes' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--max-panes' requires an integer value",
                            "Usage: hm search <selector> <query> [--max-panes <n>]",
                            format,
                        );
                    };
                    match parse_usize_flag(
                        "search",
                        "--max-panes",
                        val,
                        1,
                        HM_SEARCH_MAX_PANES,
                        format,
                    ) {
                        Ok(parsed) => max_panes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--max-panes=") => {
                    if max_panes.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--max-panes' flag",
                            "Pass '--max-panes' at most once.",
                            format,
                        );
                    }
                    match parse_usize_flag(
                        "search",
                        "--max-panes",
                        &value["--max-panes=".len()..],
                        1,
                        HM_SEARCH_MAX_PANES,
                        format,
                    ) {
                        Ok(parsed) => max_panes = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--expected-generation" => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--expected-generation' requires a value",
                            "Usage: hm search <target> <query> [--expected-generation <gen>]",
                            format,
                        );
                    };
                    match parse_expected_generation_flag("search", val, format) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--expected-generation=") => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    match parse_expected_generation_flag(
                        "search",
                        &value["--expected-generation=".len()..],
                        format,
                    ) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return usage_error_response(
                        "search",
                        on_device,
                        format!(
                            "unknown option '{}' for 'hm search'",
                            sanitize_for_message(other)
                        ),
                        "Usage: hm search [selector] <query> [--history] [--case-sensitive]",
                        format,
                    );
                }
                _ => {}
            }
        }
        positionals.push(arg.to_owned());
        index += 1;
    }

    let (selector_raw, query) = match positionals.as_slice() {
        [] => {
            if let Some(dev) = on_device {
                return cross_device_unsupported_response("search", Some(dev), format);
            }
            return usage_error_response(
                "search",
                None,
                "'hm search' requires a selector and query",
                "Usage: hm search <core|t7|core:t7|terminal_ref> <query>",
                format,
            );
        }
        [bare_query] => {
            if let Some(dev) = on_device {
                return cross_device_unsupported_response("search", Some(dev), format);
            }
            if bare_query.is_empty() || bare_query.len() > HM_SEARCH_MAX_QUERY_BYTES {
                return usage_error_response(
                    "search",
                    None,
                    format!("search query must be 1..={HM_SEARCH_MAX_QUERY_BYTES} bytes"),
                    "Usage: hm search <core|t7|core:t7> <query>",
                    format,
                );
            }
            // Per B1 G6 & H1-design §2: bare `search` only searches registered
            // tmux/Rex endpoints (H1-2) and NEVER implicitly searches Core or TUI.
            let raw = json!({
                "ok": false,
                "code": "unsupported",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": "bare 'hm search <query>' only searches registered tmux/Rex endpoints (planned for H1-2) and never implicitly searches Core or TUI",
                "next_step": "Pass an explicit Core selector, e.g. 'hm search core <query>' or 'hm search core:t7 <query>'.",
            });
            return project_tool_response("search", None, raw, format);
        }
        [selector, query] => (selector.as_str(), query.as_str()),
        _ => {
            return usage_error_response(
                "search",
                on_device,
                "too many positional arguments for 'hm search'",
                "Usage: hm search <selector> <query>",
                format,
            );
        }
    };

    if query.is_empty() || query.len() > HM_SEARCH_MAX_QUERY_BYTES || query.contains('\0') {
        return usage_error_response(
            "search",
            Some(selector_raw),
            format!("search query must be 1..={HM_SEARCH_MAX_QUERY_BYTES} bytes without NUL bytes"),
            "Pass a non-empty literal search query.",
            format,
        );
    }

    let source = if history {
        ReadSource::History
    } else {
        ReadSource::Visible
    };
    let lines = lines.unwrap_or(HC_TERMINAL_READ_DEFAULT_LINES as usize);
    let max_bytes = max_bytes.unwrap_or(HC_TERMINAL_READ_DEFAULT_MAX_BYTES);
    let max_matches = max_matches.unwrap_or(HM_SEARCH_DEFAULT_MAX_MATCHES);
    let max_panes = max_panes.unwrap_or(HM_SEARCH_DEFAULT_MAX_PANES);
    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;

    if selector_raw == CORE_BUILTIN_ALIAS {
        if let Some(dev) = on_device {
            return cross_device_unsupported_response("search", Some(dev), format);
        }
        if expected_generation.is_some() {
            return usage_error_response(
                "search",
                Some(CORE_BUILTIN_ALIAS),
                "'--expected-generation' is only supported for single-terminal search targets, not endpoint-wide 'core'",
                "Pass a specific target like 'hm search core:t7 <query> --expected-generation <gen>'.",
                format,
            );
        }
        let socket_path =
            match core_socket_from_context("search", Some(CORE_BUILTIN_ALIAS), ctx, format) {
                Ok(path) => path,
                Err(resp) => return resp,
            };
        let raw = core_terminal::handle_search_endpoint(
            &ctx.core_config,
            query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            max_panes,
            deadline,
            None,
        );
        let raw = promote_search_capability_refusal(raw);
        let sanitized = sanitize_socket_in_value(raw, socket_path);
        return project_tool_response("search", Some(CORE_BUILTIN_ALIAS), sanitized, format);
    }

    if matches!(selector_raw, "tui" | "tmux" | "rex") {
        if let Some(dev) = on_device {
            return cross_device_unsupported_response(
                "search",
                Some(&format!("{dev}/{selector_raw}")),
                format,
            );
        }
        return non_core_backend_unsupported_response("search", selector_raw, format);
    }

    let target = match parse_local_core_target("search", selector_raw, on_device, format) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    let socket_path = match core_socket_from_context("search", Some(target.raw()), ctx, format) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    let raw = core_terminal::handle_search_single(
        &ctx.core_config,
        &params,
        query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        deadline,
    );
    let raw = promote_search_capability_refusal(raw);
    let sanitized = sanitize_socket_in_value(raw, socket_path);
    project_tool_response("search", Some(target.raw()), sanitized, format)
}

/// When a Core search read zero panes solely because the Core endpoint refused
/// `terminal.read` with `runtime_capability_unsupported`, surface that refusal
/// directly as a fail-closed capability error (exit 3) instead of an empty ok.
fn promote_search_capability_refusal(raw: Value) -> Value {
    let all_cap_unsupported = raw.get("ok").and_then(Value::as_bool) == Some(true)
        && raw.get("searched_panes").and_then(Value::as_u64) == Some(0)
        && raw
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| {
                !errors.is_empty()
                    && errors.iter().all(|entry| {
                        entry.get("code").and_then(Value::as_str)
                            == Some("runtime_capability_unsupported")
                    })
            });
    if !all_cap_unsupported {
        return raw;
    }
    let message = raw
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|entry| entry.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("herdr-core hello.methods did not advertise 'terminal.read'")
        .to_owned();
    let endpoint_identity = raw.get("endpoint_identity").cloned().unwrap_or(Value::Null);
    let object_generation = raw.get("object_generation").cloned().unwrap_or(Value::Null);
    json!({
        "ok": false,
        "code": "runtime_capability_unsupported",
        "method": TERMINAL_SEARCH_METHOD,
        "runtime": "core",
        "endpoint_identity": endpoint_identity,
        "object_generation": object_generation,
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": message,
    })
}

/// `hm schema [query]`
///
/// Reuses `runtime_adapter::herdr_core_methods`, `RuntimeCapabilities::from_herdr_core_methods`,
/// `runtime_adapter::herdr_core_local_method_refusal`, and `core_terminal::capabilities_json`
/// to return an admitted backend projection (never blindly mirroring `hello.methods`).
fn handle_schema(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    if let Some(dev) = on_device {
        return cross_device_unsupported_response("schema", Some(dev), format);
    }

    let mut query: Option<String> = None;
    let mut index = 0usize;
    let mut after_double_dash = false;
    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg == "--query" {
            if query.is_some() {
                return usage_error_response(
                    "schema",
                    None,
                    "duplicate query argument for 'hm schema'",
                    "Usage: hm schema [query]",
                    format,
                );
            }
            let Some(val) = rest.get(index + 1) else {
                return usage_error_response(
                    "schema",
                    None,
                    "'--query' requires a filter string",
                    "Usage: hm schema [--query <filter>]",
                    format,
                );
            };
            query = Some(val.clone());
            index += 2;
            continue;
        }
        if !after_double_dash && let Some(val) = arg.strip_prefix("--query=") {
            if query.is_some() {
                return usage_error_response(
                    "schema",
                    None,
                    "duplicate query argument for 'hm schema'",
                    "Usage: hm schema [query]",
                    format,
                );
            }
            query = Some(val.to_owned());
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return usage_error_response(
                "schema",
                None,
                format!(
                    "unknown option '{}' for 'hm schema'",
                    sanitize_for_message(arg)
                ),
                "Usage: hm schema [query]",
                format,
            );
        }
        if query.is_some() {
            return usage_error_response(
                "schema",
                None,
                "too many positional arguments for 'hm schema'",
                "Usage: hm schema [query]",
                format,
            );
        }
        query = Some(arg.to_owned());
        index += 1;
    }

    let socket_path =
        match core_socket_from_context("schema", Some(CORE_BUILTIN_ALIAS), ctx, format) {
            Ok(path) => path,
            Err(resp) => return resp,
        };

    let query_str = query.as_deref().unwrap_or("");
    let client = HerdrCoreClient::new(socket_path);
    let mut raw = runtime_adapter::herdr_core_methods(&client, query_str);
    raw = sanitize_socket_in_value(raw, socket_path);

    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        return project_tool_response("schema", Some(CORE_BUILTIN_ALIAS), raw, format);
    }

    // Reconstruct the negotiated Core hello method set (when unfiltered) or
    // compute admitted local refusal reasons and terminal capability projection.
    let mut hello_methods = BTreeSet::new();
    if let Some(methods) = raw.get_mut("methods").and_then(Value::as_array_mut) {
        for entry in methods.iter_mut() {
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let method_name = entry
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if source == "herdr_core_hello" {
                hello_methods.insert(method_name.clone());
                if entry.get("forwardable").and_then(Value::as_bool) == Some(false)
                    && let Some(obj) = entry.as_object_mut()
                {
                    obj.insert(
                        "refusal_reason".to_owned(),
                        json!("not on herdr_call read-only forwarding allowlist"),
                    );
                }
            } else if let Some((capability, reason)) =
                runtime_adapter::herdr_core_local_method_refusal(&method_name)
                && let Some(obj) = entry.as_object_mut()
            {
                obj.insert("status".to_owned(), json!("unsupported"));
                obj.insert("required_capability".to_owned(), json!(capability));
                obj.insert("refusal_reason".to_owned(), json!(reason));
            }
        }
    }

    let endpoint_identity = raw
        .get("herdr_core")
        .and_then(|v| v.get("core_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let endpoint_generation = raw
        .get("herdr_core")
        .and_then(|v| v.get("target_ref"))
        .cloned()
        .unwrap_or(Value::Null);

    let capabilities = if query_str.is_empty() {
        Some(RuntimeCapabilities::from_herdr_core_methods(&hello_methods).as_json())
    } else {
        None
    };

    if let Some(obj) = raw.as_object_mut() {
        obj.insert("runtime".to_owned(), json!("herdr-core"));
        obj.insert("fallback_allowed".to_owned(), json!(false));
        obj.insert("endpoint_identity".to_owned(), endpoint_identity);
        obj.insert("endpoint_generation".to_owned(), endpoint_generation);
        obj.insert("query".to_owned(), json!(query_str));
        obj.insert(
            "terminal_capabilities".to_owned(),
            core_terminal::capabilities_json(),
        );
        if let Some(caps) = capabilities {
            obj.insert("runtime_capabilities".to_owned(), caps);
        }
    }

    project_tool_response("schema", Some(CORE_BUILTIN_ALIAS), raw, format)
}

/// `hm status`
///
/// Reuses `runtime_adapter::herdr_core_explicit_readonly_call(..., CORE_STATUS_METHOD, ...)`
/// (enforcing peer UID/PID, gen-1 `hello`, and `server.status` capability admission).
/// Never reports unknown subsystems (e.g. Link health) as `ready`.
fn handle_status(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    if let Some(dev) = on_device {
        return cross_device_unsupported_response("status", Some(dev), format);
    }
    if let Some(unexpected) = rest.first() {
        return usage_error_response(
            "status",
            None,
            format!(
                "unexpected argument '{}' for 'hm status'",
                sanitize_for_message(unexpected)
            ),
            "Usage: hm status [--json]",
            format,
        );
    }

    let socket_path =
        match core_socket_from_context("status", Some(CORE_BUILTIN_ALIAS), ctx, format) {
            Ok(path) => path,
            Err(resp) => return resp,
        };

    let selection = RuntimeBackendSelection {
        backend: RuntimeBackend::HerdrCore,
        source: ctx
            .backend_selection
            .as_ref()
            .map(|sel| sel.source)
            .unwrap_or("hm_local_core"),
        herdr_core_socket: Some(socket_path.to_path_buf()),
    };
    let mut raw = runtime_adapter::herdr_core_explicit_readonly_call(
        &selection,
        None,
        CORE_STATUS_METHOD,
        &json!({}),
    );
    raw = sanitize_socket_in_value(raw, socket_path);

    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        return project_tool_response("status", Some(CORE_BUILTIN_ALIAS), raw, format);
    }

    // Strip raw socket path from `core` metadata so neither JSON nor text leaks it.
    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }

    let endpoint_identity = raw
        .get("core")
        .and_then(|v| v.get("core_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let endpoint_generation = raw
        .get("core")
        .and_then(|v| v.get("target_ref"))
        .cloned()
        .unwrap_or(Value::Null);

    let configured_backend = match ctx.backend_selection.as_ref() {
        Some(sel) => json!({
            "selected": sel.backend.as_str(),
            "source": sel.source,
            "fallback_allowed": false,
        }),
        None => json!({
            "selected": "unknown",
            "source": "unobserved",
            "fallback_allowed": false,
        }),
    };

    if let Some(obj) = raw.as_object_mut() {
        obj.insert("endpoint_identity".to_owned(), endpoint_identity);
        obj.insert("endpoint_generation".to_owned(), endpoint_generation);
        obj.insert("core_status".to_owned(), json!("reachable"));
        obj.insert("configured_backend".to_owned(), configured_backend);
        // Never report unprobed subsystems as ready (H1-design §4).
        obj.insert("link_health".to_owned(), json!("unknown"));
        obj.insert("ready".to_owned(), json!(false));
        obj.insert(
            "readiness_note".to_owned(),
            json!("local Core endpoint responded; Link/device/permission state is unknown in this local Core status check"),
        );
    }

    project_tool_response("status", Some(CORE_BUILTIN_ALIAS), raw, format)
}

/// Project any `herdr-mcp` tool JSON response into the uniform `hm` output
/// contract, compute its deterministic exit code, and render text or JSON.
///
/// Reuses the existing tool JSON shape (`ok`, `code`, `message`,
/// `delivery_state`, `retryable`, `fallback_allowed`, `runtime`/`runtime_backend`,
/// `endpoint_identity`, `object_generation`, `next_step`) rather than defining
/// a parallel error schema.
pub fn project_tool_response(
    command: &str,
    target: Option<&str>,
    raw: Value,
    format: OutputFormat,
) -> HmResponse {
    let payload = normalize_payload(command, target, raw);
    let exit_code = exit_code_for_payload(&payload);
    let (stdout, stderr) = render_payload(&payload, format);
    HmResponse {
        exit_code,
        format,
        payload,
        stdout,
        stderr,
    }
}

fn normalize_payload(command: &str, target: Option<&str>, raw: Value) -> Value {
    let redacted = redact_value(raw);
    let mut source = match redacted {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("ok".to_owned(), Value::Bool(false));
            map.insert(
                "code".to_owned(),
                Value::String("invalid_runtime_response".to_owned()),
            );
            map.insert(
                "message".to_owned(),
                Value::String("runtime returned a non-object tool payload".to_owned()),
            );
            map.insert(
                "delivery_state".to_owned(),
                Value::String("unknown".to_owned()),
            );
            map.insert("data".to_owned(), other);
            map
        }
    };

    let raw_delivery_state = source
        .remove("delivery_state")
        .and_then(|v| v.as_str().map(str::to_owned));
    let unknown_delivery = raw_delivery_state
        .as_deref()
        .is_some_and(is_unknown_delivery_state);

    let raw_ok = source
        .remove("ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ok = !unknown_delivery && raw_ok;

    let delivery_state = match raw_delivery_state {
        Some(state) => Value::String(state),
        None if !ok => Value::String("not_delivered".to_owned()),
        None => Value::Null,
    };

    let code_value = source
        .remove("code")
        .and_then(|v| v.as_str().map(str::to_owned))
        .or_else(|| {
            source
                .remove("reason")
                .and_then(|v| v.as_str().map(str::to_owned))
        });
    let code = if ok {
        Value::Null
    } else if let Some(code) = code_value {
        Value::String(code)
    } else if unknown_delivery {
        Value::String("delivery_unknown".to_owned())
    } else {
        Value::String("command_failed".to_owned())
    };

    let runtime = source
        .remove("runtime")
        .and_then(|v| v.as_str().map(str::to_owned))
        .or_else(|| {
            source
                .get("runtime_backend")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .map(Value::String)
        .unwrap_or(Value::Null);

    let target_value = target
        .map(|value| Value::String(value.to_owned()))
        .or_else(|| source.remove("target"))
        .unwrap_or(Value::Null);

    let endpoint_identity = source
        .remove("endpoint_identity")
        .or_else(|| source.get("core").and_then(|v| v.get("core_id")).cloned())
        .or_else(|| {
            source
                .get("herdr_core")
                .and_then(|v| v.get("core_id"))
                .cloned()
        })
        .unwrap_or(Value::Null);
    let object_generation = source
        .remove("object_generation")
        .or_else(|| {
            source
                .get("identity")
                .and_then(|v| v.get("object_generation"))
                .cloned()
        })
        .unwrap_or(Value::Null);

    let retryable = if unknown_delivery {
        false
    } else {
        source
            .remove("retryable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    let fallback_allowed = if unknown_delivery {
        false
    } else {
        source
            .remove("fallback_allowed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };

    let explicit_message = source
        .remove("message")
        .and_then(|v| v.as_str().map(str::to_owned));
    let message = match explicit_message {
        Some(msg) => Value::String(msg),
        None if !ok => Value::String(synthesize_error_message(
            code.as_str().unwrap_or("command_failed"),
            runtime.as_str(),
            &source,
        )),
        None => Value::Null,
    };

    let explicit_next_step = source.remove("next_step").filter(|v| !v.is_null());
    let next_step = match explicit_next_step {
        Some(next) => next,
        None if !ok => Value::String(default_next_step(
            code.as_str().unwrap_or("command_failed"),
            delivery_state.as_str(),
        )),
        None => Value::Null,
    };

    let explicit_data = source.remove("data");
    // Drop command if duplicated inside source.
    source.remove("command");
    let data = match explicit_data {
        Some(Value::Object(mut data_map)) => {
            for (k, v) in source {
                data_map.entry(k).or_insert(v);
            }
            Value::Object(data_map)
        }
        Some(other) if source.is_empty() => other,
        Some(other) => {
            source.insert("detail".to_owned(), other);
            Value::Object(source)
        }
        None if source.is_empty() => Value::Null,
        None => Value::Object(source),
    };

    json!({
        "ok": ok,
        "command": command,
        "target": target_value,
        "runtime": runtime,
        "endpoint_identity": endpoint_identity,
        "object_generation": object_generation,
        "delivery_state": delivery_state,
        "retryable": retryable,
        "fallback_allowed": fallback_allowed,
        "code": code,
        "message": message,
        "next_step": next_step,
        "data": data,
    })
}

fn is_unknown_delivery_state(state: &str) -> bool {
    matches!(state, "unknown" | "uncertain" | "delivery_unknown")
}

/// Map a projected `hm` payload onto the documented exit codes (`0..=5`).
///
/// Invariant: `delivery_state == "unknown"` (or `"uncertain"` / `"delivery_unknown"`)
/// ALWAYS returns `4` (`DELIVERY_UNKNOWN_OR_TRANSPORT`), never `0`.
pub fn exit_code_for_payload(payload: &Value) -> u8 {
    if payload
        .get("delivery_state")
        .and_then(Value::as_str)
        .is_some_and(is_unknown_delivery_state)
    {
        return exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT;
    }

    if payload.get("ok").and_then(Value::as_bool) == Some(true) {
        return exit_code::OK;
    }

    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("command_failed");

    match code {
        // 2: argument, address, schema, or usage error
        "invalid_argument"
        | "invalid_params"
        | "invalid_target"
        | "unknown_command"
        | "usage_error"
        | "duplicate_flag"
        | "conflicting_target_routing"
        | "schema_error" => exit_code::USAGE,

        // 3: permission, safety gate, backend capability, or confirmation missing
        "unsupported"
        | "runtime_capability_unsupported"
        | "capability_unsupported"
        | "herdr_core_method_prohibited"
        | "herdr_core_peer_uid_mismatch"
        | "confirmation_required"
        | "permission_denied"
        | "readonly"
        | "protected_path"
        | "secret_path"
        | "local_loopback_required"
        | "remote_endpoint_not_allowed"
        | "remote_object_not_allowed"
        | "cross_machine_unsupported"
        | "tcc_unverified"
        | "tcc_denied"
        | "authorization_required"
        | "write_gate_refused"
        | "receipt_required"
        | "ownership_required" => exit_code::PERMISSION_OR_UNSUPPORTED,

        // 4: delivery unknown, transport interrupted, or deadline exceeded
        "delivery_unknown"
        | "uncertain_delivery"
        | "deadline_exceeded"
        | "core_timeout"
        | "timeout"
        | "transport_interrupted"
        | "transport_error"
        | "herdr_core_socket_error"
        | "connection_lost"
        | "response_lost"
        | "stream_interrupted"
        | "invalid_runtime_response" => exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,

        // 5: local CLI/runtime config or active-runtime ownership unavailable
        "invalid_runtime_backend"
        | "runtime_unavailable"
        | "config_unavailable"
        | "config_invalid"
        | "active_runtime_unavailable"
        | "herdr_core_unreachable"
        | "herdr_core_socket_unconfigured"
        | "herdr_core_windows_ipc_unverified"
        | "service_unavailable" => exit_code::RUNTIME_UNAVAILABLE,

        // 1: confirmed business failure or target refusal (no target write occurred)
        _ => exit_code::FAILED,
    }
}

fn synthesize_error_message(
    code: &str,
    runtime: Option<&str>,
    extra: &Map<String, Value>,
) -> String {
    if code == "runtime_capability_unsupported" {
        let operation = extra
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("requested operation");
        let capability = extra.get("required_capability").and_then(Value::as_str);
        let backend = runtime.unwrap_or("active runtime");
        return match capability {
            Some(cap) => format!(
                "backend '{backend}' does not support '{operation}' (required capability: {cap})"
            ),
            None => format!("backend '{backend}' does not support '{operation}'"),
        };
    }
    format!("operation failed with code '{code}'")
}

fn default_next_step(code: &str, delivery_state: Option<&str>) -> String {
    if delivery_state.is_some_and(is_unknown_delivery_state) {
        return "Delivery state is unknown; do not blindly retry this write. Inspect target state first and reuse the same idempotency key only if confirmed not applied.".to_owned();
    }
    match code {
        "unsupported" | "runtime_capability_unsupported" | "capability_unsupported" => {
            "This operation is not supported by the current runtime or backend; no fallback was attempted. Run 'hm --help' or 'hm doctor' to inspect supported capabilities.".to_owned()
        }
        "confirmation_required" => {
            "Re-run with '--confirm' only after verifying the target identity and generation.".to_owned()
        }
        "stale_target" | "stale_generation" => {
            "Re-fetch the current target identity and generation via 'hm ls' or 'hm get' before retrying.".to_owned()
        }
        "herdr_core_unreachable" | "herdr_core_socket_unconfigured" => {
            "Start a local herdr-core session or verify HC_SOCKET / runtime.herdr_core_socket, then retry (no TUI fallback).".to_owned()
        }
        "invalid_target" => {
            "Use a local target like 't7', 'core:t7', 'tui:w1:p1', or '<device>/<target>' (or '--on <device> <target>').".to_owned()
        }
        "invalid_runtime_backend" | "runtime_unavailable" | "active_runtime_unavailable" => {
            "Run 'herdr-mcp doctor' to inspect active runtime ownership and backend configuration.".to_owned()
        }
        "deadline_exceeded" | "timeout" => {
            "Check target state before retrying; write commands must not be retried blindly.".to_owned()
        }
        _ => "Inspect the error code and run 'hm --help' for usage.".to_owned(),
    }
}

/// Redact secret-like keys and raw socket paths recursively from JSON values.
fn redact_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if is_sensitive_key(&key) {
                    out.insert(key, Value::String("[REDACTED]".to_owned()));
                } else {
                    out.insert(key, redact_value(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        other => other,
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("private_key")
        || lower.contains("authorization")
        || lower.contains("cookie")
        || lower.contains("socket_path")
        || lower == "herdr_core_socket"
        || lower == "herdr_socket"
        || lower == "extension_socket"
        || lower == "bearer"
}

fn render_payload(payload: &Value, format: OutputFormat) -> (String, String) {
    match format {
        OutputFormat::Json => {
            let mut text =
                serde_json::to_string_pretty(payload).unwrap_or_else(|_| "{}".to_owned());
            text.push('\n');
            (text, String::new())
        }
        OutputFormat::Text => {
            if payload.get("ok").and_then(Value::as_bool) == Some(true) {
                let text = match payload.get("command").and_then(Value::as_str) {
                    Some("help") => render_help_text(payload),
                    Some("ls") => render_ls_text(payload),
                    Some("get") => render_get_text(payload),
                    Some("read") => render_read_text(payload),
                    Some("search") => render_search_text(payload),
                    Some("schema") => render_schema_text(payload),
                    Some("status") => render_status_text(payload),
                    _ => {
                        let mut out = String::new();
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            out.push_str(msg);
                            out.push('\n');
                        }
                        out
                    }
                };
                (text, String::new())
            } else {
                (String::new(), render_error_text(payload))
            }
        }
    }
}

fn render_error_text(payload: &Value) -> String {
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("command_failed");
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("command failed");
    let mut out = format!("hm: error [{code}]: {message}\n");
    if let Some(command) = payload.get("command").and_then(Value::as_str) {
        out.push_str(&format!("  command: {command}\n"));
    }
    if let Some(target) = payload.get("target").and_then(Value::as_str) {
        out.push_str(&format!("  target: {target}\n"));
    }
    if let Some(runtime) = payload.get("runtime").and_then(Value::as_str) {
        out.push_str(&format!("  runtime: {runtime}\n"));
    }
    if let Some(endpoint) = payload.get("endpoint_identity").and_then(Value::as_str) {
        out.push_str(&format!("  endpoint_identity: {endpoint}\n"));
    }
    if let Some(object_generation) = payload.get("object_generation").and_then(Value::as_str) {
        out.push_str(&format!("  object_generation: {object_generation}\n"));
    }
    if let Some(delivery) = payload.get("delivery_state").and_then(Value::as_str) {
        out.push_str(&format!("  delivery_state: {delivery}\n"));
        if is_unknown_delivery_state(delivery) {
            out.push_str("  fallback_allowed: false\n");
            out.push_str("  retryable: false\n");
        }
    }
    if let Some(next) = payload.get("next_step") {
        match next {
            Value::String(step) => out.push_str(&format!("  next: {step}\n")),
            Value::Object(_) => {
                if let Ok(compact) = serde_json::to_string(next) {
                    out.push_str(&format!("  next: {compact}\n"));
                }
            }
            _ => {}
        }
    }
    out
}

fn help_overview_json() -> Value {
    let groups = CommandGroupId::ALL
        .iter()
        .map(|group| {
            let commands = COMMAND_CATALOG
                .iter()
                .filter(|spec| spec.group == *group)
                .map(|spec| {
                    let aliases: Vec<&str> = spec.alias.into_iter().collect();
                    json!({
                        "name": spec.name,
                        "aliases": aliases,
                        "usage": format!("hm {}", spec.usage),
                        "summary": spec.summary,
                        "status": spec.status.as_str(),
                        "mutating": spec.mutating,
                        "allows_on_device": spec.allows_on_device,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "id": group.id(),
                "title": group.title(),
                "commands": commands,
            })
        })
        .collect::<Vec<_>>();

    json!({
        "ok": true,
        "runtime": "hm",
        "message": "hm - everyday terminal and workstation CLI for herdr-mcp",
        "data": {
            "usage": [
                "hm [--json] [--on <device>] <command> [options]",
                "hm <command> <target> [options]",
            ],
            "options": [
                {
                    "flag": "--json",
                    "description": "Emit JSON (default when stdout is not a TTY; accepted before or after the verb)",
                },
                {
                    "flag": "--on <device>",
                    "description": "Target an enrolled herdr-mcp device (cannot be combined with <device>/<target>)",
                },
                {
                    "flag": "-h, --help",
                    "description": "Show help (pass --json for machine-readable help)",
                },
            ],
            "exit_codes": [
                { "code": exit_code::OK, "meaning": "success (including valid empty query or wait checkpoint)" },
                { "code": exit_code::FAILED, "meaning": "confirmed business failure or target refusal (no target write occurred)" },
                { "code": exit_code::USAGE, "meaning": "argument, target syntax, schema, or usage error" },
                { "code": exit_code::PERMISSION_OR_UNSUPPORTED, "meaning": "permission, safety gate, capability unsupported, or confirmation missing" },
                { "code": exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT, "meaning": "delivery unknown, transport interrupted, or deadline exceeded (never auto-retry writes)" },
                { "code": exit_code::RUNTIME_UNAVAILABLE, "meaning": "local CLI/runtime configuration or active-runtime ownership unavailable" },
            ],
            "groups": groups,
            "herdr_mcp_surface_note": "Service lifecycle, install/uninstall, update apply, Link, credentials, and permission setup remain on 'herdr-mcp'.",
        },
    })
}

fn render_help_text(payload: &Value) -> String {
    // Per-command help when `data.command` is present.
    if let Some(data) = payload.get("data").and_then(Value::as_object)
        && let Some(usage) = data.get("usage").and_then(Value::as_str)
    {
        let summary = data
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let status = data
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("planned");
        let group = data
            .get("group_title")
            .and_then(Value::as_str)
            .unwrap_or("More");
        let mut out = format!("Usage: {usage}\n\n{summary}\n\nGroup:  {group}\nStatus: {status}\n");
        if let Some(alias) = data.get("alias").and_then(Value::as_str) {
            out.push_str(&format!("Alias:  hm {alias}\n"));
        }
        if status == "planned" {
            out.push_str(
                "\nNote: this verb is planned and currently returns code 'unsupported' (exit 3).\n",
            );
        }
        return out;
    }

    let mut out = String::new();
    out.push_str("hm - everyday terminal and workstation CLI for herdr-mcp\n\n");
    out.push_str("Usage: hm [--json] [--on <device>] <command> [options]\n");
    out.push_str("       hm <command> <target> [options]\n\n");

    for group in CommandGroupId::ALL {
        out.push_str(group.title());
        out.push('\n');
        for spec in COMMAND_CATALOG.iter().filter(|spec| spec.group == group) {
            let tag = match spec.status {
                CommandStatus::Implemented => "",
                CommandStatus::Planned => " [planned]",
            };
            out.push_str(&format!("  {:<28} {}{tag}\n", spec.usage, spec.summary));
        }
        out.push('\n');
    }

    out.push_str(
        "Targets: t7, core:t7, tui:<w>:<p>, <device>/<target>, or --on <device> <target>.\n",
    );
    out.push_str("Options: --json (default when piped; accepted before or after the verb),\n");
    out.push_str("         --on <device> (enrolled herdr-mcp device), -h/--help.\n");
    out.push_str("Planned verbs marked [planned] fail closed with code 'unsupported' (exit 3).\n");
    out.push_str("Service lifecycle, install/uninstall, update apply, Link, credentials, and\n");
    out.push_str("permission setup remain on 'herdr-mcp' (run 'herdr-mcp --help').\n");
    out
}

fn render_ls_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let terminals = data
        .and_then(|d| d.get("terminals"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total_count = data
        .and_then(|d| d.get("total_count"))
        .and_then(Value::as_u64)
        .unwrap_or(terminals.len() as u64);
    let hidden_finished = data
        .and_then(|d| d.get("hidden_finished"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let truncated = data
        .and_then(|d| d.get("truncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = format!(
        "runtime={runtime} endpoint_identity={endpoint_id} endpoint_generation={endpoint_gen} terminals={}/{}\n",
        terminals.len(),
        total_count
    );
    if terminals.is_empty() {
        out.push_str("(no terminals)\n");
    } else {
        for item in terminals {
            let target = item.get("target").and_then(Value::as_str).unwrap_or("-");
            let state = item.get("state").and_then(Value::as_str).unwrap_or("-");
            let cwd = item.get("cwd").and_then(Value::as_str).unwrap_or("-");
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            let obj_gen = item
                .get("identity")
                .and_then(|id| id.get("object_generation"))
                .and_then(Value::as_str)
                .unwrap_or("-");
            out.push_str(&format!(
                "  {target}  state={state}  cwd={cwd}  title={title}  object_generation={obj_gen}\n"
            ));
        }
    }
    if hidden_finished > 0 {
        out.push_str(&format!(
            "note: {hidden_finished} finished terminal(s) hidden (pass '--all' to include)\n"
        ));
    }
    if truncated {
        out.push_str("note: list truncated at limit\n");
    }
    out
}

fn render_get_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let requested = payload.get("target").and_then(Value::as_str).unwrap_or("-");
    let canonical = data
        .and_then(|d| d.get("target"))
        .and_then(Value::as_str)
        .unwrap_or(requested);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let object_gen = payload
        .get("object_generation")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let terminal_ref = data
        .and_then(|d| d.get("terminal_ref"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let state = data
        .and_then(|d| d.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let cwd = data
        .and_then(|d| d.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let title = data
        .and_then(|d| d.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let created_ms = data
        .and_then(|d| d.get("created_ms"))
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_owned());

    let mut out = String::new();
    out.push_str(&format!("target: {canonical}\n"));
    if requested != canonical {
        out.push_str(&format!("requested_target: {requested}\n"));
    }
    out.push_str(&format!("runtime: {runtime}\n"));
    out.push_str(&format!("endpoint_identity: {endpoint_id}\n"));
    out.push_str(&format!("endpoint_generation: {endpoint_gen}\n"));
    if data
        .and_then(|d| d.get("endpoint_generation_changed"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let prev = data
            .and_then(|d| d.get("previous_endpoint_generation"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        out.push_str(&format!(
            "endpoint_generation_changed: true (previous: {prev})\n"
        ));
    }
    out.push_str(&format!("object_generation: {object_gen}\n"));
    out.push_str(&format!("terminal_ref: {terminal_ref}\n"));
    out.push_str(&format!("state: {state}\n"));
    out.push_str(&format!("cwd: {cwd}\n"));
    out.push_str(&format!("title: {title}\n"));
    out.push_str(&format!("created_ms: {created_ms}\n"));
    out
}

fn render_read_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let requested = payload.get("target").and_then(Value::as_str).unwrap_or("-");
    let canonical = data
        .and_then(|d| d.get("target"))
        .and_then(Value::as_str)
        .unwrap_or(requested);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let object_gen = payload
        .get("object_generation")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let status = data
        .and_then(|d| d.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let lines = data
        .and_then(|d| d.get("lines_returned"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let bytes = data
        .and_then(|d| d.get("bytes_returned"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let text = data
        .and_then(|d| d.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut out = format!(
        "# target={canonical} requested={requested} runtime={runtime} endpoint_identity={endpoint_id} object_generation={object_gen} status={status} lines={lines} bytes={bytes}\n"
    );
    if data
        .and_then(|d| d.get("endpoint_generation_changed"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let prev = data
            .and_then(|d| d.get("previous_endpoint_generation"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let curr = data
            .and_then(|d| d.get("endpoint_generation"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        out.push_str(&format!(
            "# note: endpoint_generation_changed=true previous={prev} current={curr}\n"
        ));
    }
    out.push_str(text);
    if !text.ends_with('\n') && !text.is_empty() {
        out.push('\n');
    }
    out
}

fn render_search_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let query = data
        .and_then(|d| d.get("query"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let searched = data
        .and_then(|d| d.get("searched_panes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let incomplete = data
        .and_then(|d| d.get("incomplete"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let matches = data
        .and_then(|d| d.get("matches"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut out = format!(
        "runtime={runtime} endpoint_identity={endpoint_id} query=\"{query}\" matches={} searched_panes={searched} incomplete={incomplete}\n",
        matches.len()
    );
    if data
        .and_then(|d| d.get("endpoint_generation_changed"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let prev = data
            .and_then(|d| d.get("previous_endpoint_generation"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        out.push_str(&format!(
            "note: endpoint_generation_changed=true (previous: {prev})\n"
        ));
    }
    if matches.is_empty() {
        out.push_str("(no matches)\n");
    } else {
        for hit in matches {
            let target = hit.get("target").and_then(Value::as_str).unwrap_or("-");
            let line_no = hit.get("line_number").and_then(Value::as_u64).unwrap_or(0);
            let col = hit.get("column").and_then(Value::as_u64).unwrap_or(0);
            let line = hit.get("line").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("  {target}:{line_no}:{col}: {line}\n"));
        }
    }
    out
}

fn render_schema_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("herdr-core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let methods = data
        .and_then(|d| d.get("methods"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut out = format!(
        "runtime={runtime} endpoint_identity={endpoint_id} endpoint_generation={endpoint_gen} methods={}\n",
        methods.len()
    );
    if let Some(projection) = data
        .and_then(|d| d.get("capability_projection"))
        .and_then(Value::as_str)
    {
        out.push_str(&format!("projection: {projection}\n"));
    }
    for entry in methods {
        let name = entry.get("method").and_then(Value::as_str).unwrap_or("-");
        let route = entry.get("route").and_then(Value::as_str).unwrap_or("-");
        let blocked = entry
            .get("blocked_on_backend")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if blocked {
            let reason = entry
                .get("refusal_reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked on backend");
            out.push_str(&format!("  {name}  [{route}]  unsupported ({reason})\n"));
        } else if entry.get("declared_only").and_then(Value::as_bool) == Some(true) {
            let fwd = entry
                .get("forwardable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tag = if fwd { "forwardable" } else { "declared_only" };
            out.push_str(&format!("  {name}  [{route}]  {tag}\n"));
        } else {
            out.push_str(&format!("  {name}  [{route}]  servable\n"));
        }
    }
    out
}

fn render_status_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("herdr-core");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let version = data
        .and_then(|d| d.get("core"))
        .and_then(|c| c.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let proto_gen = data
        .and_then(|d| d.get("core"))
        .and_then(|c| c.get("protocol_generation"))
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_owned());
    let live = data
        .and_then(|d| d.get("live_terminals"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let finished = data
        .and_then(|d| d.get("finished_terminals"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let link_health = data
        .and_then(|d| d.get("link_health"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let ready = data
        .and_then(|d| d.get("ready"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = String::new();
    out.push_str(&format!("runtime: {runtime}\n"));
    out.push_str(&format!("endpoint_identity: {endpoint_id}\n"));
    out.push_str(&format!("endpoint_generation: {endpoint_gen}\n"));
    out.push_str(&format!(
        "core_version: {version} (protocol_generation={proto_gen})\n"
    ));
    out.push_str(&format!(
        "terminals: live={live} finished={finished} (global, not visibility-filtered)\n"
    ));
    out.push_str(&format!("link_health: {link_health}\n"));
    out.push_str(&format!("ready: {ready}\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn hm_entry_help_and_output_mode_contract() {
        // 1. argv0 dispatch isolates `hm` from `herdr-mcp`.
        assert!(invoked_as_hm(Some(OsStr::new("hm"))));
        assert!(invoked_as_hm(Some(OsStr::new(
            "/Users/example/.local/bin/hm"
        ))));
        assert!(!invoked_as_hm(Some(OsStr::new("herdr-mcp"))));
        assert!(!invoked_as_hm(Some(OsStr::new(
            "/Users/example/.local/bin/herdr-mcp"
        ))));
        assert!(!invoked_as_hm(None));

        // 2. `hm --help` lists planned verbs grouped like `hc` and marks planned verbs.
        let flag_help_piped = execute(&args(&["--help"]), false);
        assert_eq!(flag_help_piped.exit_code, exit_code::OK);
        assert_eq!(flag_help_piped.format, OutputFormat::Text);
        assert!(flag_help_piped.stderr.is_empty());
        for heading in ["Terminals", "Talk to programs", "No terminal", "More"] {
            assert!(
                flag_help_piped.stdout.contains(heading),
                "missing group heading {heading}"
            );
        }
        assert!(flag_help_piped.stdout.contains("[planned]"));

        // 3. `hm --json help` and `hm help --json` (flag before and after verb) produce
        //    identical structured JSON with exit code 0.
        let json_before = execute(&args(&["--json", "help"]), true);
        let json_after = execute(&args(&["help", "--json"]), true);
        assert_eq!(json_before.exit_code, exit_code::OK);
        assert_eq!(json_after.exit_code, exit_code::OK);
        assert_eq!(json_before.format, OutputFormat::Json);
        assert_eq!(json_before.payload, json_after.payload);
        let parsed: Value = serde_json::from_str(&json_before.stdout).unwrap();
        assert_eq!(parsed["ok"], json!(true));
        assert_eq!(parsed["command"], json!("help"));
        assert_eq!(parsed["code"], Value::Null);
        assert_eq!(parsed["data"]["groups"].as_array().unwrap().len(), 4);

        // 4. Piped vs TTY default output selection on `hm help`.
        let tty_help = execute(&args(&["help"]), true);
        let piped_help = execute(&args(&["help"]), false);
        assert_eq!(tty_help.format, OutputFormat::Text);
        assert!(tty_help.stdout.contains("Terminals"));
        assert_eq!(piped_help.format, OutputFormat::Json);
        let piped_parsed: Value = serde_json::from_str(&piped_help.stdout).unwrap();
        assert_eq!(piped_parsed["ok"], json!(true));
        assert_eq!(piped_parsed["command"], json!("help"));

        // 5. `herdr-mcp --help` parsing and output remain intact.
        let parsed_herdr = crate::cli::parse(args(&["--help"])).unwrap();
        assert_eq!(
            parsed_herdr.command,
            crate::cli::Command::Help {
                section: crate::cli::HelpSection::General
            }
        );
        let herdr_help =
            crate::locale::help(crate::cli::HelpSection::General, crate::locale::Locale::En);
        assert!(herdr_help.contains("herdr-mcp install"));
        assert!(herdr_help.contains("User path:"));
    }

    #[test]
    fn hm_error_projection_and_exit_code_contract() {
        // 1. Unknown verb -> code `unknown_command`, exit 2.
        let unknown = execute(&args(&["definitely-not-a-verb"]), false);
        assert_eq!(unknown.exit_code, exit_code::USAGE);
        assert_eq!(unknown.payload["ok"], json!(false));
        assert_eq!(unknown.payload["code"], json!("unknown_command"));
        assert_eq!(unknown.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(unknown.payload["fallback_allowed"], json!(false));
        assert!(unknown.payload["next_step"].as_str().is_some());

        // 2. Not-yet-implemented planned verb -> code `unsupported`, exit 3 (piped JSON vs TTY text).
        let planned_piped = execute(&args(&["send", "core:t7", "hi"]), false);
        assert_eq!(
            planned_piped.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(planned_piped.format, OutputFormat::Json);
        assert_eq!(planned_piped.payload["ok"], json!(false));
        assert_eq!(planned_piped.payload["code"], json!("unsupported"));
        assert_eq!(planned_piped.payload["target"], json!("core:t7"));
        assert_eq!(
            planned_piped.payload["delivery_state"],
            json!("not_delivered")
        );
        assert!(planned_piped.stderr.is_empty());

        let planned_tty = execute(&args(&["doctor"]), true);
        assert_eq!(planned_tty.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(planned_tty.format, OutputFormat::Text);
        assert!(planned_tty.stdout.is_empty());
        assert!(planned_tty.stderr.contains("error [unsupported]"));
        assert!(planned_tty.stderr.contains("delivery_state: not_delivered"));
        assert!(planned_tty.stderr.contains("next:"));

        // 3. Invalid target syntax and conflicting `--on` + `device/target` -> code `invalid_target`, exit 2.
        for bad_args in [
            &["read", "bad//target"][..],
            &["read", "w1:p1"][..],
            &["--on", "dev_alpha", "read", "dev_beta/t7"][..],
            &["--on", "bad/dev", "ls"][..],
        ] {
            let resp = execute(&args(bad_args), false);
            assert_eq!(
                resp.exit_code,
                exit_code::USAGE,
                "expected exit 2 for {bad_args:?}"
            );
            assert_eq!(resp.payload["ok"], json!(false));
            assert_eq!(resp.payload["code"], json!("invalid_target"));
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
        }

        // 4. Existing runtime error shapes reuse one projection (including secret redaction).
        let capability_err = crate::runtime_adapter::unsupported_capability_error(
            crate::runtime_adapter::RuntimeBackend::HerdrCore,
            "terminal.kill",
            "core.terminal.kill",
        );
        let projected_cap =
            project_tool_response("kill", Some("core:t7"), capability_err, OutputFormat::Json);
        assert_eq!(
            projected_cap.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            projected_cap.payload["code"],
            json!("runtime_capability_unsupported")
        );
        assert_eq!(projected_cap.payload["runtime"], json!("herdr-core"));
        assert_eq!(projected_cap.payload["fallback_allowed"], json!(false));
        assert!(projected_cap.payload["message"].as_str().is_some());
        assert!(projected_cap.payload["next_step"].as_str().is_some());

        // 5. Unknown delivery fixture MUST exit 4 (never 0) and redact secrets/socket paths.
        let unknown_fixture = json!({
            "ok": true, // even a malformed ok:true cannot hide unknown delivery
            "code": "response_lost",
            "runtime": "core",
            "endpoint_identity": "core-ep-1",
            "object_generation": "core-ep-1:t7:1700000000000",
            "delivery_state": "unknown",
            "retryable": true,
            "fallback_allowed": true,
            "message": "connection closed before reply",
            "runtime_token": "secret-do-not-leak",
            "herdr_core_socket": "/tmp/private/core.sock",
        });
        let projected_unknown =
            project_tool_response("send", Some("core:t7"), unknown_fixture, OutputFormat::Text);
        assert_eq!(
            projected_unknown.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT
        );
        assert_eq!(projected_unknown.payload["ok"], json!(false));
        assert_eq!(
            projected_unknown.payload["delivery_state"],
            json!("unknown")
        );
        assert_eq!(projected_unknown.payload["retryable"], json!(false));
        assert_eq!(projected_unknown.payload["fallback_allowed"], json!(false));
        assert_eq!(
            projected_unknown.payload["data"]["runtime_token"],
            json!("[REDACTED]")
        );
        assert_eq!(
            projected_unknown.payload["data"]["herdr_core_socket"],
            json!("[REDACTED]")
        );
        assert!(projected_unknown.stderr.contains("delivery_state: unknown"));
        assert!(!projected_unknown.stderr.contains("secret-do-not-leak"));
    }

    #[cfg(unix)]
    mod fake_core {
        use super::*;
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread::{self, JoinHandle};
        use std::time::Duration;

        #[derive(Debug, Clone)]
        pub struct FakeCoreState {
            pub core_id: String,
            pub methods: Vec<String>,
            pub terminals: Vec<Value>,
            pub hidden_finished: u64,
            pub screen_by_addr: Vec<(String, String)>,
        }

        pub struct FakeCoreServer {
            pub state: Arc<Mutex<FakeCoreState>>,
            pub business_rpcs: Arc<AtomicUsize>,
            shutdown: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl FakeCoreServer {
            pub fn start(socket_path: &Path, state: FakeCoreState) -> Self {
                let listener = UnixListener::bind(socket_path).expect("bind fake core socket");
                Self::from_listener(listener, state)
            }

            /// Atomically replace an existing socket at `socket_path` by binding
            /// a sibling path first (guaranteeing a distinct inode) and renaming
            /// it over `socket_path`, simulating a real Core daemon restart.
            pub fn start_replacing(
                socket_path: &Path,
                staging_path: &Path,
                state: FakeCoreState,
            ) -> Self {
                let _ = std::fs::remove_file(staging_path);
                let listener = UnixListener::bind(staging_path).expect("bind staging core socket");
                std::fs::rename(staging_path, socket_path)
                    .expect("rename staging core socket over original path");
                Self::from_listener(listener, state)
            }

            fn from_listener(listener: UnixListener, state: FakeCoreState) -> Self {
                listener
                    .set_nonblocking(true)
                    .expect("set fake core listener nonblocking");
                let state = Arc::new(Mutex::new(state));
                let business_rpcs = Arc::new(AtomicUsize::new(0));
                let shutdown = Arc::new(AtomicBool::new(false));

                let state_bg = Arc::clone(&state);
                let business_bg = Arc::clone(&business_rpcs);
                let shutdown_bg = Arc::clone(&shutdown);

                let handle = thread::spawn(move || {
                    while !shutdown_bg.load(Ordering::SeqCst) {
                        let mut stream = match listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            Err(_) => break,
                        };
                        let _ = stream.set_nonblocking(false);
                        let Ok(cloned) = stream.try_clone() else {
                            continue;
                        };
                        let mut reader = BufReader::new(cloned);
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
                                break;
                            };
                            let id = req.get("id").cloned().unwrap_or(json!(1));
                            let method = req
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                            let snapshot = state_bg.lock().unwrap().clone();
                            let reply = if method == "hello" {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "generation": crate::runtime_adapter::HERDR_CORE_PROTOCOL_GENERATION,
                                        "version": "0.1.25",
                                        "framed": false,
                                        "core": {
                                            "id": snapshot.core_id,
                                            "name": "fake-core",
                                        },
                                        "methods": snapshot.methods,
                                        "features": ["osc7501"],
                                    }
                                })
                            } else {
                                business_bg.fetch_add(1, Ordering::SeqCst);
                                match method {
                                    "server.status" => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "pid": std::process::id(),
                                            "uptime_ms": 42_000,
                                            "live": snapshot.terminals.len(),
                                            "finished": snapshot.hidden_finished,
                                        }
                                    }),
                                    "terminal.list" => {
                                        let include_all = params
                                            .get("all")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        let terminals: Vec<Value> = snapshot
                                            .terminals
                                            .iter()
                                            .filter(|t| {
                                                include_all
                                                    || t.get("state").and_then(Value::as_str)
                                                        != Some("finished")
                                            })
                                            .cloned()
                                            .collect();
                                        let hidden = if include_all {
                                            0
                                        } else {
                                            snapshot.hidden_finished
                                        };
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "terminals": terminals,
                                                "hidden_finished": hidden,
                                                "machines": [],
                                            }
                                        })
                                    }
                                    "terminal.get" => {
                                        let target = params
                                            .get("terminal")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        if let Some(found) = snapshot.terminals.iter().find(|t| {
                                            t.get("address").and_then(Value::as_str) == Some(target)
                                        }) {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": found,
                                            })
                                        } else {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32004,
                                                    "message": format!("terminal '{target}' not found"),
                                                    "data": { "kind": "not_found" },
                                                }
                                            })
                                        }
                                    }
                                    "terminal.read" => {
                                        let target = params
                                            .get("terminal")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        if let Some((_, body)) = snapshot
                                            .screen_by_addr
                                            .iter()
                                            .find(|(addr, _)| addr == target)
                                        {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "text": body,
                                                    "complete": true,
                                                    "how": "screen",
                                                }
                                            })
                                        } else {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32004,
                                                    "message": format!("terminal '{target}' not found"),
                                                    "data": { "kind": "not_found" },
                                                }
                                            })
                                        }
                                    }
                                    other => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32601,
                                            "message": format!("method '{other}' not found"),
                                        }
                                    }),
                                }
                            };
                            if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                                break;
                            }
                        }
                    }
                });

                Self {
                    state,
                    business_rpcs,
                    shutdown,
                    handle: Some(handle),
                }
            }

            pub fn business_rpc_count(&self) -> usize {
                self.business_rpcs.load(Ordering::SeqCst)
            }
        }

        impl Drop for FakeCoreServer {
            fn drop(&mut self) {
                self.shutdown.store(true, Ordering::SeqCst);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        pub fn temp_socket_dir(tag: &str) -> PathBuf {
            let base = if Path::new("/private/tmp").is_dir() {
                PathBuf::from("/private/tmp")
            } else {
                std::env::temp_dir()
            };
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                % 1_000_000_000;
            let dir = base.join(format!("hm-{tag}-{}-{nonce}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create fake core temp dir");
            dir
        }

        pub fn full_readonly_methods() -> Vec<String> {
            vec![
                "server.status".to_owned(),
                "terminal.list".to_owned(),
                "terminal.get".to_owned(),
                "terminal.read".to_owned(),
                "templates.list".to_owned(),
            ]
        }

        pub fn sample_t7_terminal(created_ms: u64) -> Value {
            json!({
                "address": "t7",
                "created_ms": created_ms,
                "name": "worker-7",
                "title": "cargo test",
                "state": "live",
                "cwd": "/tmp/sample-repo",
                "pid": 4242,
                "rows": 40,
                "cols": 120,
                "turn": 3,
                "status": "idle",
                "reported": true,
                "keep": false,
                "template": "codex",
                "parent": "t1",
                // Deliberately include fields that `ls` metadata projection must never leak:
                "body": "SECRET_SCREEN_BODY_SHOULD_NOT_APPEAR_IN_LS",
                "preview": "SECRET_PREVIEW_SHOULD_NOT_APPEAR_IN_LS",
                "argv": ["sh", "-c", "echo secret"],
            })
        }
    }

    #[cfg(unix)]
    #[test]
    fn hm_core_readonly_main_path_with_fake_core_socket() {
        use fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };

        let root = temp_socket_dir("h11-ok");
        let sock_path = root.join("core.sock");
        let sock_str = sock_path.to_string_lossy().into_owned();
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);

        let initial_state = FakeCoreState {
            core_id: "core_h11_main_01".to_owned(),
            methods: full_readonly_methods(),
            terminals: vec![],
            hidden_finished: 0,
            screen_by_addr: vec![],
        };
        let server = FakeCoreServer::start(&sock_path, initial_state);
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone());

        // 1. Empty list (`hm ls` JSON + text) and empty `hm search core needle` -> exit 0.
        let empty_ls_json = execute_with_context(&args(&["ls", "--json"]), true, &ctx);
        assert_eq!(empty_ls_json.exit_code, exit_code::OK);
        assert_eq!(empty_ls_json.payload["ok"], json!(true));
        assert_eq!(empty_ls_json.payload["runtime"], json!("core"));
        assert_eq!(
            empty_ls_json.payload["endpoint_identity"],
            json!("core_h11_main_01")
        );
        assert_eq!(empty_ls_json.payload["data"]["count"], json!(0));
        assert_eq!(empty_ls_json.payload["data"]["terminals"], json!([]));
        assert!(!empty_ls_json.stdout.contains(&sock_str));

        let empty_ls_text = execute_with_context(&args(&["ls"]), true, &ctx);
        assert_eq!(empty_ls_text.exit_code, exit_code::OK);
        assert!(empty_ls_text.stdout.contains("(no terminals)"));
        assert!(!empty_ls_text.stdout.contains(&sock_str));

        let empty_search = execute_with_context(&args(&["search", "core", "needle"]), false, &ctx);
        assert_eq!(empty_search.exit_code, exit_code::OK);
        assert_eq!(empty_search.payload["data"]["match_count"], json!(0));
        assert_eq!(empty_search.payload["data"]["searched_panes"], json!(0));

        // 2. Populate t7 (live) + t8 (finished) and verify `ls` is strictly metadata-only.
        {
            let mut st = server.state.lock().unwrap();
            st.terminals = vec![
                sample_t7_terminal(1_796_354_951_470),
                json!({
                    "address": "t8",
                    "created_ms": 1_796_354_951_999u64,
                    "title": "done",
                    "state": "finished",
                    "cwd": "/tmp/sample-repo",
                }),
            ];
            st.hidden_finished = 1;
            st.screen_by_addr = vec![(
                "t7".to_owned(),
                "\x1b[32mbuild ok\x1b[0m\nline two: needle-hit here\n".to_owned(),
            )];
        }

        let ls_json = execute_with_context(&args(&["ls"]), false, &ctx);
        assert_eq!(ls_json.exit_code, exit_code::OK);
        assert_eq!(ls_json.payload["data"]["count"], json!(1));
        assert_eq!(ls_json.payload["data"]["hidden_finished"], json!(1));
        assert_eq!(ls_json.payload["data"]["metadata_only"], json!(true));
        let t7_item = &ls_json.payload["data"]["terminals"][0];
        assert_eq!(t7_item["target"], json!("core:t7"));
        assert!(t7_item.get("body").is_none());
        assert!(t7_item.get("preview").is_none());
        assert!(t7_item.get("text").is_none());
        assert!(t7_item.get("argv").is_none());
        assert!(!ls_json.stdout.contains("SECRET_SCREEN_BODY"));
        assert!(!ls_json.stdout.contains("SECRET_PREVIEW"));
        assert!(!ls_json.stdout.contains(&sock_str));

        let ls_all = execute_with_context(&args(&["terminal", "ls", "--all"]), false, &ctx);
        assert_eq!(ls_all.exit_code, exit_code::OK);
        assert_eq!(ls_all.payload["data"]["count"], json!(2));

        let ls_text = execute_with_context(&args(&["ls"]), true, &ctx);
        assert_eq!(ls_text.exit_code, exit_code::OK);
        assert!(ls_text.stdout.contains("core:t7"));
        assert!(
            ls_text
                .stdout
                .contains("object_generation=core_h11_main_01:t7:1796354951470")
        );
        assert!(!ls_text.stdout.contains("SECRET_SCREEN_BODY"));

        // 3. `hm get t7` (short address) and `hm get core:t7` (explicit namespace), JSON + text.
        let get_short = execute_with_context(&args(&["get", "t7"]), false, &ctx);
        assert_eq!(get_short.exit_code, exit_code::OK);
        assert_eq!(get_short.payload["target"], json!("t7"));
        assert_eq!(get_short.payload["runtime"], json!("core"));
        assert_eq!(
            get_short.payload["endpoint_identity"],
            json!("core_h11_main_01")
        );
        assert_eq!(
            get_short.payload["object_generation"],
            json!("core_h11_main_01:t7:1796354951470")
        );
        assert_eq!(get_short.payload["data"]["target"], json!("core:t7"));
        assert_eq!(
            get_short.payload["data"]["endpoint_generation_changed"],
            json!(false)
        );
        let original_ref = get_short.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let original_ep_gen = get_short.payload["data"]["endpoint_generation"]
            .as_str()
            .unwrap()
            .to_owned();

        let get_explicit_text = execute_with_context(&args(&["get", "core:t7"]), true, &ctx);
        assert_eq!(get_explicit_text.exit_code, exit_code::OK);
        assert!(get_explicit_text.stdout.contains("target: core:t7"));
        assert!(
            get_explicit_text
                .stdout
                .contains("object_generation: core_h11_main_01:t7:1796354951470")
        );

        // 4. `hm read t7` and `hm read core:t7 --history`, JSON + text.
        let read_short = execute_with_context(&args(&["read", "t7"]), false, &ctx);
        assert_eq!(read_short.exit_code, exit_code::OK);
        assert_eq!(read_short.payload["target"], json!("t7"));
        assert_eq!(
            read_short.payload["object_generation"],
            json!("core_h11_main_01:t7:1796354951470")
        );
        assert_eq!(
            read_short.payload["data"]["text"],
            json!("build ok\nline two: needle-hit here\n")
        );
        assert_eq!(
            read_short.payload["data"]["requested_source"],
            json!("visible")
        );

        let read_hist_text = execute_with_context(
            &args(&["terminal", "read", "core:t7", "--history"]),
            true,
            &ctx,
        );
        assert_eq!(read_hist_text.exit_code, exit_code::OK);
        assert_eq!(
            read_hist_text.payload["data"]["requested_source"],
            json!("history")
        );
        assert!(read_hist_text.stdout.contains("build ok"));
        assert!(read_hist_text.stdout.contains("needle-hit here"));

        // 5. `hm search core:t7 needle-hit` and `hm search core needle-hit`, JSON + text.
        let search_single =
            execute_with_context(&args(&["search", "core:t7", "needle-hit"]), false, &ctx);
        assert_eq!(search_single.exit_code, exit_code::OK);
        assert_eq!(search_single.payload["data"]["match_count"], json!(1));
        assert_eq!(
            search_single.payload["data"]["matches"][0]["line_number"],
            json!(2)
        );
        assert_eq!(
            search_single.payload["object_generation"],
            json!("core_h11_main_01:t7:1796354951470")
        );

        let search_ep_text =
            execute_with_context(&args(&["search", "core", "needle-hit"]), true, &ctx);
        assert_eq!(search_ep_text.exit_code, exit_code::OK);
        assert!(search_ep_text.stdout.contains("core:t7:2:"));
        assert!(search_ep_text.stdout.contains("needle-hit here"));

        // 6. `hm schema` (JSON + text): admitted projection with blocked local methods + refusal reasons.
        let schema_json = execute_with_context(&args(&["schema"]), false, &ctx);
        assert_eq!(schema_json.exit_code, exit_code::OK);
        assert_eq!(schema_json.payload["runtime"], json!("herdr-core"));
        assert_eq!(
            schema_json.payload["endpoint_identity"],
            json!("core_h11_main_01")
        );
        assert_eq!(
            schema_json.payload["data"]["endpoint_generation"],
            json!(original_ep_gen)
        );
        let schema_methods = schema_json.payload["data"]["methods"].as_array().unwrap();
        assert!(schema_methods.iter().any(|m| {
            m["source"] == json!("herdr_core_hello")
                && m["method"] == json!("terminal.list")
                && m["declared_only"] == json!(true)
        }));
        assert!(schema_methods.iter().any(|m| {
            m["route"] == json!("workstation_local")
                && m["blocked_on_backend"] == json!(true)
                && m["refusal_reason"].as_str().is_some()
        }));
        assert!(!schema_json.stdout.contains(&sock_str));

        let schema_text = execute_with_context(&args(&["schema", "terminal"]), true, &ctx);
        assert_eq!(schema_text.exit_code, exit_code::OK);
        assert!(schema_text.stdout.contains("terminal.list"));

        // 7. `hm status` (JSON + text): reachable Core, unknown Link never claimed ready, no socket path.
        let status_json = execute_with_context(&args(&["status"]), false, &ctx);
        assert_eq!(status_json.exit_code, exit_code::OK);
        assert_eq!(status_json.payload["runtime"], json!("herdr-core"));
        assert_eq!(
            status_json.payload["endpoint_identity"],
            json!("core_h11_main_01")
        );
        assert_eq!(
            status_json.payload["data"]["endpoint_generation"],
            json!(original_ep_gen)
        );
        assert_eq!(status_json.payload["data"]["live_terminals"], json!(2));
        assert_eq!(status_json.payload["data"]["link_health"], json!("unknown"));
        assert_eq!(status_json.payload["data"]["ready"], json!(false));
        assert!(!status_json.stdout.contains(&sock_str));

        let status_text = execute_with_context(&args(&["status"]), true, &ctx);
        assert_eq!(status_text.exit_code, exit_code::OK);
        assert!(
            status_text
                .stdout
                .contains("endpoint_identity: core_h11_main_01")
        );
        assert!(status_text.stdout.contains("link_health: unknown"));
        assert!(status_text.stdout.contains("ready: false"));
        assert!(!status_text.stdout.contains(&sock_str));

        // 8. Core restart (same core.id + address + created_ms, new socket inode -> new endpoint_generation):
        //    `hm get <old_ref>` and `hm read <old_ref>` re-resolve and flag `endpoint_generation_changed: true`.
        let restarted_state = server.state.lock().unwrap().clone();
        let staging_path = root.join("core-restarted.sock");
        let _restarted_server =
            FakeCoreServer::start_replacing(&sock_path, &staging_path, restarted_state);
        drop(server);

        let get_after_restart = execute_with_context(&args(&["get", &original_ref]), false, &ctx);
        assert_eq!(get_after_restart.exit_code, exit_code::OK);
        assert_eq!(
            get_after_restart.payload["data"]["endpoint_generation_changed"],
            json!(true)
        );
        assert_eq!(
            get_after_restart.payload["data"]["previous_endpoint_generation"],
            json!(original_ep_gen)
        );
        let new_ep_gen = get_after_restart.payload["data"]["endpoint_generation"]
            .as_str()
            .unwrap();
        assert_ne!(new_ep_gen, original_ep_gen);

        let read_after_restart_text =
            execute_with_context(&args(&["read", &original_ref]), true, &ctx);
        assert_eq!(read_after_restart_text.exit_code, exit_code::OK);
        assert_eq!(
            read_after_restart_text.payload["data"]["endpoint_generation_changed"],
            json!(true)
        );
        assert!(
            read_after_restart_text
                .stdout
                .contains("endpoint_generation_changed=true")
        );
        assert!(read_after_restart_text.stdout.contains("build ok"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_core_readonly_failure_and_refusal_paths_with_fake_core_socket() {
        use fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };

        let root = temp_socket_dir("h11-fail");
        let sock_path = root.join("core.sock");
        let sock_str = sock_path.to_string_lossy().into_owned();
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);

        let server = FakeCoreServer::start(
            &sock_path,
            FakeCoreState {
                core_id: "core_h11_fail_01".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "hello world\n".to_owned())],
            },
        );
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone());

        // Obtain a valid baseline terminal_ref and endpoint_generation first.
        let baseline = execute_with_context(&args(&["get", "core:t7"]), false, &ctx);
        assert_eq!(baseline.exit_code, exit_code::OK);
        let valid_ref = baseline.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let valid_ep_gen = baseline.payload["data"]["endpoint_generation"]
            .as_str()
            .unwrap()
            .to_owned();

        // 1. Stale terminal_ref: created_ms mismatch (replaced terminal) -> `stale_target`, exit 1.
        let stale_created_ref = valid_ref.replace("1796354951470", "1796354951000");
        let stale_created = execute_with_context(&args(&["get", &stale_created_ref]), false, &ctx);
        assert_eq!(stale_created.exit_code, exit_code::FAILED);
        assert_eq!(stale_created.payload["ok"], json!(false));
        assert_eq!(stale_created.payload["code"], json!("stale_target"));
        assert_eq!(stale_created.payload["fallback_allowed"], json!(false));

        // 2. Stale terminal_ref: terminal removed (not_found) -> `stale_target`, exit 1.
        let missing_ref = valid_ref.replace("|t7|", "|t99|");
        let stale_missing = execute_with_context(&args(&["read", &missing_ref]), false, &ctx);
        assert_eq!(stale_missing.exit_code, exit_code::FAILED);
        assert_eq!(stale_missing.payload["code"], json!("stale_target"));
        assert_eq!(stale_missing.payload["fallback_allowed"], json!(false));

        // 3. Stale terminal_ref: core.id changed -> `stale_generation`, exit 1.
        {
            let mut st = server.state.lock().unwrap();
            st.core_id = "core_h11_wiped_02".to_owned();
        }
        let stale_core_id = execute_with_context(&args(&["get", &valid_ref]), false, &ctx);
        assert_eq!(stale_core_id.exit_code, exit_code::FAILED);
        assert_eq!(stale_core_id.payload["code"], json!("stale_generation"));
        assert_eq!(stale_core_id.payload["fallback_allowed"], json!(false));

        // Restore core_id and verify strict `--expected-generation` fails on mismatch.
        {
            let mut st = server.state.lock().unwrap();
            st.core_id = "core_h11_fail_01".to_owned();
        }
        let wrong_expected = execute_with_context(
            &args(&[
                "read",
                "t7",
                "--expected-generation",
                &valid_ep_gen.replace("core_h11_fail_01", "other_core"),
            ]),
            false,
            &ctx,
        );
        assert_eq!(wrong_expected.exit_code, exit_code::FAILED);
        assert_eq!(wrong_expected.payload["code"], json!("stale_generation"));

        // 4. Capability refusal: hello.methods omits required methods -> exit 3, ZERO business RPCs!
        {
            let mut st = server.state.lock().unwrap();
            st.methods = vec!["templates.list".to_owned()];
        }
        let rpcs_before_cap = server.business_rpc_count();

        for (cmd_args, is_tty) in [
            (vec!["ls"], false),
            (vec!["get", "t7"], false),
            (vec!["read", "core:t7"], true),
            (vec!["search", "core", "hello"], false),
            (vec!["search", "core:t7", "hello"], false),
            (vec!["status"], false),
            (vec!["status"], true),
        ] {
            let resp = execute_with_context(&args(&cmd_args), is_tty, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 for capability refusal on {cmd_args:?}, got payload={}",
                resp.payload
            );
            assert_eq!(resp.payload["ok"], json!(false));
            assert_eq!(
                resp.payload["code"],
                json!("runtime_capability_unsupported")
            );
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
            if is_tty {
                assert!(resp.stderr.contains("runtime_capability_unsupported"));
            }
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_cap,
            "capability refusal must happen before any business RPC"
        );

        // Also test `hm search core:t7` when `terminal.get` is present but `terminal.read` is absent.
        {
            let mut st = server.state.lock().unwrap();
            st.methods = vec!["terminal.get".to_owned(), "terminal.list".to_owned()];
        }
        let search_no_read =
            execute_with_context(&args(&["search", "core:t7", "hello"]), false, &ctx);
        assert_eq!(
            search_no_read.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            search_no_read.payload["code"],
            json!("runtime_capability_unsupported")
        );

        // 5. No TUI fallback, bare search refusal, and cross-device refusal (zero RPCs).
        let rpcs_before_refusals = server.business_rpc_count();
        for non_core_args in [
            &["get", "tui:w1:p1"][..],
            &["read", "tmux:%1"][..],
            &["ls", "tui"][..],
            &["search", "bare-query-no-selector"][..],
            &["search", "tui:w1:p1", "needle"][..],
        ] {
            let resp = execute_with_context(&args(non_core_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 for {non_core_args:?}"
            );
            assert_eq!(resp.payload["code"], json!("unsupported"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        for cross_args in [
            &["--on", "dev_other", "ls"][..],
            &["get", "dev_other/t7"][..],
            &["--on", "dev_other", "status"][..],
            &["--on", "dev_other", "schema"][..],
        ] {
            let resp = execute_with_context(&args(cross_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 for {cross_args:?}"
            );
            assert_eq!(resp.payload["code"], json!("cross_machine_unsupported"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_refusals,
            "non-Core and cross-device refusals must not contact the local Core socket"
        );

        // 6. Unreachable Core socket -> exit 5, no TUI fallback, raw socket path redacted.
        drop(server);
        let _ = std::fs::remove_file(&sock_path);
        let unreachable_json = execute_with_context(&args(&["status"]), false, &ctx);
        assert_eq!(unreachable_json.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(
            unreachable_json.payload["code"],
            json!("herdr_core_unreachable")
        );
        assert_eq!(unreachable_json.payload["fallback_allowed"], json!(false));
        assert!(!unreachable_json.stdout.contains(&sock_str));

        let unreachable_text = execute_with_context(&args(&["ls"]), true, &ctx);
        assert_eq!(unreachable_text.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert!(!unreachable_text.stderr.contains(&sock_str));

        let _ = std::fs::remove_dir_all(&root);
    }
}
