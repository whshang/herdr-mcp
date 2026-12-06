//! `hm` everyday terminal and workstation CLI entrypoint and output contract (H1-0).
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
//! - All errors reuse the existing `herdr-mcp` tool JSON response shape
//!   (`ok`, `code`, `message`, `delivery_state`, `retryable`,
//!   `fallback_allowed`, plus `next_step`) and map deterministically to exit
//!   codes `0..=5`. `delivery_state == "unknown"` never exits `0`.
//! - Outputs redact secret-like keys and raw socket paths before printing.

use serde_json::{Map, Value, json};
use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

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
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "get",
        alias: Some("terminal get"),
        usage: "get <target>",
        summary: "show one terminal and its generation",
        status: CommandStatus::Planned,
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
        status: CommandStatus::Planned,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "search",
        alias: Some("terminal search"),
        usage: "search [selector] <query>",
        summary: "search terminal output (explicit selector for Core/TUI)",
        status: CommandStatus::Planned,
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
        usage: "schema",
        summary: "print admitted backend method schema",
        status: CommandStatus::Planned,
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
        status: CommandStatus::Planned,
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
        return dispatch_planned_spec(spec, &rest[1..], on_device, format);
    }

    if let Some(spec) = find_spec(verb) {
        return dispatch_planned_spec(spec, rest, on_device, format);
    }

    unknown_command_response(verb, format)
}

fn dispatch_planned_spec(
    spec: &'static CommandSpec,
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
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

    let endpoint_identity = source.remove("endpoint_identity").unwrap_or(Value::Null);
    let object_generation = source.remove("object_generation").unwrap_or(Value::Null);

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
        | "timeout"
        | "transport_interrupted"
        | "transport_error"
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
        "stale_target" => {
            "Re-fetch the current target identity and generation before retrying.".to_owned()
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
                if payload.get("command").and_then(Value::as_str) == Some("help") {
                    return (render_help_text(payload), String::new());
                }
                let mut out = String::new();
                if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                    out.push_str(msg);
                    out.push('\n');
                }
                (out, String::new())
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
        let planned_piped = execute(&args(&["read", "core:t7"]), false);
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

        let planned_tty = execute(&args(&["ls"]), true);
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
}
