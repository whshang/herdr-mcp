//! `hm` everyday terminal and workstation CLI entrypoint, output contract (H1-0),
//! local Core read-only verbs (H1-1), unified TUI/tmux/Rex read-only projection
//! with `--on` / `<device>/<target>` selector resolution (H1-2), and local Core
//! write and `herdr_exec` execution (H1-3).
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
//! - Local read-only verbs (`ls`, `get`, `read`, `search`) unify built-in
//!   Herdr Core, built-in Herdr TUI, and registered `config.terminals.{tmux,rex}`
//!   endpoints by reusing `terminal_router` (`resolve_builtin_core_config`,
//!   `resolve_builtin_tui_config`, `terminal_readonly_{list,get,read,search}_for_cli`),
//!   `core_terminal`, `tui_terminal`, `tmux_terminal`, and `rex_terminal`.
//!   `ls` without a selector returns metadata only (no screen body/preview/argv/socket path);
//!   bare `search <query>` searches only registered tmux/Rex endpoints (never Core/TUI);
//!   mixed endpoints fail closed before touching any socket or subprocess.
//! - Local Core write verbs (`run`, `send`, `keys`) reuse `core_terminal`
//!   (`handle_run`, `handle_send`, `handle_keys`, `send_core_terminal_rpc`,
//!   `CoreCreationReceipt` / `CoreSpawnGapRecord`, `open_default_state_store`,
//!   submit/interrupt gates) and `mutation::check_global` (`HERDR_MCP_READONLY`).
//!   Writes require a matching creation receipt, refuse non-Core/cross-device
//!   targets with zero business RPCs, and preserve lost responses as `unknown`
//!   (exit 4, no retry/replay).
//! - Local `exec` reuses `mutation::check_global`, `utility_exec::core_protected_root_refusal`,
//!   `core_topology::exec_snapshot_with_store` (`HerdrCoreClient::list_terminals_and_workspace_layout`
//!   and `core_terminal::list_runtime_core_ownership`), `ExecRegistry::new_with_client`, and
//!   `utility_exec::run_durable_for_core`; macOS TCC-protected roots remain refused pre-launch.
//! - `--on <device>` and `<device>/<target>` selectors are parsed, validated, and
//!   resolved (preserving target namespaces without rewriting `tui:`/`core:`);
//!   conflicting `--on` + `<device>/<target>` fails with `invalid_target` (exit 2),
//!   and cross-device execution returns stable `unsupported` (exit 3) with zero
//!   local fallback until H1-5.
//! - Local `schema` and `status` reuse `runtime_adapter`
//!   (`HerdrCoreClient`, `herdr_core_methods`, `herdr_core_explicit_readonly_call`,
//!   `RuntimeCapabilities`, `herdr_core_local_method_refusal`).
//! - All errors reuse the existing `herdr-mcp` tool JSON response shape
//!   (`ok`, `code`, `message`, `delivery_state`, `retryable`,
//!   `fallback_allowed`, plus `next_step`) and map deterministically to exit
//!   codes `0..=5`. `delivery_state == "unknown"` never exits `0`.
//! - Outputs redact secret-like keys and raw socket paths before printing.

use crate::config::{
    Config, TerminalsConfig, normalize_device_id, validate_terminal_endpoint_alias,
};
use crate::core_terminal::{self, CORE_BUILTIN_ALIAS, CORE_REF_PREFIX, CoreEndpointConfig};
use crate::core_topology;
use crate::exec_sessions::ExecRegistry;
use crate::mutation;
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    CORE_STATUS_METHOD, TERMINAL_KEYS_METHOD, TERMINAL_RUN_METHOD, TERMINAL_SEARCH_METHOD,
    TERMINAL_SEND_METHOD,
};
use crate::projects;
use crate::rex_terminal;
use crate::runtime_adapter::{
    self, EnvOverrides, HC_TERMINAL_READ_DEFAULT_LINES, HC_TERMINAL_READ_DEFAULT_MAX_BYTES,
    HC_TERMINAL_READ_MAX_BYTES, HC_TERMINAL_READ_MAX_LINES, HerdrCoreClient, RuntimeBackend,
    RuntimeBackendSelection, RuntimeCapabilities,
};
use crate::state_store::StateStore;
use crate::terminal_router::{
    self, TERMINAL_OVERALL_DEADLINE, resolve_builtin_core_config, resolve_builtin_tui_config,
};
use crate::tmux_terminal::{self, ReadSource};
use crate::tui_terminal::{self, TUI_BUILTIN_ALIAS, TUI_REF_PREFIX, TuiEndpointConfig};
use crate::utility_exec;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const HM_LIST_DEFAULT_LIMIT: usize = 100;
const HM_LIST_MAX_LIMIT: usize = 200;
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
        status: CommandStatus::Implemented,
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
        status: CommandStatus::Implemented,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "keys",
        alias: Some("terminal keys"),
        usage: "keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
        summary: "press keys with explicit submit/interrupt gates",
        status: CommandStatus::Implemented,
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
        status: CommandStatus::Implemented,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSelectorSource {
    FlagOn,
    InlinePrefix,
}

impl DeviceSelectorSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FlagOn => "flag_on",
            Self::InlinePrefix => "inline_prefix",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSelectorKind {
    DeviceId,
    DeviceName,
}

impl DeviceSelectorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeviceId => "device_id",
            Self::DeviceName => "device_name",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDeviceSelector {
    pub raw_device: String,
    pub normalized_device: String,
    pub kind: DeviceSelectorKind,
    pub source: DeviceSelectorSource,
}

impl ResolvedDeviceSelector {
    pub fn resolve(raw_device: &str, source: DeviceSelectorSource) -> Self {
        match normalize_device_id(raw_device) {
            Ok(normalized) => Self {
                raw_device: raw_device.to_owned(),
                normalized_device: normalized,
                kind: DeviceSelectorKind::DeviceId,
                source,
            },
            Err(_) => Self {
                raw_device: raw_device.to_owned(),
                normalized_device: raw_device.to_owned(),
                kind: DeviceSelectorKind::DeviceName,
                source,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTarget {
    pub device: Option<String>,
    pub device_source: Option<DeviceSelectorSource>,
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
    /// - Canonical typed targets: `core:<addr>`, `tui:<w:p>`, `tmux:%<pane>` /
    ///   `tmux:<session>:<window>.<pane>`, `rex:session:<uuid>[/block:<uuid>]` /
    ///   `rex:<alias>/<session>[/<block>]`
    /// - Opaque generation-bound refs: `core_ref_v1|*`, `tui_ref_v1|*`,
    ///   `tmux_ref_v1|*`, `rex_ref_v1|*`, `herdr_ref_*`
    /// - Cross-device: `<device>/<target>` or `--on <device> <target>`
    /// - Providing BOTH `--on <device>` and `<device>/<target>` is rejected.
    /// - Bare `w1:p1` is rejected (`tui:w1:p1` is required).
    pub fn parse(raw: &str, on_device: Option<&str>) -> Result<Self, TargetError> {
        let default_next = "Use a local target like 't7', 'core:t7', 'tui:w1:p1', 'tmux:%0', 'rex:session:<uuid>/block:<uuid>', or a cross-device target '<device>/<target>' (or '--on <device> <target>').".to_owned();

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

        let (device, device_source) = if let Some(dev) = inline_device {
            (
                Some(dev.to_owned()),
                Some(DeviceSelectorSource::InlinePrefix),
            )
        } else if let Some(dev) = on_device {
            (Some(dev.to_owned()), Some(DeviceSelectorSource::FlagOn))
        } else {
            (None, None)
        };
        let canonical = match &device {
            Some(dev) => format!("{dev}/{local_part}"),
            None => local_part.to_owned(),
        };
        Ok(Self {
            device,
            device_source,
            local: local_part.to_owned(),
            canonical,
        })
    }

    pub fn resolved_device(&self) -> Option<ResolvedDeviceSelector> {
        let dev = self.device.as_deref()?;
        let source = self.device_source.unwrap_or(DeviceSelectorSource::FlagOn);
        Some(ResolvedDeviceSelector::resolve(dev, source))
    }
}

fn split_inline_device(raw: &str) -> (Option<&str>, &str) {
    // Opaque refs and canonical scheme-prefixed local targets own any internal
    // `/` (e.g. `rex:<session>/<block>` or invalid `tui:mac/w1:p1`), so never
    // mistake a scheme prefix for a `<device>/` selector.
    if is_opaque_ref_prefix(raw)
        || raw.starts_with("core:")
        || raw.starts_with("tui:")
        || raw.starts_with("tmux:")
        || raw.starts_with("rex:")
    {
        return (None, raw);
    }
    match raw.split_once('/') {
        Some((device, rest)) => (Some(device), rest),
        None => (None, raw),
    }
}

fn is_opaque_ref_prefix(value: &str) -> bool {
    value.starts_with(CORE_REF_PREFIX)
        || value.starts_with(TUI_REF_PREFIX)
        || value.starts_with("tmux_ref_v1|")
        || value.starts_with("rex_ref_v1|")
        || value.starts_with("herdr_ref_")
}

fn classify_target_namespace(local: &str) -> &'static str {
    if local.starts_with("core:") || local.starts_with(CORE_REF_PREFIX) {
        "core"
    } else if local.starts_with("tui:") || local.starts_with(TUI_REF_PREFIX) {
        "tui"
    } else if local.starts_with("tmux:") || local.starts_with("tmux_ref_v1|") {
        "tmux"
    } else if local.starts_with("rex:") || local.starts_with("rex_ref_v1|") {
        "rex"
    } else if local.starts_with("herdr_ref_") {
        "device_ref"
    } else {
        "short"
    }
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

fn validate_local_target(local: &str) -> Result<(), (String, Option<String>)> {
    if local.is_empty() {
        return Err(("terminal address must not be empty".to_owned(), None));
    }
    if local.len() > 512 {
        return Err(("terminal address is too long".to_owned(), None));
    }
    if local
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err((
            "terminal address must not contain whitespace or control characters".to_owned(),
            None,
        ));
    }
    if local.starts_with(CORE_REF_PREFIX) {
        return core_terminal::parse_core_terminal_ref(local)
            .map(|_| ())
            .map_err(|err| {
                (
                    err.message,
                    Some("Pass a valid 6-segment core_ref_v1|core|<core_id>|<endpoint_generation>|<address>|<created_ms> returned by 'hm ls' or 'hm get'.".to_owned()),
                )
            });
    }
    if local.starts_with(TUI_REF_PREFIX) {
        return tui_terminal::parse_tui_terminal_ref(local)
            .map(|_| ())
            .map_err(|err| {
                (
                    err.message,
                    Some("Pass a valid 6-segment tui_ref_v1|tui|<endpoint_identity>|<endpoint_generation>|<pane_id>|<terminal_id> returned by 'hm ls' or 'hm get'.".to_owned()),
                )
            });
    }
    if local.starts_with("tmux_ref_v1|") {
        return tmux_terminal::parse_terminal_ref(local)
            .map(|_| ())
            .map_err(|err| {
                (
                    err.message,
                    Some("Pass a valid tmux_ref_v1 returned by 'hm ls' or 'hm get'.".to_owned()),
                )
            });
    }
    if local.starts_with("rex_ref_v1|") {
        return rex_terminal::parse_terminal_ref(local)
            .map(|_| ())
            .map_err(|err| {
                (
                    err.message,
                    Some("Pass a valid rex_ref_v1 returned by 'hm ls' or 'hm get'.".to_owned()),
                )
            });
    }
    if let Some(after) = local.strip_prefix("herdr_ref_") {
        if after.is_empty() {
            return Err((
                "opaque reference payload must not be empty".to_owned(),
                None,
            ));
        }
        return Ok(());
    }
    if local.starts_with("core:") {
        return core_terminal::parse_core_target(local)
            .map(|_| ())
            .map_err(|err| (err.message, None));
    }
    if local.starts_with("tui:") {
        return tui_terminal::parse_tui_target(local)
            .map(|_| ())
            .map_err(|err| (err.message, None));
    }
    if local.starts_with("tmux:") {
        return tmux_terminal::parse_tmux_target(local)
            .map(|_| ())
            .map_err(|err| (err.message, None));
    }
    if local.starts_with("rex:") {
        return rex_terminal::parse_rex_target_selector(local)
            .map(|_| ())
            .map_err(|err| (err.message, None));
    }
    if local.contains('/') {
        return Err((
            "unexpected '/' in terminal address (use '<device>/<target>' or 'rex:<session>/<block>')".to_owned(),
            None,
        ));
    }
    if let Some((prefix, suffix)) = local.split_once(':') {
        if prefix.starts_with('w') && suffix.starts_with('p') {
            return Err((
                "bare '<workspace>:<pane>' target is not allowed; specify the 'tui:' namespace"
                    .to_owned(),
                Some(format!(
                    "Use 'tui:{}' for a TUI pane or 'core:<terminal>' for a Core terminal.",
                    sanitize_for_message(local)
                )),
            ));
        }
        return Err((
            "unknown target namespace (supported namespaces: 'core:', 'tui:', 'tmux:', 'rex:')"
                .to_owned(),
            None,
        ));
    }
    if !is_short_id(local) {
        return Err((
            "short terminal address must start with an ASCII letter or digit and contain only ASCII letters, digits, '_', '-', or '.'".to_owned(),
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

/// Injectable local endpoint context for `hm` read-only and Core write/exec
/// verbs (H1-1 + H1-2 + H1-3).
///
/// Reuses `terminal_router::resolve_builtin_core_config`,
/// `terminal_router::resolve_builtin_tui_config`, and `Config::terminals`
/// (`tmux`/`rex` registries) without mutating config or service state.
#[derive(Debug, Clone)]
pub(crate) struct HmLocalCoreContext {
    pub(crate) terminals: TerminalsConfig,
    pub(crate) core_config: CoreEndpointConfig,
    pub(crate) tui_config: TuiEndpointConfig,
    pub(crate) backend_selection: Option<RuntimeBackendSelection>,
    pub(crate) config_error: Option<String>,
    pub(crate) tmux_bin_override: Option<PathBuf>,
    pub(crate) state_dir_override: Option<PathBuf>,
}

impl HmLocalCoreContext {
    pub(crate) fn from_process() -> Self {
        let paths = match RuntimePaths::discover() {
            Ok(paths) => paths,
            Err(error) => {
                return Self {
                    terminals: TerminalsConfig::default(),
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    tui_config: TuiEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                    tmux_bin_override: None,
                    state_dir_override: None,
                };
            }
        };
        let config = match Config::read_only_for_instance(&paths.config_file, &paths.instance) {
            Ok((cfg, _)) => cfg,
            Err(error) => {
                return Self {
                    terminals: TerminalsConfig::default(),
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    tui_config: TuiEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                    tmux_bin_override: None,
                    state_dir_override: None,
                };
            }
        };
        let env = match EnvOverrides::from_process() {
            Ok(env) => env,
            Err(error) => {
                return Self {
                    terminals: TerminalsConfig::default(),
                    core_config: CoreEndpointConfig::Unconfigured(error.clone()),
                    tui_config: TuiEndpointConfig::Unconfigured(error.clone()),
                    backend_selection: None,
                    config_error: Some(error),
                    tmux_bin_override: None,
                    state_dir_override: None,
                };
            }
        };
        let explicit = config.runtime_backend != RuntimeBackend::Tui
            || config.runtime_herdr_core_socket.is_some();
        let backend_selection =
            runtime_adapter::resolve_backend_selection_with_env(Some(&config), explicit, &env).ok();
        let core_config = resolve_builtin_core_config(&config);
        let tui_config = resolve_builtin_tui_config();
        Self {
            terminals: config.terminals,
            core_config,
            tui_config,
            backend_selection,
            config_error: None,
            tmux_bin_override: None,
            state_dir_override: None,
        }
    }

    pub(crate) fn resolve_state_dir(&self) -> Result<PathBuf, String> {
        if let Some(dir) = &self.state_dir_override {
            return Ok(dir.clone());
        }
        if let Some(dir) = std::env::var_os("HERDR_MCP_STATE_DIR") {
            return Ok(PathBuf::from(dir));
        }
        let paths = RuntimePaths::discover()?;
        Ok(paths.dev_state_dir.join("candidate"))
    }

    pub(crate) fn open_state_store(&self) -> Result<StateStore, String> {
        if let Some(dir) = &self.state_dir_override {
            return StateStore::open_in_dir(dir, "state");
        }
        core_terminal::open_default_state_store()
    }

    #[cfg(test)]
    pub(crate) fn for_core_socket(socket_path: PathBuf) -> Self {
        Self {
            terminals: TerminalsConfig::default(),
            core_config: CoreEndpointConfig::Configured(socket_path.clone()),
            tui_config: TuiEndpointConfig::Disabled,
            backend_selection: Some(RuntimeBackendSelection {
                backend: RuntimeBackend::HerdrCore,
                source: "hm_test",
                herdr_core_socket: Some(socket_path),
            }),
            config_error: None,
            tmux_bin_override: None,
            state_dir_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_core_socket_with_state_dir(socket_path: PathBuf, state_dir: PathBuf) -> Self {
        let mut ctx = Self::for_core_socket(socket_path);
        ctx.state_dir_override = Some(state_dir);
        ctx
    }

    #[cfg(test)]
    pub(crate) fn for_unified(
        terminals: TerminalsConfig,
        core_config: CoreEndpointConfig,
        tui_config: TuiEndpointConfig,
        tmux_bin_override: Option<PathBuf>,
    ) -> Self {
        let herdr_core_socket = match &core_config {
            CoreEndpointConfig::Configured(path) => Some(path.clone()),
            _ => None,
        };
        let backend_selection = Some(RuntimeBackendSelection {
            backend: if core_config.is_enabled() {
                RuntimeBackend::HerdrCore
            } else {
                RuntimeBackend::Tui
            },
            source: "hm_test_unified",
            herdr_core_socket,
        });
        Self {
            terminals,
            core_config,
            tui_config,
            backend_selection,
            config_error: None,
            tmux_bin_override,
            state_dir_override: None,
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
            "run" => handle_run(rest, on_device, format, ctx),
            "ls" => handle_ls(rest, on_device, format, ctx),
            "get" => handle_get(rest, on_device, format, ctx),
            "read" => handle_read(rest, on_device, format, ctx),
            "search" => handle_search(rest, on_device, format, ctx),
            "send" => handle_send(rest, on_device, format, ctx),
            "keys" => handle_keys(rest, on_device, format, ctx),
            "exec" => handle_exec(rest, on_device, format, ctx),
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
// H1-1 + H1-2: Unified local read-only verbs (`ls`, `get`, `read`, `search`, `schema`, `status`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalSingleTarget {
    /// Canonical target (`core:<addr>`, `tui:<w:p>`, `tmux:...`, `rex:...`),
    /// preserving the caller's raw input (`t7` -> canonical `core:t7`).
    Target { raw: String, canonical: String },
    /// Opaque generation-bound reference (`core_ref_v1|`, `tui_ref_v1|`,
    /// `tmux_ref_v1|`, `rex_ref_v1|`).
    Ref { raw: String },
}

impl LocalSingleTarget {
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

fn invalid_target_response(
    command: &str,
    target: Option<&str>,
    message: impl Into<String>,
    next_step: impl Into<String>,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "invalid_target",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": message.into(),
        "next_step": next_step.into(),
    });
    project_tool_response(command, target, raw, format)
}

/// Stable `unsupported` refusal (exit 3) for parsed/resolved `--on <device>`
/// and `<device>/<target>` selectors until H1-5 implements cross-device read
/// transport. Preserves target namespace and never falls back to local.
fn cross_device_unsupported_response(
    command: &str,
    device: &ResolvedDeviceSelector,
    local_target: Option<&str>,
    target_namespace: &'static str,
    endpoint_hint: Option<&str>,
    canonical_target: &str,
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
            "cross-device routing to '{}' is not yet implemented for 'hm {command}'; local fallback is forbidden",
            sanitize_for_message(&device.normalized_device)
        ),
        "next_step": "Run against a local endpoint without '--on' or '<device>/' (cross-device read arrives in H1-5).",
        "data": {
            "reason": "cross_device_routing_unimplemented",
            "resolved_selector": {
                "device": device.normalized_device,
                "raw_device": device.raw_device,
                "device_selector_kind": device.kind.as_str(),
                "selector_source": device.source.as_str(),
                "local_target": local_target,
                "target_namespace": target_namespace,
                "endpoint": endpoint_hint,
                "canonical_target": canonical_target,
            }
        }
    });
    project_tool_response(command, Some(canonical_target), raw, format)
}

fn ensure_local_config_loaded(
    command: &str,
    target: Option<&str>,
    ctx: &HmLocalCoreContext,
    format: OutputFormat,
) -> Result<(), HmResponse> {
    if let Some(error) = ctx.config_error.as_deref() {
        let raw = json!({
            "ok": false,
            "code": "config_invalid",
            "runtime": "terminal",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!("cannot load local runtime configuration: {error}"),
            "next_step": "Run 'herdr-mcp doctor' to inspect local configuration and active runtime ownership.",
        });
        return Err(project_tool_response(command, target, raw, format));
    }
    Ok(())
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

fn parse_endpoint_flag(
    command: &str,
    raw_value: &str,
    format: OutputFormat,
) -> Result<String, HmResponse> {
    validate_terminal_endpoint_alias(raw_value, "endpoint").map_err(|reason| {
        invalid_target_response(
            command,
            Some(raw_value),
            format!("invalid '--endpoint': {reason}"),
            "Pass 'core', 'tui', or a registered tmux/rex endpoint alias to '--endpoint'.",
            format,
        )
    })?;
    Ok(raw_value.to_owned())
}

fn validate_endpoint_namespace_compat(
    command: &str,
    raw_target: &str,
    target_namespace: &str,
    endpoint_flag: Option<&str>,
    ctx: &HmLocalCoreContext,
    format: OutputFormat,
) -> Result<(), HmResponse> {
    let Some(ep) = endpoint_flag else {
        return Ok(());
    };
    let conflict = match target_namespace {
        "short" | "core" => ep != CORE_BUILTIN_ALIAS,
        "tui" => ep != TUI_BUILTIN_ALIAS,
        "tmux" => {
            ep == CORE_BUILTIN_ALIAS
                || ep == TUI_BUILTIN_ALIAS
                || (!ctx.terminals.tmux.contains_key(ep) && ctx.terminals.rex.contains_key(ep))
        }
        "rex" => {
            ep == CORE_BUILTIN_ALIAS
                || ep == TUI_BUILTIN_ALIAS
                || (!ctx.terminals.rex.contains_key(ep) && ctx.terminals.tmux.contains_key(ep))
        }
        _ => false,
    };
    if conflict {
        return Err(invalid_target_response(
            command,
            Some(raw_target),
            format!(
                "conflicting target hints: '--endpoint {}' does not match target '{}'",
                sanitize_for_message(ep),
                sanitize_for_message(raw_target)
            ),
            "Omit '--endpoint' or pass the endpoint alias that matches the target namespace.",
            format,
        ));
    }
    Ok(())
}

fn parse_single_target_for_verb(
    command: &str,
    raw: &str,
    on_device: Option<&str>,
    endpoint_flag: Option<&str>,
    ctx: &HmLocalCoreContext,
    format: OutputFormat,
) -> Result<LocalSingleTarget, HmResponse> {
    let parsed = match ParsedTarget::parse(raw, on_device) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Err(invalid_target_response(
                command,
                Some(&err.raw),
                err.message,
                err.next_step,
                format,
            ));
        }
    };
    let namespace = classify_target_namespace(&parsed.local);
    validate_endpoint_namespace_compat(command, raw, namespace, endpoint_flag, ctx, format)?;

    if let Some(resolved_dev) = parsed.resolved_device() {
        return Err(cross_device_unsupported_response(
            command,
            &resolved_dev,
            Some(&parsed.local),
            namespace,
            endpoint_flag,
            &parsed.canonical,
            format,
        ));
    }

    if parsed.local.starts_with("herdr_ref_") {
        return Err(invalid_target_response(
            command,
            Some(&parsed.local),
            "device-bound 'herdr_ref_*' is not a local terminal_ref",
            "Pass a local target ('t7', 'core:t7', 'tui:w1:p1', 'tmux:%0', 'rex:...') or terminal_ref ('core_ref_v1|...', 'tui_ref_v1|...', 'tmux_ref_v1|...', 'rex_ref_v1|...').",
            format,
        ));
    }

    if parsed.local.starts_with(CORE_REF_PREFIX)
        || parsed.local.starts_with(TUI_REF_PREFIX)
        || parsed.local.starts_with("tmux_ref_v1|")
        || parsed.local.starts_with("rex_ref_v1|")
    {
        return Ok(LocalSingleTarget::Ref { raw: parsed.local });
    }

    if parsed.local.starts_with("core:")
        || parsed.local.starts_with("tui:")
        || parsed.local.starts_with("tmux:")
        || parsed.local.starts_with("rex:")
    {
        return Ok(LocalSingleTarget::Target {
            raw: parsed.local.clone(),
            canonical: parsed.local,
        });
    }

    // Bare short address (`t7`) resolves to local Core (`core:t7`), never
    // silently rewritten to TUI/tmux/Rex.
    let canonical = format!("core:{}", parsed.local);
    if let Err(err) = core_terminal::parse_core_target(&canonical) {
        return Err(invalid_target_response(
            command,
            Some(raw),
            err.message,
            "Use 't7', 'core:t7', 'tui:w1:p1', 'tmux:%0', or 'rex:session:<uuid>/block:<uuid>'.",
            format,
        ));
    }
    Ok(LocalSingleTarget::Target {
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
    sanitize_socket_in_value_str(value, raw_socket.as_ref(), "<core-socket>")
}

fn sanitize_context_sockets(mut value: Value, ctx: &HmLocalCoreContext) -> Value {
    if let CoreEndpointConfig::Configured(path) = &ctx.core_config {
        let raw = path.to_string_lossy();
        if !raw.is_empty() {
            value = sanitize_socket_in_value_str(value, raw.as_ref(), "<core-socket>");
        }
    }
    if let TuiEndpointConfig::Configured(path) = &ctx.tui_config {
        let raw = path.to_string_lossy();
        if !raw.is_empty() {
            value = sanitize_socket_in_value_str(value, raw.as_ref(), "<tui-socket>");
        }
    }
    for socket in ctx.terminals.tmux.values() {
        if !socket.is_empty() {
            value = sanitize_socket_in_value_str(value, socket.as_str(), "<tmux-socket>");
        }
    }
    for socket in ctx.terminals.rex.values() {
        if !socket.is_empty() {
            value = sanitize_socket_in_value_str(value, socket.as_str(), "<rex-socket>");
        }
    }
    value
}

fn sanitize_socket_in_value_str(value: Value, raw_socket: &str, placeholder: &str) -> Value {
    match value {
        Value::String(text) if text.contains(raw_socket) => {
            Value::String(text.replace(raw_socket, placeholder))
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, sanitize_socket_in_value_str(v, raw_socket, placeholder)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| sanitize_socket_in_value_str(item, raw_socket, placeholder))
                .collect(),
        ),
        other => other,
    }
}

fn is_registered_endpoint_alias(ctx: &HmLocalCoreContext, alias: &str) -> bool {
    ctx.terminals.tmux.contains_key(alias) || ctx.terminals.rex.contains_key(alias)
}

fn is_explicit_terminal_selector(raw: &str) -> bool {
    raw.starts_with("core:")
        || raw.starts_with("tui:")
        || raw.starts_with("tmux:")
        || raw.starts_with("rex:")
        || is_opaque_ref_prefix(raw)
}

/// `hm ls [--all] [--limit <n>] [selector]` / `hm terminal ls ...`
///
/// Reuses `terminal_router::terminal_readonly_list_for_cli` (fanning out across
/// built-in Core/TUI plus registered `config.terminals.{tmux,rex}` endpoints).
/// Without a selector, returns metadata ONLY (no screen body, preview, raw argv,
/// or socket path).
fn handle_ls(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut show_all = false;
    let mut limit: Option<usize> = None;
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
        if !after_double_dash && arg == "--limit" {
            if limit.is_some() {
                return usage_error_response(
                    "ls",
                    on_device,
                    "duplicate '--limit' flag",
                    "Pass '--limit' at most once.",
                    format,
                );
            }
            let Some(val) = rest.get(index + 1) else {
                return usage_error_response(
                    "ls",
                    on_device,
                    "'--limit' requires an integer value",
                    "Usage: hm ls [--all] [--limit <n>] [selector]",
                    format,
                );
            };
            match parse_usize_flag("ls", "--limit", val, 1, HM_LIST_MAX_LIMIT, format) {
                Ok(parsed) => limit = Some(parsed),
                Err(resp) => return resp,
            }
            index += 2;
            continue;
        }
        if !after_double_dash && let Some(val) = arg.strip_prefix("--limit=") {
            if limit.is_some() {
                return usage_error_response(
                    "ls",
                    on_device,
                    "duplicate '--limit' flag",
                    "Pass '--limit' at most once.",
                    format,
                );
            }
            match parse_usize_flag("ls", "--limit", val, 1, HM_LIST_MAX_LIMIT, format) {
                Ok(parsed) => limit = Some(parsed),
                Err(resp) => return resp,
            }
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return usage_error_response(
                "ls",
                on_device,
                format!("unknown option '{}' for 'hm ls'", sanitize_for_message(arg)),
                "Usage: hm ls [--all] [--limit <n>] [selector]",
                format,
            );
        }
        if selector.is_some() {
            return usage_error_response(
                "ls",
                on_device,
                "too many positional arguments for 'hm ls'",
                "Usage: hm ls [--all] [--limit <n>] [selector]",
                format,
            );
        }
        selector = Some(arg.to_owned());
        index += 1;
    }

    let (backend_instance, target_display): (Option<String>, Option<String>) = match selector
        .as_deref()
    {
        None => {
            if let Some(dev) = on_device {
                let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                return cross_device_unsupported_response(
                    "ls",
                    &resolved,
                    None,
                    "all",
                    None,
                    &resolved.normalized_device,
                    format,
                );
            }
            (None, None)
        }
        Some(raw_sel) => {
            if raw_sel.is_empty()
                || raw_sel
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return invalid_target_response(
                    "ls",
                    Some(raw_sel),
                    "endpoint selector must be non-empty without whitespace or control characters",
                    "Run 'hm ls', 'hm ls core', 'hm ls tui', or 'hm ls <registered-alias>'.",
                    format,
                );
            }
            let (inline_dev, local_sel) = split_inline_device(raw_sel);
            if let Some(dev) = inline_dev {
                if on_device.is_some() {
                    return invalid_target_response(
                        "ls",
                        Some(raw_sel),
                        format!(
                            "conflicting target routing: cannot combine '--on' with explicit device selector '{}'",
                            sanitize_for_message(raw_sel)
                        ),
                        "Specify either '--on <device> [selector]' or '<device>/[selector]', not both.",
                        format,
                    );
                }
                if let Err(reason) = validate_device_selector(dev) {
                    return invalid_target_response(
                        "ls",
                        Some(raw_sel),
                        format!(
                            "invalid selector '{}': invalid device prefix '{}': {reason}",
                            sanitize_for_message(raw_sel),
                            sanitize_for_message(dev)
                        ),
                        "Use '<device>/' or '<device>/<endpoint>' with a valid device id or name.",
                        format,
                    );
                }
                let resolved =
                    ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::InlinePrefix);
                if local_sel.is_empty() {
                    let canonical = format!("{}/", resolved.normalized_device);
                    return cross_device_unsupported_response(
                        "ls", &resolved, None, "all", None, &canonical, format,
                    );
                }
                if let Err(reason) = validate_terminal_endpoint_alias(local_sel, "endpoint") {
                    return invalid_target_response(
                        "ls",
                        Some(raw_sel),
                        format!(
                            "invalid endpoint selector '{}': {reason}",
                            sanitize_for_message(local_sel)
                        ),
                        "Use '<device>/', '<device>/core', '<device>/tui', or '<device>/<alias>'.",
                        format,
                    );
                }
                let canonical = format!("{}/{local_sel}", resolved.normalized_device);
                return cross_device_unsupported_response(
                    "ls",
                    &resolved,
                    Some(local_sel),
                    "endpoint",
                    Some(local_sel),
                    &canonical,
                    format,
                );
            }

            if let Some(dev) = on_device {
                if let Err(reason) = validate_terminal_endpoint_alias(local_sel, "endpoint") {
                    return invalid_target_response(
                        "ls",
                        Some(raw_sel),
                        format!(
                            "invalid endpoint selector '{}': {reason}",
                            sanitize_for_message(local_sel)
                        ),
                        "Pass an endpoint alias ('core', 'tui', or a registered tmux/rex alias) to 'hm --on <device> ls [selector]'.",
                        format,
                    );
                }
                let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                let canonical = format!("{}/{local_sel}", resolved.normalized_device);
                return cross_device_unsupported_response(
                    "ls",
                    &resolved,
                    Some(local_sel),
                    "endpoint",
                    Some(local_sel),
                    &canonical,
                    format,
                );
            }

            if is_explicit_terminal_selector(local_sel)
                || local_sel.contains(':')
                || local_sel.contains('|')
                || local_sel.contains('/')
            {
                return invalid_target_response(
                    "ls",
                    Some(local_sel),
                    format!(
                        "'hm ls' expects an endpoint selector, not a single terminal target '{}'",
                        sanitize_for_message(local_sel)
                    ),
                    "Use 'hm get <target>' to inspect a single terminal, or pass 'core', 'tui', or a registered tmux/rex alias to 'hm ls'.",
                    format,
                );
            }

            if let Err(reason) = validate_terminal_endpoint_alias(local_sel, "endpoint") {
                return invalid_target_response(
                    "ls",
                    Some(local_sel),
                    format!(
                        "invalid endpoint selector '{}': {reason}",
                        sanitize_for_message(local_sel)
                    ),
                    "Run 'hm ls', 'hm ls core', 'hm ls tui', or 'hm ls <registered-alias>'.",
                    format,
                );
            }

            (Some(local_sel.to_owned()), Some(local_sel.to_owned()))
        }
    };

    if let Err(resp) = ensure_local_config_loaded("ls", target_display.as_deref(), ctx, format) {
        return resp;
    }

    let mut params = Map::new();
    if let Some(alias) = backend_instance.as_deref() {
        params.insert("backend_instance".to_owned(), json!(alias));
    }
    params.insert(
        "limit".to_owned(),
        json!(limit.unwrap_or(HM_LIST_DEFAULT_LIMIT)),
    );

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = terminal_router::terminal_readonly_list_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &Value::Object(params),
        show_all.then_some(true),
        deadline,
        ctx.tmux_bin_override.as_deref(),
    );
    let mut sanitized = sanitize_context_sockets(raw, ctx);

    // When a single endpoint is selected or is the sole configured local
    // endpoint and it fails, fail closed at the top level rather than returning
    // an empty ok:true list.
    if sanitized.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(endpoints) = sanitized.get("endpoints").and_then(Value::as_array)
        && endpoints.len() == 1
        && endpoints[0].get("ok").and_then(Value::as_bool) == Some(false)
    {
        let first = endpoints[0].clone();
        let failed_runtime = first
            .get("backend_kind")
            .and_then(Value::as_str)
            .unwrap_or("terminal");
        let delivery_state = first
            .get("delivery_state")
            .and_then(Value::as_str)
            .unwrap_or("not_delivered");
        let failed_target = target_display
            .as_deref()
            .or_else(|| first.get("backend_instance").and_then(Value::as_str));
        let failed = json!({
            "ok": false,
            "code": first.get("code").cloned().unwrap_or_else(|| json!("command_failed")),
            "runtime": failed_runtime,
            "endpoint_identity": first.get("endpoint_identity").cloned().unwrap_or(Value::Null),
            "delivery_state": delivery_state,
            "retryable": first.get("retryable").and_then(Value::as_bool).unwrap_or(false),
            "fallback_allowed": false,
            "message": first.get("message").cloned().unwrap_or_else(|| json!("terminal endpoint list failed")),
            "endpoints": endpoints,
        });
        return project_tool_response("ls", failed_target, failed, format);
    }

    if sanitized.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(obj) = sanitized.as_object_mut()
    {
        let count = obj
            .get("terminals")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        obj.insert("count".to_owned(), json!(count));
        obj.insert("all".to_owned(), json!(show_all));
        obj.insert("metadata_only".to_owned(), json!(true));

        let single_endpoint = obj
            .get("endpoints")
            .and_then(Value::as_array)
            .filter(|eps| eps.len() == 1 && eps[0].get("ok").and_then(Value::as_bool) == Some(true))
            .map(|eps| eps[0].clone());
        if let Some(ep) = single_endpoint {
            if let Some(id) = ep.get("endpoint_identity") {
                obj.entry("endpoint_identity".to_owned())
                    .or_insert_with(|| id.clone());
            }
            if let Some(ep_gen) = ep.get("endpoint_generation") {
                obj.entry("endpoint_generation".to_owned())
                    .or_insert_with(|| ep_gen.clone());
            }
            for key in [
                "core_name",
                "core_version",
                "protocol_generation",
                "hidden_finished",
                "capabilities",
            ] {
                if let Some(val) = ep.get(key) {
                    obj.entry(key.to_owned()).or_insert_with(|| val.clone());
                }
            }
        }
    }

    let resolved_target_label = target_display.or_else(|| {
        sanitized
            .get("endpoints")
            .and_then(Value::as_array)
            .filter(|eps| eps.len() == 1)
            .and_then(|eps| eps[0].get("backend_instance"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    project_tool_response("ls", resolved_target_label.as_deref(), sanitized, format)
}

/// `hm get <target> [--endpoint <alias>] [--expected-generation <gen>]` / `hm terminal get ...`
///
/// Reuses `terminal_router::terminal_readonly_get_for_cli` across Core, TUI,
/// registered tmux, and registered Rex endpoints with fail-closed mixed-endpoint
/// discrimination and generation/stale-ref checks.
fn handle_get(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut raw_target: Option<String> = None;
    let mut endpoint_flag: Option<String> = None;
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
        if !after_double_dash && arg == "--endpoint" {
            if endpoint_flag.is_some() {
                return usage_error_response(
                    "get",
                    on_device,
                    "duplicate '--endpoint' flag",
                    "Pass '--endpoint' at most once.",
                    format,
                );
            }
            let Some(val) = rest.get(index + 1) else {
                return usage_error_response(
                    "get",
                    on_device,
                    "'--endpoint' requires an endpoint alias",
                    "Usage: hm get <target> [--endpoint <alias>] [--expected-generation <gen>]",
                    format,
                );
            };
            match parse_endpoint_flag("get", val, format) {
                Ok(parsed) => endpoint_flag = Some(parsed),
                Err(resp) => return resp,
            }
            index += 2;
            continue;
        }
        if !after_double_dash && let Some(val) = arg.strip_prefix("--endpoint=") {
            if endpoint_flag.is_some() {
                return usage_error_response(
                    "get",
                    on_device,
                    "duplicate '--endpoint' flag",
                    "Pass '--endpoint' at most once.",
                    format,
                );
            }
            match parse_endpoint_flag("get", val, format) {
                Ok(parsed) => endpoint_flag = Some(parsed),
                Err(resp) => return resp,
            }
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
                    "Usage: hm get <target> [--endpoint <alias>] [--expected-generation <generation>]",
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
                "Usage: hm get <target> [--endpoint <alias>] [--expected-generation <generation>]",
                format,
            );
        }
        if raw_target.is_some() {
            return usage_error_response(
                "get",
                on_device,
                "too many positional arguments for 'hm get'",
                "Usage: hm get <target> [--endpoint <alias>] [--expected-generation <generation>]",
                format,
            );
        }
        raw_target = Some(arg.to_owned());
        index += 1;
    }

    let Some(raw_target) = raw_target else {
        if let Some(dev) = on_device {
            let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
            return cross_device_unsupported_response(
                "get",
                &resolved,
                None,
                "none",
                endpoint_flag.as_deref(),
                &resolved.normalized_device,
                format,
            );
        }
        return usage_error_response(
            "get",
            None,
            "'hm get' requires a terminal target",
            "Usage: hm get <target> (e.g. 'hm get t7', 'hm get tui:w1:p1', 'hm get tmux:%0', 'hm get rex:session:<uuid>/block:<uuid>')",
            format,
        );
    };

    let target = match parse_single_target_for_verb(
        "get",
        &raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    if let Err(resp) = ensure_local_config_loaded("get", Some(target.raw()), ctx, format) {
        return resp;
    }

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    if let Some(ep) = endpoint_flag {
        params.insert("backend_instance".to_owned(), json!(ep));
    }
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = terminal_router::terminal_readonly_get_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &Value::Object(params),
        deadline,
        ctx.tmux_bin_override.as_deref(),
    );
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("get", Some(target.raw()), sanitized, format)
}

/// `hm read <target> [--endpoint <alias>] [--history] [--lines <n>] [--max-bytes <n>] [--expected-generation <gen>]`
/// / `hm terminal read ...`
///
/// Reuses `terminal_router::terminal_readonly_read_for_cli` across Core, TUI,
/// registered tmux, and registered Rex endpoints.
fn handle_read(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut raw_target: Option<String> = None;
    let mut endpoint_flag: Option<String> = None;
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
                "--endpoint" => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "read",
                            on_device,
                            "'--endpoint' requires an endpoint alias",
                            "Usage: hm read <target> [--endpoint <alias>] [--history]",
                            format,
                        );
                    };
                    match parse_endpoint_flag("read", val, format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--endpoint=") => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "read",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    match parse_endpoint_flag("read", &value["--endpoint=".len()..], format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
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
                        "Usage: hm read <target> [--endpoint <alias>] [--history] [--lines <n>] [--max-bytes <n>] [--expected-generation <gen>]",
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
                "Usage: hm read <target> [--endpoint <alias>] [--history]",
                format,
            );
        }
        raw_target = Some(arg.to_owned());
        index += 1;
    }

    let Some(raw_target) = raw_target else {
        if let Some(dev) = on_device {
            let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
            return cross_device_unsupported_response(
                "read",
                &resolved,
                None,
                "none",
                endpoint_flag.as_deref(),
                &resolved.normalized_device,
                format,
            );
        }
        return usage_error_response(
            "read",
            None,
            "'hm read' requires a terminal target",
            "Usage: hm read <target> [--history] (e.g. 'hm read t7', 'hm read tui:w1:p1', 'hm read tmux:%0')",
            format,
        );
    };

    let target = match parse_single_target_for_verb(
        "read",
        &raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    if let Err(resp) = ensure_local_config_loaded("read", Some(target.raw()), ctx, format) {
        return resp;
    }

    let source = if history {
        ReadSource::History
    } else {
        ReadSource::Visible
    };
    let lines = lines.unwrap_or(HC_TERMINAL_READ_DEFAULT_LINES as usize);
    let max_bytes = max_bytes.unwrap_or(HC_TERMINAL_READ_DEFAULT_MAX_BYTES);

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    if let Some(ep) = endpoint_flag {
        params.insert("backend_instance".to_owned(), json!(ep));
    }
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }
    params.insert("source".to_owned(), json!(source.as_str()));
    params.insert("lines".to_owned(), json!(lines));
    params.insert("max_bytes".to_owned(), json!(max_bytes));

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let mut raw = terminal_router::terminal_readonly_read_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &Value::Object(params),
        deadline,
        ctx.tmux_bin_override.as_deref(),
    );

    // Align Rex read fields with Core/TUI/tmux so `hm read` consumers always
    // see `text`, `requested_source`, `lines_returned`, and string `endpoint_generation`.
    if raw.get("ok").and_then(Value::as_bool) == Some(true)
        && raw.get("runtime").and_then(Value::as_str) == Some("rex")
        && let Some(obj) = raw.as_object_mut()
    {
        if !obj.contains_key("text")
            && let Some(content) = obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            let lines_returned = if content.is_empty() {
                0
            } else {
                content.lines().count()
            };
            obj.insert("text".to_owned(), json!(content));
            obj.entry("lines_returned".to_owned())
                .or_insert_with(|| json!(lines_returned));
        }
        obj.entry("requested_source".to_owned())
            .or_insert_with(|| json!(source.as_str()));
        if let Some(gen_str) = obj
            .get("endpoint_generation_string")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && obj.get("endpoint_generation").is_some_and(Value::is_object)
            && let Some(detail) = obj.insert("endpoint_generation".to_owned(), json!(gen_str))
        {
            obj.insert("endpoint_generation_detail".to_owned(), detail);
        }
    }

    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("read", Some(target.raw()), sanitized, format)
}

/// `hm search [selector] <query> [--endpoint <alias>] [--history] [--case-sensitive] [--lines <n>] [--max-bytes <n>] [--max-matches <n>] [--max-panes <n>] [--expected-generation <gen>]`
/// / `hm terminal search ...`
///
/// Enforces B1 G6 / H1-design §2: bare `hm search <query>` searches ONLY
/// registered tmux/Rex endpoints (never Core or TUI); explicit `core`, `tui`,
/// registered alias, or single-target selectors route through
/// `terminal_router::terminal_readonly_search_for_cli`.
fn handle_search(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut positionals: Vec<String> = Vec::new();
    let mut endpoint_flag: Option<String> = None;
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
                "--endpoint" => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "search",
                            on_device,
                            "'--endpoint' requires an endpoint alias",
                            "Usage: hm search [selector] <query> [--endpoint <alias>]",
                            format,
                        );
                    };
                    match parse_endpoint_flag("search", val, format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--endpoint=") => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "search",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    match parse_endpoint_flag("search", &value["--endpoint=".len()..], format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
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
                            "Usage: hm search [selector] <query> [--history] [--lines <n>]",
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
                            "Usage: hm search [selector] <query> [--max-bytes <n>]",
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
                            "Usage: hm search [selector] <query> [--max-matches <n>]",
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
                            "Usage: hm search [selector] <query> [--max-panes <n>]",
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
                        "Usage: hm search [selector] <query> [--endpoint <alias>] [--history] [--case-sensitive]",
                        format,
                    );
                }
                _ => {}
            }
        }
        positionals.push(arg.to_owned());
        index += 1;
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

    let (selector_raw, query) = match positionals.as_slice() {
        [] => {
            if let Some(dev) = on_device {
                let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                return cross_device_unsupported_response(
                    "search",
                    &resolved,
                    None,
                    "none",
                    endpoint_flag.as_deref(),
                    &resolved.normalized_device,
                    format,
                );
            }
            return usage_error_response(
                "search",
                None,
                "'hm search' requires a query (and an explicit selector for Core/TUI)",
                "Usage: hm search [core|tui|<alias>|<target>] <query>",
                format,
            );
        }
        [bare_query] => (None, bare_query.as_str()),
        [selector, query] => (Some(selector.as_str()), query.as_str()),
        _ => {
            return usage_error_response(
                "search",
                on_device,
                "too many positional arguments for 'hm search'",
                "Usage: hm search [selector] <query>",
                format,
            );
        }
    };

    if query.is_empty() || query.len() > HM_SEARCH_MAX_QUERY_BYTES || query.contains('\0') {
        return usage_error_response(
            "search",
            selector_raw,
            format!("search query must be 1..={HM_SEARCH_MAX_QUERY_BYTES} bytes without NUL bytes"),
            "Pass a non-empty literal search query.",
            format,
        );
    }

    let mut params = Map::new();
    params.insert("query".to_owned(), json!(query));
    params.insert("case_sensitive".to_owned(), json!(case_sensitive));
    params.insert("source".to_owned(), json!(source.as_str()));
    params.insert("lines".to_owned(), json!(lines));
    params.insert("max_bytes".to_owned(), json!(max_bytes));
    params.insert("max_matches".to_owned(), json!(max_matches));
    params.insert("max_panes".to_owned(), json!(max_panes));

    let target_display: Option<String>;
    match selector_raw {
        None => {
            if let Some(dev) = on_device {
                let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                let (local_t, ns, canonical) = match endpoint_flag.as_deref() {
                    Some(ep) => (
                        Some(ep),
                        "endpoint",
                        format!("{}/{ep}", resolved.normalized_device),
                    ),
                    None => (
                        None,
                        "registered_default",
                        resolved.normalized_device.clone(),
                    ),
                };
                return cross_device_unsupported_response(
                    "search",
                    &resolved,
                    local_t,
                    ns,
                    endpoint_flag.as_deref(),
                    &canonical,
                    format,
                );
            }
            if expected_generation.is_some() {
                return usage_error_response(
                    "search",
                    endpoint_flag.as_deref(),
                    "'--expected-generation' requires a single terminal target, not an endpoint-wide or bare search",
                    "Pass a single target like 'hm search core:t7 <query> --expected-generation <gen>'.",
                    format,
                );
            }
            if let Some(ep) = endpoint_flag.as_deref() {
                params.insert("backend_instance".to_owned(), json!(ep));
                target_display = Some(ep.to_owned());
            } else {
                // B1 G6: bare search has no backend_instance -> searches ONLY
                // registered tmux/Rex endpoints (never Core or TUI).
                target_display = None;
            }
        }
        Some(raw_sel) => {
            // Endpoint-wide selector vs single-terminal target vs cross-device selector.
            let is_builtin_or_registered_endpoint = raw_sel == CORE_BUILTIN_ALIAS
                || raw_sel == TUI_BUILTIN_ALIAS
                || is_registered_endpoint_alias(ctx, raw_sel);

            if is_builtin_or_registered_endpoint {
                if let Some(ep) = endpoint_flag.as_deref()
                    && ep != raw_sel
                {
                    return invalid_target_response(
                        "search",
                        Some(raw_sel),
                        format!(
                            "conflicting endpoint selectors: '--endpoint {}' conflicts with selector '{}'",
                            sanitize_for_message(ep),
                            sanitize_for_message(raw_sel)
                        ),
                        "Specify only one endpoint selector.",
                        format,
                    );
                }
                if let Some(dev) = on_device {
                    let resolved =
                        ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                    let canonical = format!("{}/{raw_sel}", resolved.normalized_device);
                    return cross_device_unsupported_response(
                        "search",
                        &resolved,
                        Some(raw_sel),
                        "endpoint",
                        Some(raw_sel),
                        &canonical,
                        format,
                    );
                }
                if expected_generation.is_some() {
                    return usage_error_response(
                        "search",
                        Some(raw_sel),
                        format!(
                            "'--expected-generation' is only supported for single-terminal search targets, not endpoint-wide '{raw_sel}'"
                        ),
                        "Pass a specific target like 'hm search core:t7 <query> --expected-generation <gen>'.",
                        format,
                    );
                }
                params.insert("backend_instance".to_owned(), json!(raw_sel));
                target_display = Some(raw_sel.to_owned());
            } else {
                // Handle `<device>/` (empty local part) or `<device>/<selector>` or local target.
                let (inline_dev, local_part) = split_inline_device(raw_sel);
                if let Some(dev) = inline_dev
                    && local_part.is_empty()
                {
                    if on_device.is_some() {
                        return invalid_target_response(
                            "search",
                            Some(raw_sel),
                            format!(
                                "conflicting target routing: cannot combine '--on' with explicit device selector '{}'",
                                sanitize_for_message(raw_sel)
                            ),
                            "Specify either '--on <device> [selector]' or '<device>/<selector>', not both.",
                            format,
                        );
                    }
                    if let Err(reason) = validate_device_selector(dev) {
                        return invalid_target_response(
                            "search",
                            Some(raw_sel),
                            format!(
                                "invalid selector '{}': invalid device prefix '{}': {reason}",
                                sanitize_for_message(raw_sel),
                                sanitize_for_message(dev)
                            ),
                            "Use '<device>/<selector>' or '--on <device> [selector]'.",
                            format,
                        );
                    }
                    let resolved =
                        ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::InlinePrefix);
                    let canonical = format!("{}/", resolved.normalized_device);
                    return cross_device_unsupported_response(
                        "search",
                        &resolved,
                        None,
                        "registered_default",
                        endpoint_flag.as_deref(),
                        &canonical,
                        format,
                    );
                }

                let target = match parse_single_target_for_verb(
                    "search",
                    raw_sel,
                    on_device,
                    endpoint_flag.as_deref(),
                    ctx,
                    format,
                ) {
                    Ok(target) => target,
                    Err(resp) => return resp,
                };
                target.insert_into_params(&mut params);
                if let Some(ep) = endpoint_flag.as_deref() {
                    params.insert("backend_instance".to_owned(), json!(ep));
                }
                if let Some(expected) = expected_generation {
                    params.insert("expected_generation".to_owned(), json!(expected));
                }
                target_display = Some(target.raw().to_owned());
            }
        }
    }

    if let Err(resp) = ensure_local_config_loaded("search", target_display.as_deref(), ctx, format)
    {
        return resp;
    }

    let raw = terminal_router::terminal_readonly_search_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &Value::Object(params),
        deadline,
        ctx.tmux_bin_override.as_deref(),
    );
    let raw = promote_search_capability_refusal(raw);
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("search", target_display.as_deref(), sanitized, format)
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
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return cross_device_unsupported_response(
            "schema",
            &resolved,
            None,
            "none",
            None,
            &resolved.normalized_device,
            format,
        );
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
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return cross_device_unsupported_response(
            "status",
            &resolved,
            None,
            "none",
            None,
            &resolved.normalized_device,
            format,
        );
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

// ---------------------------------------------------------------------------
// H1-3: Local Core write verbs (`run`, `send`, `keys`) and `exec` (no protected roots)
// ---------------------------------------------------------------------------

const HM_EXEC_MAX_TIMEOUT_MS: u64 = 60_000;

fn parse_u64_flag(
    command: &str,
    flag: &str,
    raw_value: &str,
    min: u64,
    max: u64,
    format: OutputFormat,
) -> Result<u64, HmResponse> {
    match raw_value.parse::<u64>() {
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

fn check_readonly_for_hm(
    command: &str,
    target: Option<&str>,
    action: &str,
    runtime: &str,
    format: OutputFormat,
) -> Result<(), HmResponse> {
    if let Err(refusal) = mutation::check_global(action) {
        let message = refusal
            .get("hint")
            .and_then(Value::as_str)
            .unwrap_or("HERDR_MCP_READONLY=1 — all mutating operations are disabled");
        let raw = json!({
            "ok": false,
            "code": "readonly_mode",
            "runtime": runtime,
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": message,
        });
        return Err(project_tool_response(command, target, raw, format));
    }
    Ok(())
}

fn local_write_unsupported_response(
    command: &str,
    target: Option<&str>,
    namespace: &str,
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
            "'hm {command}' currently supports local Core terminals only; backend/namespace '{}' is unsupported (no fallback attempted)",
            sanitize_for_message(namespace)
        ),
        "next_step": "Target a local Core terminal (e.g. 'core:t7', 't7', or a 'core_ref_v1|...' reference from 'hm ls core').",
    });
    project_tool_response(command, target, raw, format)
}

fn state_store_unavailable_response(
    command: &str,
    target: Option<&str>,
    runtime: &str,
    error: &str,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "state_store_unavailable",
        "runtime": runtime,
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!("cannot open local runtime state store: {error}"),
        "next_step": "Run 'herdr-mcp doctor' to inspect state directory permissions and active runtime health.",
    });
    project_tool_response(command, target, raw, format)
}

fn is_core_local_target(target: &LocalSingleTarget) -> bool {
    match target {
        LocalSingleTarget::Target { canonical, .. } => canonical.starts_with("core:"),
        LocalSingleTarget::Ref { raw } => raw.starts_with(CORE_REF_PREFIX),
    }
}

fn local_target_namespace(target: &LocalSingleTarget) -> &'static str {
    match target {
        LocalSingleTarget::Target { canonical, .. } => classify_target_namespace(canonical),
        LocalSingleTarget::Ref { raw } => classify_target_namespace(raw),
    }
}

/// `hm run [--cwd <path>] [--endpoint <alias>] [--name <name>] [--label k=v]... [--expected-generation <gen>] -- <cmd...>`
/// / `hm terminal run ...`
///
/// Reuses `mutation::check_global`, `core_terminal::open_default_state_store`,
/// and `core_terminal::handle_run` (including pre-launch `CoreSpawnGapRecord`,
/// durable `CoreCreationReceipt`, peer UID/PID + gen-1 `hello` capability
/// admission, and fail-closed `unknown` delivery on lost response).
fn handle_run(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut cwd_flag: Option<String> = None;
    let mut endpoint_flag: Option<String> = None;
    let mut name_flag: Option<String> = None;
    let mut labels: Vec<(String, String)> = Vec::new();
    let mut expected_generation: Option<String> = None;
    let mut pre_dash_positionals: Vec<String> = Vec::new();
    let mut argv: Vec<String> = Vec::new();
    let mut saw_double_dash = false;
    let mut index = 0usize;

    while index < rest.len() {
        let arg = rest[index].as_str();
        if !saw_double_dash && arg == "--" {
            saw_double_dash = true;
            argv.extend(rest[index + 1..].iter().cloned());
            break;
        }
        match arg {
            "--cwd" => {
                if cwd_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--cwd' flag",
                        "Pass '--cwd' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "run",
                        on_device,
                        "'--cwd' requires an absolute directory path",
                        "Usage: hm run [--cwd <path>] -- <cmd...>",
                        format,
                    );
                };
                cwd_flag = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--cwd=") => {
                if cwd_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--cwd' flag",
                        "Pass '--cwd' at most once.",
                        format,
                    );
                }
                cwd_flag = Some(value["--cwd=".len()..].to_owned());
                index += 1;
            }
            "--endpoint" => {
                if endpoint_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--endpoint' flag",
                        "Pass '--endpoint' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "run",
                        on_device,
                        "'--endpoint' requires an endpoint alias",
                        "Usage: hm run [--endpoint core] [--cwd <path>] -- <cmd...>",
                        format,
                    );
                };
                match parse_endpoint_flag("run", val, format) {
                    Ok(parsed) => endpoint_flag = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 2;
            }
            value if value.starts_with("--endpoint=") => {
                if endpoint_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--endpoint' flag",
                        "Pass '--endpoint' at most once.",
                        format,
                    );
                }
                match parse_endpoint_flag("run", &value["--endpoint=".len()..], format) {
                    Ok(parsed) => endpoint_flag = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 1;
            }
            "--name" => {
                if name_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--name' flag",
                        "Pass '--name' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "run",
                        on_device,
                        "'--name' requires a terminal name",
                        "Usage: hm run [--cwd <path>] [--name <name>] -- <cmd...>",
                        format,
                    );
                };
                name_flag = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--name=") => {
                if name_flag.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--name' flag",
                        "Pass '--name' at most once.",
                        format,
                    );
                }
                name_flag = Some(value["--name=".len()..].to_owned());
                index += 1;
            }
            "--label" => {
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "run",
                        on_device,
                        "'--label' requires a 'key=value' entry",
                        "Usage: hm run [--label k=v] -- <cmd...>",
                        format,
                    );
                };
                let Some((k, v)) = val.split_once('=') else {
                    return usage_error_response(
                        "run",
                        on_device,
                        format!(
                            "invalid '--label' entry '{}': expected 'key=value'",
                            sanitize_for_message(val)
                        ),
                        "Pass '--label key=value' (labels are metadata only and never grant ownership).",
                        format,
                    );
                };
                labels.push((k.to_owned(), v.to_owned()));
                index += 2;
            }
            value if value.starts_with("--label=") => {
                let entry = &value["--label=".len()..];
                let Some((k, v)) = entry.split_once('=') else {
                    return usage_error_response(
                        "run",
                        on_device,
                        format!(
                            "invalid '--label' entry '{}': expected 'key=value'",
                            sanitize_for_message(entry)
                        ),
                        "Pass '--label key=value' (labels are metadata only and never grant ownership).",
                        format,
                    );
                };
                labels.push((k.to_owned(), v.to_owned()));
                index += 1;
            }
            "--expected-generation" => {
                if expected_generation.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--expected-generation' flag",
                        "Pass '--expected-generation' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "run",
                        on_device,
                        "'--expected-generation' requires a value",
                        "Usage: hm run [--cwd <path>] [--expected-generation <gen>] -- <cmd...>",
                        format,
                    );
                };
                match parse_expected_generation_flag("run", val, format) {
                    Ok(parsed) => expected_generation = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 2;
            }
            value if value.starts_with("--expected-generation=") => {
                if expected_generation.is_some() {
                    return usage_error_response(
                        "run",
                        on_device,
                        "duplicate '--expected-generation' flag",
                        "Pass '--expected-generation' at most once.",
                        format,
                    );
                }
                match parse_expected_generation_flag(
                    "run",
                    &value["--expected-generation=".len()..],
                    format,
                ) {
                    Ok(parsed) => expected_generation = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 1;
            }
            "--wait" => {
                return usage_error_response(
                    "run",
                    on_device,
                    "'--wait' is unsupported on 'hm run'; start asynchronously and observe with 'hm read'",
                    "Remove '--wait' and inspect output via 'hm read <target>'.",
                    format,
                );
            }
            "--keep" => {
                return usage_error_response(
                    "run",
                    on_device,
                    "'--keep' is unsupported on 'hm run'; runtime-created terminals disable keep recovery",
                    "Remove '--keep' from 'hm run'.",
                    format,
                );
            }
            "--env" | "-e" => {
                return usage_error_response(
                    "run",
                    on_device,
                    "'--env' is unsupported on local Core 'hm run'",
                    "Core 'terminal.run' accepts explicit argv and canonical cwd only.",
                    format,
                );
            }
            value if value.starts_with("--env=") => {
                return usage_error_response(
                    "run",
                    on_device,
                    "'--env' is unsupported on local Core 'hm run'",
                    "Core 'terminal.run' accepts explicit argv and canonical cwd only.",
                    format,
                );
            }
            other if other.starts_with('-') => {
                return usage_error_response(
                    "run",
                    on_device,
                    format!(
                        "unknown option '{}' for 'hm run'",
                        sanitize_for_message(other)
                    ),
                    "Usage: hm run [--cwd <path>] [--name <name>] [--label k=v] -- <cmd...>",
                    format,
                );
            }
            _ => {
                pre_dash_positionals.push(arg.to_owned());
                index += 1;
            }
        }
    }

    if saw_double_dash {
        if let Some(first_pre) = pre_dash_positionals.first() {
            if pre_dash_positionals.len() > 1 {
                return usage_error_response(
                    "run",
                    on_device,
                    "unexpected positional arguments before '--' in 'hm run'",
                    "Usage: hm run [--cwd <path>] -- <cmd...>",
                    format,
                );
            }
            // Allow `hm run <device>/<target> -- <cmd...>` to surface the
            // structured cross-device `unsupported` (or `invalid_target`) error.
            let parsed = match ParsedTarget::parse(first_pre, on_device) {
                Ok(parsed) => parsed,
                Err(err) => {
                    return invalid_target_response(
                        "run",
                        Some(&err.raw),
                        err.message,
                        err.next_step,
                        format,
                    );
                }
            };
            let ns = classify_target_namespace(&parsed.local);
            if let Some(resolved_dev) = parsed.resolved_device() {
                return cross_device_unsupported_response(
                    "run",
                    &resolved_dev,
                    Some(&parsed.local),
                    ns,
                    endpoint_flag.as_deref(),
                    &parsed.canonical,
                    format,
                );
            }
            return usage_error_response(
                "run",
                Some(first_pre),
                format!(
                    "unexpected target '{}' before '--' in local 'hm run'",
                    sanitize_for_message(first_pre)
                ),
                "Local 'hm run' creates a new Core terminal; omit the target or use '--endpoint core -- <cmd...>'.",
                format,
            );
        }
    } else {
        argv = pre_dash_positionals;
    }

    if let Some(dev) = on_device {
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return cross_device_unsupported_response(
            "run",
            &resolved,
            None,
            "core",
            endpoint_flag.as_deref(),
            &resolved.normalized_device,
            format,
        );
    }

    if let Some(ep) = endpoint_flag.as_deref()
        && ep != CORE_BUILTIN_ALIAS
    {
        return local_write_unsupported_response("run", Some(ep), ep, format);
    }

    if argv.is_empty() {
        return usage_error_response(
            "run",
            Some(CORE_BUILTIN_ALIAS),
            "'hm run' requires a command after '--'",
            "Usage: hm run [--cwd <path>] -- <cmd...>",
            format,
        );
    }

    if let Err(resp) = check_readonly_for_hm(
        "run",
        Some(CORE_BUILTIN_ALIAS),
        TERMINAL_RUN_METHOD,
        "core",
        format,
    ) {
        return resp;
    }

    if let Err(resp) = core_socket_from_context("run", Some(CORE_BUILTIN_ALIAS), ctx, format) {
        return resp;
    }

    let cwd = match cwd_flag {
        Some(raw) => raw,
        None => match std::env::current_dir() {
            Ok(dir) => dir.to_string_lossy().into_owned(),
            Err(error) => {
                return usage_error_response(
                    "run",
                    Some(CORE_BUILTIN_ALIAS),
                    format!("cannot determine current working directory: {error}"),
                    "Pass an explicit absolute directory via '--cwd <path>'.",
                    format,
                );
            }
        },
    };

    let mut store = match ctx.open_state_store() {
        Ok(store) => store,
        Err(error) => {
            return state_store_unavailable_response(
                "run",
                Some(CORE_BUILTIN_ALIAS),
                "core",
                &error,
                format,
            );
        }
    };

    let mut params = Map::new();
    params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
    params.insert("argv".to_owned(), json!(argv));
    params.insert("cwd".to_owned(), json!(cwd));
    params.insert("wait".to_owned(), json!(false));
    params.insert("keep".to_owned(), json!(false));
    if let Some(name) = name_flag {
        params.insert("name".to_owned(), json!(name));
    }
    if !labels.is_empty() {
        let mut label_map = Map::new();
        for (k, v) in labels {
            label_map.insert(k, Value::String(v));
        }
        params.insert("labels".to_owned(), Value::Object(label_map));
    }
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = core_terminal::handle_run(&ctx.core_config, &mut store, &params, deadline);
    let sanitized = sanitize_context_sockets(raw, ctx);
    let fallback_target = if sanitized.get("target").is_some() {
        None
    } else {
        Some(CORE_BUILTIN_ALIAS)
    };
    project_tool_response("run", fallback_target, sanitized, format)
}

/// `hm send <target> <text> [--if idle|working] [--endpoint <alias>] [--expected-generation <gen>]`
/// / `hm terminal send ...`
///
/// Reuses `mutation::check_global`, `core_terminal::open_default_state_store`,
/// and `core_terminal::handle_send` (strict generation + creation-receipt
/// verification, OSC 7501 check, `send_core_terminal_rpc` with `force=false`,
/// `wait=false`, and fail-closed `unknown` delivery on lost response).
fn handle_send(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut positionals: Vec<String> = Vec::new();
    let mut if_state: Option<String> = None;
    let mut endpoint_flag: Option<String> = None;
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
                "--if" => {
                    if if_state.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--if' flag",
                            "Pass '--if idle' or '--if working' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "send",
                            on_device,
                            "'--if' requires 'idle' or 'working'",
                            "Usage: hm send <target> <text> [--if idle|working]",
                            format,
                        );
                    };
                    if !matches!(val.as_str(), "idle" | "working") {
                        return usage_error_response(
                            "send",
                            on_device,
                            format!(
                                "invalid '--if' value '{}': expected 'idle' or 'working'",
                                sanitize_for_message(val)
                            ),
                            "Pass '--if idle' or '--if working'.",
                            format,
                        );
                    }
                    if_state = Some(val.clone());
                    index += 2;
                    continue;
                }
                value if value.starts_with("--if=") => {
                    if if_state.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--if' flag",
                            "Pass '--if idle' or '--if working' at most once.",
                            format,
                        );
                    }
                    let val = &value["--if=".len()..];
                    if !matches!(val, "idle" | "working") {
                        return usage_error_response(
                            "send",
                            on_device,
                            format!(
                                "invalid '--if' value '{}': expected 'idle' or 'working'",
                                sanitize_for_message(val)
                            ),
                            "Pass '--if idle' or '--if working'.",
                            format,
                        );
                    }
                    if_state = Some(val.to_owned());
                    index += 1;
                    continue;
                }
                "--endpoint" => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "send",
                            on_device,
                            "'--endpoint' requires an endpoint alias",
                            "Usage: hm send <target> <text> [--if idle|working] [--endpoint core]",
                            format,
                        );
                    };
                    match parse_endpoint_flag("send", val, format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--endpoint=") => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    match parse_endpoint_flag("send", &value["--endpoint=".len()..], format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--expected-generation" => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "send",
                            on_device,
                            "'--expected-generation' requires a value",
                            "Usage: hm send <target> <text> [--if idle|working] [--expected-generation <gen>]",
                            format,
                        );
                    };
                    match parse_expected_generation_flag("send", val, format) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--expected-generation=") => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "send",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    match parse_expected_generation_flag(
                        "send",
                        &value["--expected-generation=".len()..],
                        format,
                    ) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--force" => {
                    return usage_error_response(
                        "send",
                        on_device,
                        "'--force' is prohibited on 'hm send' (human boundary)",
                        "Remove '--force' and send only when the terminal is ready.",
                        format,
                    );
                }
                "--wait" => {
                    return usage_error_response(
                        "send",
                        on_device,
                        "'--wait' is unsupported on 'hm send'; send asynchronously and observe with 'hm read'",
                        "Remove '--wait' and inspect output via 'hm read <target>'.",
                        format,
                    );
                }
                other if other.starts_with('-') => {
                    return usage_error_response(
                        "send",
                        on_device,
                        format!(
                            "unknown option '{}' for 'hm send'",
                            sanitize_for_message(other)
                        ),
                        "Usage: hm send <target> <text> [--if idle|working]",
                        format,
                    );
                }
                _ => {}
            }
        }
        positionals.push(arg.to_owned());
        index += 1;
    }

    let (raw_target, text) = match positionals.as_slice() {
        [] => {
            if let Some(dev) = on_device {
                let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
                return cross_device_unsupported_response(
                    "send",
                    &resolved,
                    None,
                    "none",
                    endpoint_flag.as_deref(),
                    &resolved.normalized_device,
                    format,
                );
            }
            return usage_error_response(
                "send",
                None,
                "'hm send' requires a terminal target and text",
                "Usage: hm send <target> <text> [--if idle|working]",
                format,
            );
        }
        [only_target] => {
            // Still validate target / cross-device routing so invalid or `--on`
            // targets report their exact contract error before missing-text.
            let target = match parse_single_target_for_verb(
                "send",
                only_target,
                on_device,
                endpoint_flag.as_deref(),
                ctx,
                format,
            ) {
                Ok(target) => target,
                Err(resp) => return resp,
            };
            if !is_core_local_target(&target) {
                return local_write_unsupported_response(
                    "send",
                    Some(target.raw()),
                    local_target_namespace(&target),
                    format,
                );
            }
            return usage_error_response(
                "send",
                Some(target.raw()),
                "'hm send' requires text to send",
                "Usage: hm send <target> <text> [--if idle|working]",
                format,
            );
        }
        [target, text] => (target.as_str(), text.as_str()),
        _ => {
            return usage_error_response(
                "send",
                on_device,
                "too many positional arguments for 'hm send'",
                "Usage: hm send <target> <text> [--if idle|working]",
                format,
            );
        }
    };

    let target = match parse_single_target_for_verb(
        "send",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    if !is_core_local_target(&target) {
        return local_write_unsupported_response(
            "send",
            Some(target.raw()),
            local_target_namespace(&target),
            format,
        );
    }

    if let Err(resp) = check_readonly_for_hm(
        "send",
        Some(target.raw()),
        TERMINAL_SEND_METHOD,
        "core",
        format,
    ) {
        return resp;
    }

    if let Err(resp) = core_socket_from_context("send", Some(target.raw()), ctx, format) {
        return resp;
    }

    let store = match ctx.open_state_store() {
        Ok(store) => store,
        Err(error) => {
            return state_store_unavailable_response(
                "send",
                Some(target.raw()),
                "core",
                &error,
                format,
            );
        }
    };

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
    params.insert("text".to_owned(), json!(text));
    params.insert(
        "if".to_owned(),
        json!(if_state.as_deref().unwrap_or("idle")),
    );
    params.insert("force".to_owned(), json!(false));
    params.insert("wait".to_owned(), json!(false));
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = core_terminal::handle_send(&ctx.core_config, &store, &params, deadline);
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("send", Some(target.raw()), sanitized, format)
}

/// `hm keys <target> <keys...> [--allow-submit] [--allow-interrupt] [--endpoint <alias>] [--expected-generation <gen>]`
/// / `hm terminal keys ...`
///
/// Reuses `mutation::check_global`, `core_terminal::open_default_state_store`,
/// and `core_terminal::handle_keys` (explicit submit/interrupt gates, strict
/// generation + creation-receipt verification, and fail-closed `unknown`
/// delivery on lost response).
fn handle_keys(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut positionals: Vec<String> = Vec::new();
    let mut allow_submit = false;
    let mut allow_interrupt = false;
    let mut endpoint_flag: Option<String> = None;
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
                "--allow-submit" => {
                    if allow_submit {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--allow-submit' flag",
                            "Pass '--allow-submit' at most once.",
                            format,
                        );
                    }
                    allow_submit = true;
                    index += 1;
                    continue;
                }
                "--allow-interrupt" => {
                    if allow_interrupt {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--allow-interrupt' flag",
                            "Pass '--allow-interrupt' at most once.",
                            format,
                        );
                    }
                    allow_interrupt = true;
                    index += 1;
                    continue;
                }
                "--endpoint" => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "'--endpoint' requires an endpoint alias",
                            "Usage: hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
                            format,
                        );
                    };
                    match parse_endpoint_flag("keys", val, format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--endpoint=") => {
                    if endpoint_flag.is_some() {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--endpoint' flag",
                            "Pass '--endpoint' at most once.",
                            format,
                        );
                    }
                    match parse_endpoint_flag("keys", &value["--endpoint=".len()..], format) {
                        Ok(parsed) => endpoint_flag = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 1;
                    continue;
                }
                "--expected-generation" => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "'--expected-generation' requires a value",
                            "Usage: hm keys <target> <keys...> [--expected-generation <gen>]",
                            format,
                        );
                    };
                    match parse_expected_generation_flag("keys", val, format) {
                        Ok(parsed) => expected_generation = Some(parsed),
                        Err(resp) => return resp,
                    }
                    index += 2;
                    continue;
                }
                value if value.starts_with("--expected-generation=") => {
                    if expected_generation.is_some() {
                        return usage_error_response(
                            "keys",
                            on_device,
                            "duplicate '--expected-generation' flag",
                            "Pass '--expected-generation' at most once.",
                            format,
                        );
                    }
                    match parse_expected_generation_flag(
                        "keys",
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
                        "keys",
                        on_device,
                        format!(
                            "unknown option '{}' for 'hm keys'",
                            sanitize_for_message(other)
                        ),
                        "Usage: hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
                        format,
                    );
                }
                _ => {}
            }
        }
        positionals.push(arg.to_owned());
        index += 1;
    }

    let Some(raw_target) = positionals.first().map(String::as_str) else {
        if let Some(dev) = on_device {
            let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
            return cross_device_unsupported_response(
                "keys",
                &resolved,
                None,
                "none",
                endpoint_flag.as_deref(),
                &resolved.normalized_device,
                format,
            );
        }
        return usage_error_response(
            "keys",
            None,
            "'hm keys' requires a terminal target and at least one key token",
            "Usage: hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
            format,
        );
    };

    let target = match parse_single_target_for_verb(
        "keys",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(target) => target,
        Err(resp) => return resp,
    };

    if !is_core_local_target(&target) {
        return local_write_unsupported_response(
            "keys",
            Some(target.raw()),
            local_target_namespace(&target),
            format,
        );
    }

    let keys = &positionals[1..];
    if keys.is_empty() {
        return usage_error_response(
            "keys",
            Some(target.raw()),
            "'hm keys' requires at least one key token",
            "Usage: hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]",
            format,
        );
    }

    if let Err(resp) = check_readonly_for_hm(
        "keys",
        Some(target.raw()),
        TERMINAL_KEYS_METHOD,
        "core",
        format,
    ) {
        return resp;
    }

    if let Err(resp) = core_socket_from_context("keys", Some(target.raw()), ctx, format) {
        return resp;
    }

    let store = match ctx.open_state_store() {
        Ok(store) => store,
        Err(error) => {
            return state_store_unavailable_response(
                "keys",
                Some(target.raw()),
                "core",
                &error,
                format,
            );
        }
    };

    let mut params = Map::new();
    target.insert_into_params(&mut params);
    params.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
    params.insert("keys".to_owned(), json!(keys));
    params.insert("allow_submit".to_owned(), json!(allow_submit));
    params.insert("allow_interrupt".to_owned(), json!(allow_interrupt));
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = core_terminal::handle_keys(&ctx.core_config, &store, &params, deadline);
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("keys", Some(target.raw()), sanitized, format)
}

/// Resolve the layout-proven workspace id for `hm exec` when `--workspace` was
/// omitted. Never consults terminal labels or falls back to machine-wide roots.
fn resolve_exec_workspace(
    snapshot: &Value,
    explicit_workspace: Option<&str>,
    cwd_filter: Option<&str>,
    format: OutputFormat,
) -> Result<String, HmResponse> {
    if let Some(ws) = explicit_workspace {
        return Ok(ws.to_owned());
    }
    let workspace_ids: Vec<String> = snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("workspace_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    if workspace_ids.len() == 1 {
        return Ok(workspace_ids[0].clone());
    }
    if workspace_ids.is_empty() {
        let raw = json!({
            "ok": false,
            "code": "workspace_not_found",
            "runtime": "herdr-core",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": "no layout-proven local workspace found on herdr-core",
            "next_step": "Open a local Herdr App space with a live terminal in an unprotected directory, or pass '--workspace <id>'.",
        });
        return Err(project_tool_response("exec", cwd_filter, raw, format));
    }

    // If `--cwd` was specified, see whether it uniquely matches one workspace's
    // proven project roots (never consulting labels).
    if let Some(cwd) = cwd_filter {
        let topology = projects::derive_routing(snapshot);
        let cwd_canonical = std::fs::canonicalize(Path::new(cwd)).ok();
        let matching: Vec<String> = workspace_ids
            .iter()
            .filter(|ws_id| {
                projects::projects_for_workspace(&topology, ws_id)
                    .iter()
                    .any(|proj| {
                        proj.root == Path::new(cwd)
                            || cwd_canonical.as_deref() == Some(proj.root.as_path())
                            || std::fs::canonicalize(&proj.root).ok().as_deref()
                                == cwd_canonical.as_deref()
                    })
            })
            .cloned()
            .collect();
        if matching.len() == 1 {
            return Ok(matching[0].clone());
        }
    }

    Err(usage_error_response(
        "exec",
        cwd_filter,
        format!(
            "multiple local workspaces exist ({}); specify one explicitly with '--workspace <id>'",
            workspace_ids.join(", ")
        ),
        "Pass '--workspace <id>' to select one layout-proven workspace.",
        format,
    ))
}

/// `hm exec [--workspace <id>] [--cwd <path>] [--timeout-ms <ms>] [--confirm-busy] [--intent <intent>] [--idempotency-key <key>] -- <cmd...>`
///
/// Wires `hm exec` directly into the existing Core `herdr_exec` execution path:
/// - `mutation::check_global("herdr_exec")` (`HERDR_MCP_READONLY` pre-RPC refusal)
/// - `utility_exec::core_protected_root_refusal` (macOS TCC protected roots stay refused pre-RPC)
/// - `core_topology::exec_snapshot_with_store` (`HerdrCoreClient::list_terminals_and_workspace_layout`
///   + `core_terminal::list_runtime_core_ownership`)
/// - `ExecRegistry::new_with_client` + `utility_exec::run_durable_for_core`
fn handle_exec(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let mut workspace_flag: Option<String> = None;
    let mut cwd_flag: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut confirm_busy = false;
    let mut intent_flag: Option<String> = None;
    let mut idempotency_key: Option<String> = None;
    let mut argv: Vec<String> = Vec::new();
    let mut index = 0usize;

    while index < rest.len() {
        let arg = rest[index].as_str();
        if arg == "--" {
            argv.extend(rest[index + 1..].iter().cloned());
            break;
        }
        match arg {
            "--workspace" => {
                if workspace_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--workspace' flag",
                        "Pass '--workspace' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--workspace' requires a workspace id",
                        "Usage: hm exec [--workspace <id>] [--cwd <path>] -- <cmd...>",
                        format,
                    );
                };
                if val.trim().is_empty() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--workspace' must not be empty",
                        "Pass a valid Herdr App space id to '--workspace'.",
                        format,
                    );
                }
                workspace_flag = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--workspace=") => {
                if workspace_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--workspace' flag",
                        "Pass '--workspace' at most once.",
                        format,
                    );
                }
                let val = &value["--workspace=".len()..];
                if val.trim().is_empty() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--workspace' must not be empty",
                        "Pass a valid Herdr App space id to '--workspace'.",
                        format,
                    );
                }
                workspace_flag = Some(val.to_owned());
                index += 1;
            }
            "--cwd" | "--project-root" => {
                if cwd_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--cwd'/'--project-root' flag",
                        "Pass '--cwd <path>' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "exec",
                        on_device,
                        format!("'{arg}' requires a directory path"),
                        "Usage: hm exec [--workspace <id>] [--cwd <path>] -- <cmd...>",
                        format,
                    );
                };
                if val.trim().is_empty() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        format!("'{arg}' must not be empty"),
                        "Pass a directory path to '--cwd'.",
                        format,
                    );
                }
                cwd_flag = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--cwd=") || value.starts_with("--project-root=") => {
                if cwd_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--cwd'/'--project-root' flag",
                        "Pass '--cwd <path>' at most once.",
                        format,
                    );
                }
                let val = value
                    .strip_prefix("--cwd=")
                    .or_else(|| value.strip_prefix("--project-root="))
                    .unwrap_or_default();
                if val.trim().is_empty() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--cwd' must not be empty",
                        "Pass a directory path to '--cwd'.",
                        format,
                    );
                }
                cwd_flag = Some(val.to_owned());
                index += 1;
            }
            "--timeout-ms" => {
                if timeout_ms.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--timeout-ms' flag",
                        "Pass '--timeout-ms' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--timeout-ms' requires an integer value",
                        "Usage: hm exec [--timeout-ms <1..=60000>] -- <cmd...>",
                        format,
                    );
                };
                match parse_u64_flag(
                    "exec",
                    "--timeout-ms",
                    val,
                    1,
                    HM_EXEC_MAX_TIMEOUT_MS,
                    format,
                ) {
                    Ok(parsed) => timeout_ms = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 2;
            }
            value if value.starts_with("--timeout-ms=") => {
                if timeout_ms.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--timeout-ms' flag",
                        "Pass '--timeout-ms' at most once.",
                        format,
                    );
                }
                match parse_u64_flag(
                    "exec",
                    "--timeout-ms",
                    &value["--timeout-ms=".len()..],
                    1,
                    HM_EXEC_MAX_TIMEOUT_MS,
                    format,
                ) {
                    Ok(parsed) => timeout_ms = Some(parsed),
                    Err(resp) => return resp,
                }
                index += 1;
            }
            "--confirm-busy" => {
                if confirm_busy {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--confirm-busy' flag",
                        "Pass '--confirm-busy' at most once.",
                        format,
                    );
                }
                confirm_busy = true;
                index += 1;
            }
            "--intent" => {
                if intent_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--intent' flag",
                        "Pass '--intent' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--intent' requires read_only, idempotent_write, or non_idempotent_write",
                        "Usage: hm exec [--intent <intent>] [--idempotency-key <key>] -- <cmd...>",
                        format,
                    );
                };
                if !matches!(
                    val.as_str(),
                    "read_only" | "idempotent_write" | "non_idempotent_write"
                ) {
                    return usage_error_response(
                        "exec",
                        on_device,
                        format!(
                            "invalid '--intent' value '{}': expected read_only, idempotent_write, or non_idempotent_write",
                            sanitize_for_message(val)
                        ),
                        "Pass '--intent read_only|idempotent_write|non_idempotent_write'.",
                        format,
                    );
                }
                intent_flag = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--intent=") => {
                if intent_flag.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--intent' flag",
                        "Pass '--intent' at most once.",
                        format,
                    );
                }
                let val = &value["--intent=".len()..];
                if !matches!(
                    val,
                    "read_only" | "idempotent_write" | "non_idempotent_write"
                ) {
                    return usage_error_response(
                        "exec",
                        on_device,
                        format!(
                            "invalid '--intent' value '{}': expected read_only, idempotent_write, or non_idempotent_write",
                            sanitize_for_message(val)
                        ),
                        "Pass '--intent read_only|idempotent_write|non_idempotent_write'.",
                        format,
                    );
                }
                intent_flag = Some(val.to_owned());
                index += 1;
            }
            "--idempotency-key" => {
                if idempotency_key.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--idempotency-key' flag",
                        "Pass '--idempotency-key' at most once.",
                        format,
                    );
                }
                let Some(val) = rest.get(index + 1) else {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--idempotency-key' requires a non-empty key",
                        "Usage: hm exec --intent <intent> --idempotency-key <key> -- <cmd...>",
                        format,
                    );
                };
                if val.is_empty() || val.chars().count() > 256 {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--idempotency-key' must be 1..=256 characters",
                        "Pass a bounded idempotency key.",
                        format,
                    );
                }
                idempotency_key = Some(val.clone());
                index += 2;
            }
            value if value.starts_with("--idempotency-key=") => {
                if idempotency_key.is_some() {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "duplicate '--idempotency-key' flag",
                        "Pass '--idempotency-key' at most once.",
                        format,
                    );
                }
                let val = &value["--idempotency-key=".len()..];
                if val.is_empty() || val.chars().count() > 256 {
                    return usage_error_response(
                        "exec",
                        on_device,
                        "'--idempotency-key' must be 1..=256 characters",
                        "Pass a bounded idempotency key.",
                        format,
                    );
                }
                idempotency_key = Some(val.to_owned());
                index += 1;
            }
            other if other.starts_with('-') => {
                return usage_error_response(
                    "exec",
                    on_device,
                    format!(
                        "unknown option '{}' for 'hm exec'",
                        sanitize_for_message(other)
                    ),
                    "Usage: hm exec [--workspace <id>] [--cwd <path>] [--timeout-ms <ms>] [--confirm-busy] -- <cmd...>",
                    format,
                );
            }
            _ => {
                argv.push(arg.to_owned());
                index += 1;
            }
        }
    }

    if let Some(dev) = on_device {
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return cross_device_unsupported_response(
            "exec",
            &resolved,
            None,
            "exec",
            None,
            &resolved.normalized_device,
            format,
        );
    }

    if argv.is_empty() {
        return usage_error_response(
            "exec",
            workspace_flag.as_deref().or(cwd_flag.as_deref()),
            "'hm exec' requires a command after '--'",
            "Usage: hm exec [--workspace <id>] [--cwd <path>] -- <cmd...>",
            format,
        );
    }

    if argv[0].is_empty() || argv.iter().any(|part| part.contains('\0')) {
        return usage_error_response(
            "exec",
            workspace_flag.as_deref().or(cwd_flag.as_deref()),
            "command executable must be non-empty and arguments must not contain NUL bytes",
            "Usage: hm exec [--workspace <id>] [--cwd <path>] -- <cmd...>",
            format,
        );
    }

    if idempotency_key.is_some() && intent_flag.is_none() {
        return usage_error_response(
            "exec",
            workspace_flag.as_deref().or(cwd_flag.as_deref()),
            "'--idempotency-key' requires an explicit '--intent' (read_only, idempotent_write, or non_idempotent_write)",
            "Pass '--intent <intent>' alongside '--idempotency-key'.",
            format,
        );
    }
    if matches!(
        intent_flag.as_deref(),
        Some("idempotent_write" | "non_idempotent_write")
    ) && idempotency_key.is_none()
    {
        return usage_error_response(
            "exec",
            workspace_flag.as_deref().or(cwd_flag.as_deref()),
            "a write '--intent' requires '--idempotency-key' for durable replay",
            "Pass '--idempotency-key <key>' with write intents.",
            format,
        );
    }

    let target_hint = workspace_flag.as_deref().or(cwd_flag.as_deref());

    // Readonly gate runs before any Core RPC or subprocess launch.
    if let Err(resp) =
        check_readonly_for_hm("exec", target_hint, "herdr_exec", "herdr-core", format)
    {
        return resp;
    }

    // Protected-root pre-launch refusal runs before contacting Core topology.
    let rendered_cmd = argv.join(" ");
    let mut precheck_args = Map::new();
    if let Some(ws) = workspace_flag.as_deref() {
        precheck_args.insert("workspace".to_owned(), json!(ws));
    }
    if let Some(cwd) = cwd_flag.as_deref() {
        precheck_args.insert("project_root".to_owned(), json!(cwd));
    }
    precheck_args.insert("command".to_owned(), json!(rendered_cmd));
    if let Some(refusal) = utility_exec::core_protected_root_refusal(&Value::Object(precheck_args))
    {
        let sanitized = sanitize_context_sockets(refusal, ctx);
        return project_tool_response("exec", target_hint, sanitized, format);
    }

    let socket_path = match core_socket_from_context("exec", target_hint, ctx, format) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let state_dir = match ctx.resolve_state_dir() {
        Ok(dir) => dir,
        Err(error) => {
            return state_store_unavailable_response(
                "exec",
                target_hint,
                "herdr-core",
                &error,
                format,
            );
        }
    };
    let store = match ctx.open_state_store() {
        Ok(store) => store,
        Err(error) => {
            return state_store_unavailable_response(
                "exec",
                target_hint,
                "herdr-core",
                &error,
                format,
            );
        }
    };

    let client = HerdrCoreClient::new(socket_path);
    let core_snapshot = match core_topology::exec_snapshot_with_store(&client, &store) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let sanitized = sanitize_context_sockets(error, ctx);
            return project_tool_response("exec", target_hint, sanitized, format);
        }
    };

    let effective_workspace = match resolve_exec_workspace(
        &core_snapshot,
        workspace_flag.as_deref(),
        cwd_flag.as_deref(),
        format,
    ) {
        Ok(ws) => ws,
        Err(resp) => return resp,
    };

    let registry = match ExecRegistry::new_with_client(state_dir, None) {
        Ok(registry) => registry,
        Err(error) => {
            return state_store_unavailable_response(
                "exec",
                Some(&effective_workspace),
                "herdr-core",
                &error,
                format,
            );
        }
    };
    let store_arc = Arc::new(Mutex::new(store));

    let mut exec_args = Map::new();
    exec_args.insert("workspace".to_owned(), json!(effective_workspace));
    exec_args.insert(
        "steps".to_owned(),
        json!([
            {
                "program": argv[0],
                "args": &argv[1..],
            }
        ]),
    );
    if let Some(cwd) = cwd_flag {
        exec_args.insert("project_root".to_owned(), json!(cwd));
    }
    if let Some(ms) = timeout_ms {
        exec_args.insert("timeout_ms".to_owned(), json!(ms));
    }
    if confirm_busy {
        exec_args.insert("confirm_busy".to_owned(), json!(true));
    }
    if let Some(intent) = intent_flag {
        exec_args.insert("intent".to_owned(), json!(intent));
    }
    if let Some(key) = idempotency_key {
        exec_args.insert("idempotency_key".to_owned(), json!(key));
    }

    let mut raw = utility_exec::run_durable_for_core(
        &core_snapshot,
        &registry,
        &store_arc,
        &Value::Object(exec_args),
    );
    if let Some(obj) = raw.as_object_mut() {
        obj.entry("runtime".to_owned())
            .or_insert_with(|| json!("herdr-core"));
        obj.entry("fallback_allowed".to_owned())
            .or_insert_with(|| json!(false));
        if !obj.contains_key("delivery_state") {
            let phase = obj.get("phase").and_then(Value::as_str);
            let code = obj.get("code").and_then(Value::as_str);
            if phase == Some("completed") {
                obj.insert("delivery_state".to_owned(), json!("delivered"));
            } else if code == Some("exec_timeout") {
                obj.insert("delivery_state".to_owned(), json!("unknown"));
            }
        }
    }
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("exec", Some(&effective_workspace), sanitized, format)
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
        | "herdr_core_peer_uid_unverified"
        | "herdr_core_peer_pid_unverified"
        | "tui_peer_uid_mismatch"
        | "tmux_unsupported_platform"
        | "rex_unsupported_platform"
        | "unsupported_platform"
        | "write_refused"
        | "confirmation_required"
        | "permission_denied"
        | "readonly"
        | "readonly_mode"
        | "root_not_whitelisted"
        | "human_boundary_blocked"
        | "creation_receipt_missing"
        | "creation_receipt_mismatch"
        | "submit_key_authorization_required"
        | "interrupt_key_authorization_required"
        | "core_protected_root_exec_unsupported"
        | "macos_tcc_authorization_required"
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
        | "tui_timeout"
        | "timeout"
        | "exec_timeout"
        | "idempotency_in_flight"
        | "transport_interrupted"
        | "transport_error"
        | "herdr_core_socket_error"
        | "herdr_core_transport_error"
        | "herdr_core_eof"
        | "connection_lost"
        | "response_lost"
        | "stream_interrupted"
        | "invalid_runtime_response" => exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,

        // 5: local CLI/runtime config or active-runtime ownership unavailable
        "invalid_runtime_backend"
        | "runtime_unavailable"
        | "config_unavailable"
        | "config_invalid"
        | "config_load_failed"
        | "active_runtime_unavailable"
        | "state_store_unavailable"
        | "idempotency_store_unavailable"
        | "herdr_core_unreachable"
        | "herdr_core_socket_unconfigured"
        | "herdr_core_windows_ipc_unverified"
        | "herdr_tui_unreachable"
        | "herdr_tui_socket_unconfigured"
        | "tmux_not_installed"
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
        "readonly_mode" => {
            "Unset HERDR_MCP_READONLY (or set it to 0) to allow mutating operations.".to_owned()
        }
        "creation_receipt_missing" | "creation_receipt_mismatch" => {
            "Only terminals created by hm/herdr-mcp with a durable creation receipt can be written; create one with 'hm run --cwd <dir> -- <cmd...>'.".to_owned()
        }
        "submit_key_authorization_required" => {
            "Re-run 'hm keys' with '--allow-submit' to authorize submit keys (Enter/Return/Ctrl+M/Ctrl+J).".to_owned()
        }
        "interrupt_key_authorization_required" => {
            "Re-run 'hm keys' with '--allow-interrupt' to authorize interrupt keys (Ctrl+C/Ctrl+D/Ctrl+Z/Ctrl+\\).".to_owned()
        }
        "core_protected_root_exec_unsupported" => {
            "Protected (macOS TCC) root execution is refused under herdr-core; run in an unprotected workspace root instead.".to_owned()
        }
        "status_mismatch" => {
            "Check terminal OSC 7501 status via 'hm get <target>' and pass the matching '--if idle|working' condition.".to_owned()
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
        "herdr_tui_unreachable" | "herdr_tui_socket_unconfigured" => {
            "Start a local Herdr TUI server or verify HERDR_SOCKET_PATH, then retry (no Core fallback).".to_owned()
        }
        "ambiguous_endpoint" => {
            "Disambiguate the endpoint with '--endpoint <alias>' or pass an opaque terminal_ref from 'hm ls'.".to_owned()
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
                    Some("run") => render_run_text(payload),
                    Some("ls") => render_ls_text(payload),
                    Some("get") => render_get_text(payload),
                    Some("read") => render_read_text(payload),
                    Some("search") => render_search_text(payload),
                    Some("send") => render_send_text(payload),
                    Some("keys") => render_keys_text(payload),
                    Some("exec") => render_exec_text(payload),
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
        .unwrap_or("terminal");
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoints = data
        .and_then(|d| d.get("endpoints"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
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

    let mut out = if endpoints.len() > 1 {
        let partial_failures = data
            .and_then(|d| d.get("partial_failures"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        format!(
            "runtime={runtime} endpoints={} partial_failures={partial_failures} terminals={}/{}\n",
            endpoints.len(),
            terminals.len(),
            total_count
        )
    } else {
        format!(
            "runtime={runtime} endpoint_identity={endpoint_id} endpoint_generation={endpoint_gen} terminals={}/{}\n",
            terminals.len(),
            total_count
        )
    };
    if endpoints.len() > 1 {
        for ep in endpoints {
            let kind = ep
                .get("backend_kind")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let alias = ep
                .get("backend_instance")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let ep_id = ep
                .get("endpoint_identity")
                .and_then(Value::as_str)
                .unwrap_or("-");
            if ep.get("ok").and_then(Value::as_bool) == Some(true) {
                let ep_gen = ep
                    .get("endpoint_generation")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                out.push_str(&format!(
                    "endpoint {kind}:{alias}  ok=true  endpoint_identity={ep_id}  endpoint_generation={ep_gen}\n"
                ));
            } else {
                let code = ep.get("code").and_then(Value::as_str).unwrap_or("failed");
                out.push_str(&format!(
                    "endpoint {kind}:{alias}  ok=false  code={code}  endpoint_identity={ep_id}\n"
                ));
            }
        }
    }
    if terminals.is_empty() {
        out.push_str("(no terminals)\n");
    } else {
        for item in terminals {
            let target = item.get("target").and_then(Value::as_str).unwrap_or("-");
            let backend = item
                .get("backend_instance")
                .and_then(Value::as_str)
                .or_else(|| item.get("runtime").and_then(Value::as_str))
                .unwrap_or("-");
            let state = item
                .get("state")
                .and_then(Value::as_str)
                .or_else(|| item.get("agent_status").and_then(Value::as_str))
                .unwrap_or("-");
            let cwd = item
                .get("cwd")
                .and_then(Value::as_str)
                .or_else(|| item.get("pane_current_path").and_then(Value::as_str))
                .unwrap_or("-");
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| item.get("pane_title").and_then(Value::as_str))
                .or_else(|| item.get("block_label").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            let obj_gen = item
                .get("object_generation")
                .and_then(Value::as_str)
                .or_else(|| {
                    item.get("identity")
                        .and_then(|id| id.get("object_generation"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("-");
            out.push_str(&format!(
                "  {target}  endpoint={backend}  state={state}  cwd={cwd}  title={title}  object_generation={obj_gen}\n"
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
        .unwrap_or("terminal");
    let backend_instance = data
        .and_then(|d| d.get("backend_instance"))
        .and_then(Value::as_str);
    let endpoint_id = payload
        .get("endpoint_identity")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let endpoint_gen = data
        .and_then(|d| d.get("endpoint_generation"))
        .and_then(Value::as_str)
        .or_else(|| {
            data.and_then(|d| d.get("endpoint_generation_string"))
                .and_then(Value::as_str)
        })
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
        .or_else(|| {
            data.and_then(|d| d.get("agent_status"))
                .and_then(Value::as_str)
        })
        .unwrap_or("-");
    let cwd = data
        .and_then(|d| d.get("cwd"))
        .and_then(Value::as_str)
        .or_else(|| {
            data.and_then(|d| d.get("pane_current_path"))
                .and_then(Value::as_str)
        })
        .unwrap_or("-");
    let title = data
        .and_then(|d| d.get("title"))
        .and_then(Value::as_str)
        .or_else(|| {
            data.and_then(|d| d.get("pane_title"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            data.and_then(|d| d.get("block_label"))
                .and_then(Value::as_str)
        })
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
    if let Some(alias) = backend_instance {
        out.push_str(&format!("backend_instance: {alias}\n"));
    }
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
        .unwrap_or("terminal");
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
        .and_then(|d| d.get("text").or_else(|| d.get("content")))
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
        .unwrap_or("terminal");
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
            let line = hit.get("line").and_then(Value::as_str).unwrap_or("");
            if let Some(col) = hit.get("column").and_then(Value::as_u64) {
                out.push_str(&format!("  {target}:{line_no}:{col}: {line}\n"));
            } else {
                out.push_str(&format!("  {target}:{line_no}: {line}\n"));
            }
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

fn render_run_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let target = payload.get("target").and_then(Value::as_str).unwrap_or("-");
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
    let delivery = payload
        .get("delivery_state")
        .and_then(Value::as_str)
        .unwrap_or("delivered");
    let terminal_ref = data
        .and_then(|d| d.get("terminal_ref"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let op_id = data
        .and_then(|d| d.get("op_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let receipt_recorded = data
        .and_then(|d| d.get("receipt_recorded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cwd = data
        .and_then(|d| d.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let state = data
        .and_then(|d| d.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    out.push_str(&format!("target: {target}\n"));
    out.push_str(&format!("runtime: {runtime}\n"));
    out.push_str(&format!("endpoint_identity: {endpoint_id}\n"));
    out.push_str(&format!("endpoint_generation: {endpoint_gen}\n"));
    out.push_str(&format!("object_generation: {object_gen}\n"));
    out.push_str(&format!("terminal_ref: {terminal_ref}\n"));
    out.push_str(&format!("delivery_state: {delivery}\n"));
    out.push_str(&format!("op_id: {op_id}\n"));
    out.push_str(&format!("receipt_recorded: {receipt_recorded}\n"));
    out.push_str(&format!("cwd: {cwd}\n"));
    out.push_str(&format!("state: {state}\n"));
    out
}

fn render_send_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let target = payload.get("target").and_then(Value::as_str).unwrap_or("-");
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
    let delivery = payload
        .get("delivery_state")
        .and_then(Value::as_str)
        .unwrap_or("delivered");
    let if_state = data
        .and_then(|d| d.get("if"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let receipt_op = data
        .and_then(|d| d.get("creation_receipt_op_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    out.push_str(&format!("target: {target}\n"));
    out.push_str(&format!("runtime: {runtime}\n"));
    out.push_str(&format!("endpoint_identity: {endpoint_id}\n"));
    out.push_str(&format!("object_generation: {object_gen}\n"));
    out.push_str(&format!("delivery_state: {delivery}\n"));
    out.push_str(&format!("if: {if_state}\n"));
    out.push_str(&format!("creation_receipt_op_id: {receipt_op}\n"));
    if let Some(turn) = data.and_then(|d| d.get("turn")).and_then(Value::as_u64) {
        out.push_str(&format!("turn: {turn}\n"));
    }
    out
}

fn render_keys_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let target = payload.get("target").and_then(Value::as_str).unwrap_or("-");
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
    let delivery = payload
        .get("delivery_state")
        .and_then(Value::as_str)
        .unwrap_or("delivered");
    let keys_sent = data
        .and_then(|d| d.get("keys_sent"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let receipt_op = data
        .and_then(|d| d.get("creation_receipt_op_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    out.push_str(&format!("target: {target}\n"));
    out.push_str(&format!("runtime: {runtime}\n"));
    out.push_str(&format!("endpoint_identity: {endpoint_id}\n"));
    out.push_str(&format!("object_generation: {object_gen}\n"));
    out.push_str(&format!("delivery_state: {delivery}\n"));
    out.push_str(&format!("keys_sent: {keys_sent}\n"));
    out.push_str(&format!("creation_receipt_op_id: {receipt_op}\n"));
    out
}

fn render_exec_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let workspace = data
        .and_then(|d| d.get("workspace"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("target").and_then(Value::as_str))
        .unwrap_or("-");
    let cwd = data
        .and_then(|d| d.get("effective_cwd").or_else(|| d.get("project_root")))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let backend = data
        .and_then(|d| d.get("backend"))
        .and_then(Value::as_str)
        .unwrap_or("native");
    let delivery = payload
        .get("delivery_state")
        .and_then(Value::as_str)
        .unwrap_or("delivered");
    let session_id = data
        .and_then(|d| d.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let exit_code_str = data
        .and_then(|d| d.get("exit_code"))
        .and_then(Value::as_i64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_owned());
    let output = data
        .and_then(|d| d.get("output"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut out = format!(
        "# workspace={workspace} cwd={cwd} backend={backend} exit_code={exit_code_str} delivery_state={delivery} session_id={session_id}\n"
    );
    out.push_str(output);
    if !output.is_empty() && !output.ends_with('\n') {
        out.push('\n');
    }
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
        let planned_piped = execute(&args(&["put", "core:t7", "file.txt"]), false);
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

        // 5. Disabled TUI/tmux endpoints fail closed without touching Core; bare
        //    search excludes Core/TUI (zero Core RPCs); cross-device returns stable `unsupported`.
        let rpcs_before_refusals = server.business_rpc_count();
        for disabled_ep_args in [
            &["get", "tui:w1:p1"][..],
            &["read", "tmux:%1"][..],
            &["ls", "tui"][..],
            &["search", "tui:w1:p1", "needle"][..],
        ] {
            let resp = execute_with_context(&args(disabled_ep_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::FAILED,
                "expected exit 1 (endpoint_not_registered) for {disabled_ep_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!("endpoint_not_registered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        let bare_search =
            execute_with_context(&args(&["search", "bare-query-no-selector"]), false, &ctx);
        assert_eq!(bare_search.exit_code, exit_code::OK);
        assert_eq!(bare_search.payload["data"]["searched_panes"], json!(0));
        assert_eq!(bare_search.payload["data"]["matches"], json!([]));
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
            assert_eq!(resp.payload["code"], json!("unsupported"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_refusals,
            "disabled-endpoint, bare-search, and cross-device calls must not contact the local Core socket"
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

    #[cfg(unix)]
    mod fake_endpoints {
        use super::*;
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread::{self, JoinHandle};
        use std::time::Duration;

        #[derive(Debug, Clone)]
        pub struct FakeTuiState {
            pub panes: Vec<Value>,
            pub read_text_by_pane: Vec<(String, String)>,
        }

        pub struct FakeTuiServer {
            pub state: Arc<Mutex<FakeTuiState>>,
            pub rpc_count: Arc<AtomicUsize>,
            pub read_rpc_count: Arc<AtomicUsize>,
            shutdown: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl FakeTuiServer {
            pub fn start(socket_path: &Path, state: FakeTuiState) -> Self {
                let listener = UnixListener::bind(socket_path).expect("bind fake tui socket");
                Self::from_listener(listener, state)
            }

            pub fn start_replacing(
                socket_path: &Path,
                staging_path: &Path,
                state: FakeTuiState,
            ) -> Self {
                let _ = std::fs::remove_file(staging_path);
                let listener = UnixListener::bind(staging_path).expect("bind staging tui socket");
                std::fs::rename(staging_path, socket_path)
                    .expect("rename staging tui socket over original path");
                Self::from_listener(listener, state)
            }

            fn from_listener(listener: UnixListener, state: FakeTuiState) -> Self {
                listener
                    .set_nonblocking(true)
                    .expect("set fake tui listener nonblocking");
                let state = Arc::new(Mutex::new(state));
                let rpc_count = Arc::new(AtomicUsize::new(0));
                let read_rpc_count = Arc::new(AtomicUsize::new(0));
                let shutdown = Arc::new(AtomicBool::new(false));

                let state_bg = Arc::clone(&state);
                let rpc_bg = Arc::clone(&rpc_count);
                let read_bg = Arc::clone(&read_rpc_count);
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
                        let mut line = String::new();
                        if !matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
                            continue;
                        }
                        let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                            continue;
                        };
                        let id = req.get("id").cloned().unwrap_or_else(|| json!("1"));
                        let method = req
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                        rpc_bg.fetch_add(1, Ordering::SeqCst);

                        let snapshot = state_bg.lock().unwrap().clone();
                        let reply = match method {
                            "ping" => json!({
                                "id": id,
                                "result": {
                                    "ok": true,
                                    "version": "0.9.1-fake",
                                    "protocol": 2,
                                }
                            }),
                            "pane.list" => json!({
                                "id": id,
                                "result": {
                                    "panes": snapshot.panes,
                                }
                            }),
                            "pane.get" => {
                                let pane_id = params
                                    .get("pane_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if let Some(found) = snapshot.panes.iter().find(|p| {
                                    p.get("pane_id").and_then(Value::as_str) == Some(pane_id)
                                }) {
                                    json!({
                                        "id": id,
                                        "result": { "pane": found }
                                    })
                                } else {
                                    json!({
                                        "id": id,
                                        "error": {
                                            "code": "pane_not_found",
                                            "message": format!("pane '{pane_id}' not found")
                                        }
                                    })
                                }
                            }
                            "pane.read" => {
                                read_bg.fetch_add(1, Ordering::SeqCst);
                                let pane_id = params
                                    .get("pane_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let req_src = params
                                    .get("source")
                                    .and_then(Value::as_str)
                                    .unwrap_or("visible");
                                if let Some((_, text)) = snapshot
                                    .read_text_by_pane
                                    .iter()
                                    .find(|(id, _)| id == pane_id)
                                {
                                    json!({
                                        "id": id,
                                        "result": {
                                            "read": {
                                                "text": text,
                                                "source": req_src,
                                                "truncated": false,
                                                "unavailable": false,
                                                "revision": 7,
                                            }
                                        }
                                    })
                                } else {
                                    json!({
                                        "id": id,
                                        "error": {
                                            "code": "pane_not_found",
                                            "message": format!("pane '{pane_id}' not found")
                                        }
                                    })
                                }
                            }
                            other => json!({
                                "id": id,
                                "error": {
                                    "code": "unknown_method",
                                    "message": format!("unknown method '{other}'")
                                }
                            }),
                        };
                        let _ = writeln!(stream, "{reply}");
                        let _ = stream.flush();
                    }
                });

                Self {
                    state,
                    rpc_count,
                    read_rpc_count,
                    shutdown,
                    handle: Some(handle),
                }
            }

            pub fn rpc_count(&self) -> usize {
                self.rpc_count.load(Ordering::SeqCst)
            }

            pub fn read_rpc_count(&self) -> usize {
                self.read_rpc_count.load(Ordering::SeqCst)
            }
        }

        impl Drop for FakeTuiServer {
            fn drop(&mut self) {
                self.shutdown.store(true, Ordering::SeqCst);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        pub fn sample_tui_pane(terminal_id: &str) -> Value {
            json!({
                "pane_id": "w1:p1",
                "terminal_id": terminal_id,
                "workspace_id": "w1",
                "tab_id": "tab1",
                "focused": true,
                "cwd": "/tmp/tui-workspace",
                "foreground_cwd": "/tmp/tui-workspace",
                "title": "tui-shell",
                "agent_status": "idle",
                "scroll": { "viewport_rows": 40 },
                "revision": 7,
                // Deliberately include body/preview fields that `ls` must strip:
                "body": "SECRET_TUI_BODY_MUST_NOT_LEAK_IN_LS",
                "preview": "SECRET_TUI_PREVIEW_MUST_NOT_LEAK_IN_LS",
            })
        }

        /// Writes an isolated fake `tmux` executable speaking the exact
        /// read-only commands used by `tmux_terminal.rs` (`show-hooks`,
        /// `display-message`, `list-sessions`, `list-panes`, `capture-pane`).
        pub fn write_fake_tmux_script(dir: &Path, screen_body: &str) -> PathBuf {
            let script_path = dir.join("fake-tmux");
            let body_escaped = screen_body
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let script = format!(
                r##"#!/usr/bin/env python3
import sys

VALUES = {{
    "pid": "5151",
    "start_time": "1700000100",
    "version": "3.4",
    "session_id": "$1",
    "session_name": "dev",
    "window_id": "@1",
    "window_index": "0",
    "window_name": "main",
    "window_linked": "0",
    "pane_id": "%1",
    "pane_index": "0",
    "pane_pid": "6161",
    "pane_dead": "0",
    "pane_dead_status": "",
    "pane_width": "120",
    "pane_height": "40",
    "pane_current_command": "zsh",
    "pane_current_path": "/tmp/tmux-repo",
    "pane_title": "tmux-worker",
    "alternate_on": "0",
    "history_size": "5",
    "history_limit": "2000",
}}

BODY = "{body_escaped}"

def expand(fmt):
    out = fmt
    for k, v in VALUES.items():
        out = out.replace("#{{" + k + "}}", v)
    return out

args = sys.argv[1:]
# Strip leading `-N` and `-S <socket>` / `-L <name>`
i = 0
while i < len(args):
    if args[i] == "-N":
        i += 1
    elif args[i] in ("-S", "-L"):
        i += 2
    else:
        break
args = args[i:]

# Split chained `;` commands
cmds = []
cur = []
for tok in args:
    if tok == ";":
        if cur:
            cmds.append(cur)
            cur = []
    else:
        cur.append(tok)
if cur:
    cmds.append(cur)

for cmd in cmds:
    op = cmd[0]
    if op == "show-hooks":
        pass
    elif op == "list-sessions":
        fmt = cmd[cmd.index("-F") + 1]
        print(expand(fmt))
    elif op == "list-panes":
        fmt = cmd[cmd.index("-F") + 1]
        print(expand(fmt))
    elif op == "display-message":
        fmt = cmd[-1]
        print(expand(fmt))
    elif op == "capture-pane":
        sys.stdout.write(BODY)
        if BODY and not BODY.endswith("\n"):
            sys.stdout.write("\n")
    else:
        sys.stderr.write("unsupported fake tmux cmd: " + op + "\n")
        sys.exit(1)
"##
            );
            std::fs::write(&script_path, script).expect("write fake tmux script");
            let mut perms = std::fs::metadata(&script_path)
                .expect("stat fake tmux script")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).expect("chmod fake tmux script");
            script_path
        }

        /// Owns a background Tokio runtime hosting `rex_terminal::mock::MockServer`
        /// so synchronous `hm` tests can talk to a real Unix WebSocket Rex fake.
        pub struct RunningRexMock {
            pub socket_path: PathBuf,
            _runtime: tokio::runtime::Runtime,
            _server: crate::rex_terminal::mock::MockServer,
        }

        impl RunningRexMock {
            pub fn start(content: &'static str) -> Self {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("build rex mock tokio runtime");
                let server = runtime.block_on(crate::rex_terminal::mock::MockServer::start(
                    crate::rex_terminal::mock::full_behavior(content),
                ));
                let socket_path = server.socket_path.clone();
                Self {
                    socket_path,
                    _runtime: runtime,
                    _server: server,
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn hm_unified_tui_tmux_rex_readonly_and_selector_resolution_with_fakes() {
        use fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };
        use fake_endpoints::{
            FakeTuiServer, FakeTuiState, RunningRexMock, sample_tui_pane, write_fake_tmux_script,
        };
        use std::collections::BTreeMap;
        use std::os::unix::net::UnixListener;

        let root = temp_socket_dir("h12-ok");
        let core_sock = root.join("core.sock");
        let tui_sock = root.join("tui.sock");
        let tmux_sock = root.join("tmux.sock");
        let _core_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let _tui_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);
        let _tmux_guard = crate::test_env::TempUnixSocketGuard::file(&tmux_sock);

        let core_server = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "core_h12_unified_01".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![(
                    "t7".to_owned(),
                    "CORE_ONLY_LINE\nSHARED_LOCAL_NEEDLE in core\n".to_owned(),
                )],
            },
        );
        let tui_server = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_tui_1")],
                read_text_by_pane: vec![(
                    "w1:p1".to_owned(),
                    "TUI_ONLY_LINE\nSHARED_LOCAL_NEEDLE in tui\n".to_owned(),
                )],
            },
        );
        // Bind a real Unix socket for fake tmux so OS socket stat succeeds.
        let _tmux_listener = UnixListener::bind(&tmux_sock).expect("bind fake tmux socket");
        let fake_tmux_bin =
            write_fake_tmux_script(&root, "TMUX_ONLY_LINE\nSHARED_LOCAL_NEEDLE in tmux\n");
        let rex_mock = RunningRexMock::start("REX_ONLY_LINE\nSHARED_LOCAL_NEEDLE in rex\n");

        let mut tmux_map = BTreeMap::new();
        tmux_map.insert(
            "work_tmux".to_owned(),
            tmux_sock.to_string_lossy().into_owned(),
        );
        let mut rex_map = BTreeMap::new();
        rex_map.insert(
            "work_rex".to_owned(),
            rex_mock.socket_path.to_string_lossy().into_owned(),
        );
        let terminals_cfg = TerminalsConfig {
            tmux: tmux_map,
            rex: rex_map,
            remote_read_allowlist: BTreeMap::new(),
        };
        let ctx = HmLocalCoreContext::for_unified(
            terminals_cfg,
            CoreEndpointConfig::Configured(core_sock.clone()),
            TuiEndpointConfig::Configured(tui_sock.clone()),
            Some(fake_tmux_bin),
        );

        let all_socket_strings = [
            core_sock.to_string_lossy().into_owned(),
            tui_sock.to_string_lossy().into_owned(),
            tmux_sock.to_string_lossy().into_owned(),
            rex_mock.socket_path.to_string_lossy().into_owned(),
        ];

        // 1. Bare `hm ls` discovers all 4 endpoints (Core, TUI, registered tmux, registered Rex),
        //    metadata only — zero body/preview/argv/raw socket paths.
        let bare_ls = execute_with_context(&args(&["ls"]), false, &ctx);
        assert_eq!(bare_ls.exit_code, exit_code::OK, "{}", bare_ls.payload);
        assert_eq!(bare_ls.payload["runtime"], json!("terminal"));
        assert_eq!(bare_ls.payload["data"]["metadata_only"], json!(true));
        assert_eq!(
            bare_ls.payload["data"]["partial_failures"],
            json!(0),
            "{}",
            bare_ls.payload
        );
        assert_eq!(bare_ls.payload["data"]["count"], json!(4));
        let listed = bare_ls.payload["data"]["terminals"].as_array().unwrap();
        let kinds: BTreeSet<&str> = listed
            .iter()
            .filter_map(|t| t.get("backend_kind").and_then(Value::as_str))
            .collect();
        assert_eq!(kinds, BTreeSet::from(["core", "tui", "tmux", "rex"]));
        for item in listed {
            assert!(item.get("body").is_none());
            assert!(item.get("preview").is_none());
            assert!(item.get("text").is_none());
            assert!(item.get("content").is_none());
            assert!(item.get("argv").is_none());
        }
        assert!(!bare_ls.stdout.contains("SECRET_SCREEN_BODY"));
        assert!(!bare_ls.stdout.contains("SECRET_TUI_BODY"));
        assert!(!bare_ls.stdout.contains("TMUX_ONLY_LINE"));
        assert!(!bare_ls.stdout.contains("REX_ONLY_LINE"));
        for sock in &all_socket_strings {
            assert!(!bare_ls.stdout.contains(sock), "leaked socket {sock}");
        }

        let bare_ls_text = execute_with_context(&args(&["ls"]), true, &ctx);
        assert_eq!(bare_ls_text.exit_code, exit_code::OK);
        assert!(bare_ls_text.stdout.contains("core:t7"));
        assert!(bare_ls_text.stdout.contains("tui:w1:p1"));
        assert!(bare_ls_text.stdout.contains("tmux:%1"));
        assert!(bare_ls_text.stdout.contains("rex:session:"));

        // 2. Unified `hm get` + `hm read` for TUI, tmux, and Rex (preserving endpoint_identity,
        //    object_generation, and terminal_ref across every backend).
        let get_tui = execute_with_context(&args(&["get", "tui:w1:p1"]), false, &ctx);
        assert_eq!(get_tui.exit_code, exit_code::OK, "{}", get_tui.payload);
        assert_eq!(get_tui.payload["runtime"], json!("tui"));
        assert_eq!(get_tui.payload["target"], json!("tui:w1:p1"));
        assert!(
            get_tui.payload["endpoint_identity"]
                .as_str()
                .unwrap()
                .starts_with("tui_ep_")
        );
        assert!(
            get_tui.payload["object_generation"]
                .as_str()
                .unwrap()
                .contains(":w1:p1:term_tui_1")
        );
        let old_tui_ref = get_tui.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let old_tui_ep_gen = get_tui.payload["data"]["endpoint_generation"]
            .as_str()
            .unwrap()
            .to_owned();

        let read_tui =
            execute_with_context(&args(&["read", &old_tui_ref, "--history"]), true, &ctx);
        assert_eq!(read_tui.exit_code, exit_code::OK, "{}", read_tui.payload);
        assert_eq!(read_tui.payload["runtime"], json!("tui"));
        assert_eq!(
            read_tui.payload["data"]["requested_source"],
            json!("history")
        );
        assert_eq!(read_tui.payload["data"]["captured_source"], json!("recent"));
        assert!(read_tui.stdout.contains("TUI_ONLY_LINE"));

        let get_tmux = execute_with_context(&args(&["get", "tmux:%1"]), false, &ctx);
        assert_eq!(get_tmux.exit_code, exit_code::OK, "{}", get_tmux.payload);
        assert_eq!(get_tmux.payload["runtime"], json!("tmux"));
        assert!(
            get_tmux.payload["endpoint_identity"]
                .as_str()
                .unwrap()
                .starts_with("tmux_ep_")
        );
        let tmux_ref = get_tmux.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let read_tmux = execute_with_context(&args(&["read", &tmux_ref]), false, &ctx);
        assert_eq!(read_tmux.exit_code, exit_code::OK, "{}", read_tmux.payload);
        assert_eq!(read_tmux.payload["runtime"], json!("tmux"));
        assert!(
            read_tmux.payload["data"]["text"]
                .as_str()
                .unwrap()
                .contains("TMUX_ONLY_LINE")
        );

        let rex_canonical = format!(
            "rex:{}/{}",
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID
        );
        let get_rex = execute_with_context(&args(&["get", &rex_canonical]), false, &ctx);
        assert_eq!(get_rex.exit_code, exit_code::OK, "{}", get_rex.payload);
        assert_eq!(get_rex.payload["runtime"], json!("rex"));
        assert!(
            get_rex.payload["endpoint_identity"]
                .as_str()
                .unwrap()
                .starts_with("rex_ep_")
        );
        assert!(
            get_rex.payload["object_generation"]
                .as_str()
                .unwrap()
                .starts_with("rexgen_")
        );
        let rex_ref = get_rex.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let read_rex = execute_with_context(&args(&["read", &rex_ref]), true, &ctx);
        assert_eq!(read_rex.exit_code, exit_code::OK, "{}", read_rex.payload);
        assert_eq!(read_rex.payload["runtime"], json!("rex"));
        assert!(
            read_rex.payload["data"]["text"]
                .as_str()
                .unwrap()
                .contains("REX_ONLY_LINE")
        );
        assert!(read_rex.stdout.contains("REX_ONLY_LINE"));

        // 3. Bare `hm search <query>` searches ONLY registered tmux/Rex endpoints —
        //    ZERO Core or TUI body reads!
        let core_rpcs_before = core_server.business_rpc_count();
        let tui_reads_before = tui_server.read_rpc_count();
        let bare_search =
            execute_with_context(&args(&["search", "SHARED_LOCAL_NEEDLE"]), false, &ctx);
        assert_eq!(
            bare_search.exit_code,
            exit_code::OK,
            "{}",
            bare_search.payload
        );
        assert_eq!(bare_search.payload["data"]["match_count"], json!(2));
        let hit_targets: BTreeSet<&str> = bare_search.payload["data"]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m.get("target").and_then(Value::as_str))
            .collect();
        assert!(hit_targets.contains("tmux:%1"));
        assert!(hit_targets.contains(rex_canonical.as_str()));
        assert_eq!(
            core_server.business_rpc_count(),
            core_rpcs_before,
            "bare search must never read Core"
        );
        assert_eq!(
            tui_server.read_rpc_count(),
            tui_reads_before,
            "bare search must never read TUI"
        );

        // Explicit selectors search TUI / tmux / Rex / Core as requested.
        let search_tui =
            execute_with_context(&args(&["search", "tui", "TUI_ONLY_LINE"]), false, &ctx);
        assert_eq!(
            search_tui.exit_code,
            exit_code::OK,
            "{}",
            search_tui.payload
        );
        assert_eq!(search_tui.payload["runtime"], json!("tui"));
        assert_eq!(search_tui.payload["data"]["match_count"], json!(1));
        assert!(
            search_tui.payload["endpoint_identity"]
                .as_str()
                .unwrap()
                .starts_with("tui_ep_")
        );

        let search_tmux = execute_with_context(
            &args(&["search", "work_tmux", "TMUX_ONLY_LINE"]),
            false,
            &ctx,
        );
        assert_eq!(
            search_tmux.exit_code,
            exit_code::OK,
            "{}",
            search_tmux.payload
        );
        assert_eq!(search_tmux.payload["data"]["match_count"], json!(1));

        let search_rex =
            execute_with_context(&args(&["search", "work_rex", "REX_ONLY_LINE"]), false, &ctx);
        assert_eq!(
            search_rex.exit_code,
            exit_code::OK,
            "{}",
            search_rex.payload
        );
        assert_eq!(search_rex.payload["data"]["match_count"], json!(1));

        // 4. TUI server restart (new socket inode -> new endpoint_generation):
        //    `hm get <old_tui_ref>` and `hm read <old_tui_ref>` re-resolve with
        //    `endpoint_generation_changed: true` and `previous_endpoint_generation`.
        let restarted_tui_state = tui_server.state.lock().unwrap().clone();
        let tui_staging = root.join("tui-restarted.sock");
        let _restarted_tui =
            FakeTuiServer::start_replacing(&tui_sock, &tui_staging, restarted_tui_state);
        drop(tui_server);

        let get_tui_after = execute_with_context(&args(&["get", &old_tui_ref]), false, &ctx);
        assert_eq!(
            get_tui_after.exit_code,
            exit_code::OK,
            "{}",
            get_tui_after.payload
        );
        assert_eq!(
            get_tui_after.payload["data"]["endpoint_generation_changed"],
            json!(true)
        );
        assert_eq!(
            get_tui_after.payload["data"]["previous_endpoint_generation"],
            json!(old_tui_ep_gen)
        );

        // 5. `--on <device>` and `<device>/<target>` selector parsing & resolution:
        //    returns stable `unsupported` (exit 3), preserves target namespace,
        //    normalizes canonical `dev_<ULID>`, and performs ZERO local calls.
        let core_rpcs_before_cross = core_server.business_rpc_count();
        let tui_rpcs_before_cross = _restarted_tui.rpc_count();

        let on_ulid_ls = execute_with_context(
            &args(&["--on", "dev_01j9z000000000000000000001", "ls"]),
            false,
            &ctx,
        );
        assert_eq!(on_ulid_ls.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(on_ulid_ls.payload["code"], json!("unsupported"));
        assert_eq!(on_ulid_ls.payload["fallback_allowed"], json!(false));
        assert_eq!(
            on_ulid_ls.payload["data"]["resolved_selector"]["device"],
            json!("dev_01J9Z000000000000000000001")
        );
        assert_eq!(
            on_ulid_ls.payload["data"]["resolved_selector"]["device_selector_kind"],
            json!("device_id")
        );
        assert_eq!(
            on_ulid_ls.payload["data"]["resolved_selector"]["selector_source"],
            json!("flag_on")
        );

        let inline_short = execute_with_context(&args(&["get", "peer-box/t7"]), false, &ctx);
        assert_eq!(inline_short.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(inline_short.payload["code"], json!("unsupported"));
        assert_eq!(
            inline_short.payload["data"]["resolved_selector"]["device"],
            json!("peer-box")
        );
        assert_eq!(
            inline_short.payload["data"]["resolved_selector"]["device_selector_kind"],
            json!("device_name")
        );
        assert_eq!(
            inline_short.payload["data"]["resolved_selector"]["selector_source"],
            json!("inline_prefix")
        );
        assert_eq!(
            inline_short.payload["data"]["resolved_selector"]["local_target"],
            json!("t7")
        );
        assert_eq!(
            inline_short.payload["data"]["resolved_selector"]["target_namespace"],
            json!("short")
        );

        // `--on` must NOT rewrite `tui:w1:p1` into `core:*`.
        let on_tui_read = execute_with_context(
            &args(&["--on", "peer-box", "read", "tui:w1:p1"]),
            false,
            &ctx,
        );
        assert_eq!(on_tui_read.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(on_tui_read.payload["code"], json!("unsupported"));
        assert_eq!(
            on_tui_read.payload["data"]["resolved_selector"]["local_target"],
            json!("tui:w1:p1")
        );
        assert_eq!(
            on_tui_read.payload["data"]["resolved_selector"]["target_namespace"],
            json!("tui")
        );

        let ls_device_slash = execute_with_context(&args(&["ls", "peer-box/"]), false, &ctx);
        assert_eq!(
            ls_device_slash.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(ls_device_slash.payload["code"], json!("unsupported"));
        assert_eq!(
            ls_device_slash.payload["data"]["resolved_selector"]["target_namespace"],
            json!("all")
        );

        let search_inline = execute_with_context(
            &args(&["search", "peer-box/core:t7", "needle"]),
            false,
            &ctx,
        );
        assert_eq!(
            search_inline.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(search_inline.payload["code"], json!("unsupported"));
        assert_eq!(
            search_inline.payload["data"]["resolved_selector"]["target_namespace"],
            json!("core")
        );

        assert_eq!(
            core_server.business_rpc_count(),
            core_rpcs_before_cross,
            "cross-device calls must never touch local Core"
        );
        assert_eq!(
            _restarted_tui.rpc_count(),
            tui_rpcs_before_cross,
            "cross-device calls must never touch local TUI"
        );

        drop(rex_mock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_unified_mixed_endpoints_and_selector_failures_fail_closed() {
        use fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };
        use fake_endpoints::{FakeTuiServer, FakeTuiState, sample_tui_pane};
        use std::collections::BTreeMap;

        let root = temp_socket_dir("h12-fail");
        let core_sock = root.join("core.sock");
        let tui_sock = root.join("tui.sock");
        let tui_str = tui_sock.to_string_lossy().into_owned();
        let _core_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let _tui_guard = crate::test_env::TempUnixSocketGuard::file(&tui_sock);

        let core_server = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "core_h12_fail_01".to_owned(),
                methods: full_readonly_methods(),
                terminals: vec![sample_t7_terminal(1_796_354_951_470)],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "hello\n".to_owned())],
            },
        );
        let tui_server = FakeTuiServer::start(
            &tui_sock,
            FakeTuiState {
                panes: vec![sample_tui_pane("term_tui_1")],
                read_text_by_pane: vec![("w1:p1".to_owned(), "tui text\n".to_owned())],
            },
        );

        let mut tmux_map = BTreeMap::new();
        tmux_map.insert(
            "tmux_a".to_owned(),
            root.join("tmux-a.sock").to_string_lossy().into_owned(),
        );
        tmux_map.insert(
            "tmux_b".to_owned(),
            root.join("tmux-b.sock").to_string_lossy().into_owned(),
        );
        tmux_map.insert(
            "shared".to_owned(),
            root.join("shared-tmux.sock").to_string_lossy().into_owned(),
        );
        let mut rex_map = BTreeMap::new();
        rex_map.insert(
            "rex_a".to_owned(),
            root.join("rex-a.sock").to_string_lossy().into_owned(),
        );
        rex_map.insert(
            "rex_b".to_owned(),
            root.join("rex-b.sock").to_string_lossy().into_owned(),
        );
        rex_map.insert(
            "shared".to_owned(),
            root.join("shared-rex.sock").to_string_lossy().into_owned(),
        );

        let ctx = HmLocalCoreContext::for_unified(
            TerminalsConfig {
                tmux: tmux_map,
                rex: rex_map,
                remote_read_allowlist: BTreeMap::new(),
            },
            CoreEndpointConfig::Configured(core_sock.clone()),
            TuiEndpointConfig::Configured(tui_sock.clone()),
            None,
        );

        // Fetch one valid TUI ref first for stale/mixed-ref tests.
        let baseline_tui = execute_with_context(&args(&["get", "tui:w1:p1"]), false, &ctx);
        assert_eq!(baseline_tui.exit_code, exit_code::OK);
        let valid_tui_ref = baseline_tui.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        let core_rpcs_before = core_server.business_rpc_count();
        let tui_rpcs_before = tui_server.rpc_count();

        // 1. Mixed endpoints and conflicting hints -> `invalid_target` (exit 2), ZERO backend calls.
        let rex_sample = format!(
            "rex:{}/{}",
            crate::rex_terminal::mock::SESSION_ID,
            crate::rex_terminal::mock::BLOCK_ID
        );
        for mixed_args in [
            vec!["get", "--endpoint", "tui", "core:t7"],
            vec!["read", "--endpoint", "core", "tui:w1:p1"],
            vec!["read", "--endpoint", "tui", "t7"],
            vec!["read", "--endpoint", "tmux_a", rex_sample.as_str()],
            vec!["get", "--endpoint", "core", valid_tui_ref.as_str()],
            vec!["read", "core:t7", "--expected-generation", "tuigen_1_2_3"],
            vec![
                "read",
                "tui:w1:p1",
                "--expected-generation",
                "unix:1:2:3:core1",
            ],
            vec!["read", "tmux:%1", "--expected-generation", "rexgen_1_2_3"],
            vec!["search", "--endpoint", "tui", "core:t7", "needle"],
            vec!["search", "--endpoint", "core", "tui", "needle"],
            vec!["ls", "tui:w1:p1"],
            vec!["--on", "peer-box", "read", "peer-box/t7"],
            vec!["--on", "dev_a", "get", "dev_b/tui:w1:p1"],
            vec!["--on", "dev_a", "ls", "dev_b/"],
            vec!["--on", "dev_a", "read", "w1:p1"],
        ] {
            let resp = execute_with_context(&args(&mixed_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::USAGE,
                "expected exit 2 for mixed/invalid {mixed_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["ok"], json!(false));
            assert_eq!(resp.payload["code"], json!("invalid_target"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }

        // 2. Ambiguous endpoints (alias collision across tmux/rex, or multiple registered
        //    tmux/rex endpoints without `--endpoint` or `terminal_ref`) -> `ambiguous_endpoint` (exit 1).
        for ambig_args in [
            vec!["ls", "shared"],
            vec!["get", "tmux:%1"],
            vec!["read", rex_sample.as_str()],
        ] {
            let resp = execute_with_context(&args(&ambig_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::FAILED,
                "expected exit 1 (ambiguous_endpoint) for {ambig_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!("ambiguous_endpoint"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }

        // 3. Unregistered endpoint fails closed without touching Core or TUI.
        let unreg_ls = execute_with_context(&args(&["ls", "nonexistent_ep"]), false, &ctx);
        assert_eq!(unreg_ls.exit_code, exit_code::FAILED);
        assert_eq!(unreg_ls.payload["code"], json!("endpoint_not_registered"));
        assert_eq!(unreg_ls.payload["fallback_allowed"], json!(false));

        // 4. Write verbs remain refused (`unsupported`, exit 3) on TUI/tmux/cross-device.
        for write_args in [
            vec!["send", "tui:w1:p1", "hi"],
            vec!["keys", "tmux:%1", "Enter"],
            vec!["--on", "peer-box", "send", "core:t7", "hi"],
        ] {
            let resp = execute_with_context(&args(&write_args), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(resp.payload["code"], json!("unsupported"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }

        assert_eq!(
            core_server.business_rpc_count(),
            core_rpcs_before,
            "mixed/ambiguous/refused calls must never touch Core"
        );
        assert_eq!(
            tui_server.rpc_count(),
            tui_rpcs_before,
            "mixed/ambiguous/refused calls must never touch TUI"
        );

        // 5. Stale TUI terminal_ref (wrong endpoint_identity and same-gen replaced terminal_id)
        //    and strict `--expected-generation` mismatch fail closed.
        let wrong_ep_tui_ref = valid_tui_ref.replace("tui_ep_", "tui_ep_0000000000000000");
        let wrong_ep_tui_ref = {
            let parts: Vec<&str> = valid_tui_ref.split('|').collect();
            let _ = wrong_ep_tui_ref;
            format!(
                "{}|{}|tui_ep_0000000000000000|{}|{}|{}",
                parts[0], parts[1], parts[3], parts[4], parts[5]
            )
        };
        let stale_ep = execute_with_context(&args(&["get", &wrong_ep_tui_ref]), false, &ctx);
        assert_eq!(stale_ep.exit_code, exit_code::FAILED);
        assert_eq!(stale_ep.payload["code"], json!("stale_generation"));

        let replaced_tid_ref = valid_tui_ref.replace("|term_tui_1", "|term_tui_old");
        let stale_tid = execute_with_context(&args(&["read", &replaced_tid_ref]), false, &ctx);
        assert_eq!(stale_tid.exit_code, exit_code::FAILED);
        assert_eq!(stale_tid.payload["code"], json!("stale_target"));

        // 6. Unreachable TUI socket fails closed (`herdr_tui_unreachable`, exit 5),
        //    redacts raw socket path, and NEVER falls back to Core.
        drop(tui_server);
        let _ = std::fs::remove_file(&tui_sock);
        let core_rpcs_before_tui_down = core_server.business_rpc_count();
        let tui_down = execute_with_context(&args(&["ls", "tui"]), false, &ctx);
        assert_eq!(tui_down.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(tui_down.payload["code"], json!("herdr_tui_unreachable"));
        assert_eq!(tui_down.payload["fallback_allowed"], json!(false));
        assert!(!tui_down.stdout.contains(&tui_str));
        assert_eq!(
            core_server.business_rpc_count(),
            core_rpcs_before_tui_down,
            "unreachable TUI must never fall back to Core"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    mod fake_core_write {
        use super::*;
        use std::ffi::OsString;
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread::{self, JoinHandle};
        use std::time::Duration;

        pub struct EnvVarGuard {
            key: &'static str,
            prev: Option<OsString>,
        }

        impl EnvVarGuard {
            pub fn set(key: &'static str, value: &str) -> Self {
                let prev = std::env::var_os(key);
                unsafe {
                    std::env::set_var(key, value);
                }
                Self { key, prev }
            }

            pub fn remove(key: &'static str) -> Self {
                let prev = std::env::var_os(key);
                unsafe {
                    std::env::remove_var(key);
                }
                Self { key, prev }
            }
        }

        impl Drop for EnvVarGuard {
            fn drop(&mut self) {
                match self.prev.as_ref() {
                    Some(prev) => unsafe { std::env::set_var(self.key, prev) },
                    None => unsafe { std::env::remove_var(self.key) },
                }
            }
        }

        #[derive(Debug, Clone)]
        pub struct FakeCoreWriteState {
            pub core_id: String,
            pub methods: Vec<String>,
            pub terminals: Vec<Value>,
            pub layout_doc: Value,
            pub next_seq: u64,
            pub drop_on_method: Option<String>,
            pub recorded_sends: Vec<Value>,
            pub recorded_keys: Vec<Value>,
        }

        pub struct FakeCoreWriteServer {
            pub state: Arc<Mutex<FakeCoreWriteState>>,
            pub business_rpcs: Arc<AtomicUsize>,
            pub run_rpcs: Arc<AtomicUsize>,
            pub send_rpcs: Arc<AtomicUsize>,
            pub keys_rpcs: Arc<AtomicUsize>,
            shutdown: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl FakeCoreWriteServer {
            pub fn start(socket_path: &Path, state: FakeCoreWriteState) -> Self {
                let listener =
                    UnixListener::bind(socket_path).expect("bind fake core write socket");
                listener
                    .set_nonblocking(true)
                    .expect("set fake core write listener nonblocking");
                let state = Arc::new(Mutex::new(state));
                let business_rpcs = Arc::new(AtomicUsize::new(0));
                let run_rpcs = Arc::new(AtomicUsize::new(0));
                let send_rpcs = Arc::new(AtomicUsize::new(0));
                let keys_rpcs = Arc::new(AtomicUsize::new(0));
                let shutdown = Arc::new(AtomicBool::new(false));

                let state_bg = Arc::clone(&state);
                let business_bg = Arc::clone(&business_rpcs);
                let run_bg = Arc::clone(&run_rpcs);
                let send_bg = Arc::clone(&send_rpcs);
                let keys_bg = Arc::clone(&keys_rpcs);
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

                            if method == "hello" {
                                let (core_id, methods) = {
                                    let guard = state_bg.lock().unwrap();
                                    (guard.core_id.clone(), guard.methods.clone())
                                };
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "generation": crate::runtime_adapter::HERDR_CORE_PROTOCOL_GENERATION,
                                        "version": "0.1.25",
                                        "framed": false,
                                        "core": {
                                            "id": core_id,
                                            "name": "fake-core-write",
                                        },
                                        "methods": methods,
                                        "features": ["osc7501"],
                                    }
                                });
                                if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                                    break;
                                }
                                continue;
                            }

                            business_bg.fetch_add(1, Ordering::SeqCst);
                            match method {
                                "terminal.run" => {
                                    run_bg.fetch_add(1, Ordering::SeqCst);
                                }
                                "terminal.send" => {
                                    send_bg.fetch_add(1, Ordering::SeqCst);
                                }
                                "terminal.keys" => {
                                    keys_bg.fetch_add(1, Ordering::SeqCst);
                                }
                                _ => {}
                            }

                            let should_drop = {
                                let guard = state_bg.lock().unwrap();
                                guard.drop_on_method.as_deref() == Some(method)
                            };
                            if should_drop {
                                // Simulate a lost response after the server
                                // received the request (transport EOF).
                                drop(stream);
                                break;
                            }

                            let reply = {
                                let mut guard = state_bg.lock().unwrap();
                                match method {
                                    "terminal.list" => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "terminals": guard.terminals,
                                            "hidden_finished": 0,
                                            "machines": [],
                                        }
                                    }),
                                    "doc.get" => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": guard.layout_doc,
                                    }),
                                    "terminal.get" => {
                                        let target = params
                                            .get("terminal")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        if let Some(found) = guard.terminals.iter().find(|t| {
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
                                    "terminal.run" => {
                                        guard.next_seq += 1;
                                        let addr = format!("t{}", guard.next_seq);
                                        let created_ms = 1_796_600_000_000u64 + guard.next_seq;
                                        let cwd = params
                                            .get("cwd")
                                            .and_then(Value::as_str)
                                            .unwrap_or("/tmp")
                                            .to_owned();
                                        let title = params
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("run")
                                            .to_owned();
                                        let term = json!({
                                            "address": addr,
                                            "state": "live",
                                            "cwd": cwd,
                                            "title": title,
                                            "created_ms": created_ms,
                                            "reported": true,
                                            "keep": false,
                                            "turn": 1,
                                            "status": { "state": "idle" },
                                            "foreground": {
                                                "pid": std::process::id(),
                                                "name": "sh",
                                                "cwd": cwd,
                                            },
                                        });
                                        guard.terminals.push(term.clone());
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": term,
                                        })
                                    }
                                    "terminal.send" => {
                                        guard.recorded_sends.push(params.clone());
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "turn": 2,
                                                "started": true,
                                                "status": "working",
                                            }
                                        })
                                    }
                                    "terminal.keys" => {
                                        guard.recorded_keys.push(params.clone());
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "turn": 3,
                                                "status": "idle",
                                            }
                                        })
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
                    run_rpcs,
                    send_rpcs,
                    keys_rpcs,
                    shutdown,
                    handle: Some(handle),
                }
            }

            pub fn business_rpc_count(&self) -> usize {
                self.business_rpcs.load(Ordering::SeqCst)
            }

            pub fn run_rpc_count(&self) -> usize {
                self.run_rpcs.load(Ordering::SeqCst)
            }

            pub fn send_rpc_count(&self) -> usize {
                self.send_rpcs.load(Ordering::SeqCst)
            }

            pub fn keys_rpc_count(&self) -> usize {
                self.keys_rpcs.load(Ordering::SeqCst)
            }
        }

        impl Drop for FakeCoreWriteServer {
            fn drop(&mut self) {
                self.shutdown.store(true, Ordering::SeqCst);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        pub fn full_write_and_exec_methods() -> Vec<String> {
            vec![
                "terminal.list".to_owned(),
                "terminal.get".to_owned(),
                "terminal.read".to_owned(),
                "terminal.run".to_owned(),
                "terminal.send".to_owned(),
                "terminal.keys".to_owned(),
                "doc.get".to_owned(),
                "server.status".to_owned(),
            ]
        }

        pub fn sample_layout_doc(space_id: &str, terminal_addrs: &[&str]) -> Value {
            let children: Vec<Value> = terminal_addrs
                .iter()
                .map(|addr| {
                    json!({
                        "type": "block",
                        "content": { "terminal": addr },
                    })
                })
                .collect();
            json!({
                "version": 1,
                "value": {
                    "spaces": [
                        {
                            "id": space_id,
                            "tabs": [
                                {
                                    "root": {
                                        "type": "split",
                                        "children": children,
                                    }
                                }
                            ]
                        }
                    ]
                }
            })
        }
    }

    #[cfg(unix)]
    #[test]
    fn hm_core_write_and_exec_main_path_with_fake_core_socket() {
        use fake_core::temp_socket_dir;
        use fake_core_write::{
            EnvVarGuard, FakeCoreWriteServer, FakeCoreWriteState, full_write_and_exec_methods,
            sample_layout_doc,
        };

        let _env_guard = crate::test_env::lock();
        let _ro = EnvVarGuard::remove("HERDR_MCP_READONLY");

        let root = temp_socket_dir("h13-main");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        let extra_run_dir = root.join("extra-run");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&extra_run_dir).unwrap();
        let root_canon = std::fs::canonicalize(&root).unwrap();
        let _roots = EnvVarGuard::set("HERDR_MCP_WRITE_ROOTS", root_canon.to_str().unwrap());
        let work_dir_canon = std::fs::canonicalize(&work_dir).unwrap();
        let extra_run_dir_canon = std::fs::canonicalize(&extra_run_dir).unwrap();

        let sock_path = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);

        let user_term = json!({
            "address": "t1",
            "state": "live",
            "cwd": work_dir_canon.to_string_lossy(),
            "title": "user-shell",
            "created_ms": 1_796_500_000_000u64,
            "reported": true,
            "keep": false,
            "turn": 1,
            "status": { "state": "idle" },
            "foreground": {
                "pid": std::process::id(),
                "name": "zsh",
                "cwd": work_dir_canon.to_string_lossy(),
            },
        });
        let server = FakeCoreWriteServer::start(
            &sock_path,
            FakeCoreWriteState {
                core_id: "core-h13-main".to_owned(),
                methods: full_write_and_exec_methods(),
                terminals: vec![user_term],
                layout_doc: sample_layout_doc("space-main", &["t1"]),
                next_seq: 1,
                drop_on_method: None,
                recorded_sends: Vec::new(),
                recorded_keys: Vec::new(),
            },
        );
        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            sock_path.clone(),
            state_dir.clone(),
        );

        // 1. `hm run` creates a Core terminal and persists a durable creation receipt.
        let run_resp = execute_with_context(
            &args(&[
                "run",
                "--cwd",
                extra_run_dir_canon.to_str().unwrap(),
                "--name",
                "worker",
                "--",
                "/bin/sh",
                "-c",
                "echo hi",
            ]),
            false,
            &ctx,
        );
        assert_eq!(
            run_resp.exit_code,
            exit_code::OK,
            "hm run failed: {}",
            run_resp.payload
        );
        assert_eq!(run_resp.payload["ok"], json!(true));
        assert_eq!(run_resp.payload["command"], json!("run"));
        assert_eq!(run_resp.payload["target"], json!("core:t2"));
        assert_eq!(
            run_resp.payload["endpoint_identity"],
            json!("core-h13-main")
        );
        assert_eq!(run_resp.payload["delivery_state"], json!("delivered"));
        assert_eq!(run_resp.payload["data"]["receipt_recorded"], json!(true));
        let created_ref = run_resp.payload["data"]["terminal_ref"]
            .as_str()
            .expect("terminal_ref")
            .to_owned();
        let created_op_id = run_resp.payload["data"]["op_id"]
            .as_str()
            .expect("op_id")
            .to_owned();

        // Also verify `hm terminal run` alias in TTY text mode.
        let run_tty = execute_with_context(
            &args(&[
                "terminal",
                "run",
                "--cwd",
                work_dir_canon.to_str().unwrap(),
                "--",
                "/bin/echo",
                "ok",
            ]),
            true,
            &ctx,
        );
        assert_eq!(run_tty.exit_code, exit_code::OK, "{}", run_tty.stderr);
        assert!(run_tty.stdout.contains("target: core:t3"));
        assert!(run_tty.stdout.contains("receipt_recorded: true"));

        // 2. `hm send` sends to the receipt-owned terminal (via `terminal_ref` and `core:t2`),
        //    reusing `send_core_terminal_rpc` with `force=false`, `wait=false`, `if="idle"`.
        let send_resp = execute_with_context(
            &args(&["send", &created_ref, "hello from hm", "--if", "idle"]),
            false,
            &ctx,
        );
        assert_eq!(
            send_resp.exit_code,
            exit_code::OK,
            "hm send failed: {}",
            send_resp.payload
        );
        assert_eq!(send_resp.payload["ok"], json!(true));
        assert_eq!(send_resp.payload["delivery_state"], json!("delivered"));
        assert_eq!(send_resp.payload["data"]["if"], json!("idle"));
        assert_eq!(
            send_resp.payload["data"]["creation_receipt_op_id"],
            json!(created_op_id)
        );
        {
            let st = server.state.lock().unwrap();
            assert_eq!(st.recorded_sends.len(), 1);
            assert_eq!(st.recorded_sends[0]["terminal"], json!("t2"));
            assert_eq!(st.recorded_sends[0]["text"], json!("hello from hm"));
            assert_eq!(st.recorded_sends[0]["if"], json!("idle"));
            assert_eq!(st.recorded_sends[0]["force"], json!(false));
            assert_eq!(st.recorded_sends[0]["wait"], json!(false));
        }

        // 3. `hm keys` works with explicit `--allow-submit` and `--allow-interrupt`.
        let keys_submit = execute_with_context(
            &args(&["keys", "core:t2", "a", "Enter", "--allow-submit"]),
            false,
            &ctx,
        );
        assert_eq!(
            keys_submit.exit_code,
            exit_code::OK,
            "hm keys submit failed: {}",
            keys_submit.payload
        );
        assert_eq!(keys_submit.payload["ok"], json!(true));
        assert_eq!(keys_submit.payload["delivery_state"], json!("delivered"));
        assert_eq!(keys_submit.payload["data"]["keys_sent"], json!(2));

        let keys_int = execute_with_context(
            &args(&["keys", "core:t2", "ctrl+c", "--allow-interrupt"]),
            true,
            &ctx,
        );
        assert_eq!(keys_int.exit_code, exit_code::OK, "{}", keys_int.stderr);
        assert!(keys_int.stdout.contains("keys_sent: 1"));
        assert_eq!(server.keys_rpc_count(), 2);

        // 4. `hm exec` runs a command in the proven unprotected workspace root via
        //    `herdr_exec` (`core_topology::exec_snapshot_with_store` + `utility_exec::run_durable_for_core`),
        //    auto-selecting the sole layout-proven workspace when `--workspace` is omitted.
        let exec_resp = execute_with_context(
            &args(&[
                "exec",
                "--intent",
                "read_only",
                "--idempotency-key",
                "h13-exec-main-1",
                "--",
                "/bin/sh",
                "-c",
                "printf 'hm-exec-ok'",
            ]),
            false,
            &ctx,
        );
        assert_eq!(
            exec_resp.exit_code,
            exit_code::OK,
            "hm exec failed: {}",
            exec_resp.payload
        );
        assert_eq!(exec_resp.payload["ok"], json!(true));
        assert_eq!(exec_resp.payload["target"], json!("space-main"));
        assert_eq!(exec_resp.payload["delivery_state"], json!("delivered"));
        assert_eq!(exec_resp.payload["data"]["phase"], json!("completed"));
        assert_eq!(exec_resp.payload["data"]["exit_code"], json!(0));
        assert_eq!(exec_resp.payload["data"]["output"], json!("hm-exec-ok"));
        assert_eq!(exec_resp.payload["data"]["idempotent_replay"], json!(false));

        // Durable idempotency replay returns cached result without re-running.
        let exec_replay = execute_with_context(
            &args(&[
                "exec",
                "--workspace",
                "space-main",
                "--intent",
                "read_only",
                "--idempotency-key",
                "h13-exec-main-1",
                "--",
                "/bin/sh",
                "-c",
                "printf 'hm-exec-ok'",
            ]),
            true,
            &ctx,
        );
        assert_eq!(
            exec_replay.exit_code,
            exit_code::OK,
            "{}",
            exec_replay.stderr
        );
        assert_eq!(
            exec_replay.payload["data"]["idempotent_replay"],
            json!(true)
        );
        assert!(exec_replay.stdout.contains("hm-exec-ok"));

        // Confirm the `hm run`-created terminal `t2` in `extra_run_dir` did NOT
        // contribute a root to `hm exec` (excluded by creation receipt).
        let exec_excluded_root = execute_with_context(
            &args(&[
                "exec",
                "--workspace",
                "space-main",
                "--cwd",
                extra_run_dir_canon.to_str().unwrap(),
                "--",
                "/bin/echo",
                "should-not-run",
            ]),
            false,
            &ctx,
        );
        assert_eq!(exec_excluded_root.exit_code, exit_code::FAILED);
        assert_eq!(
            exec_excluded_root.payload["code"],
            json!("project_root_not_in_workspace")
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_core_write_and_exec_refusals_and_unknown_delivery_with_fake_core_socket() {
        use fake_core::temp_socket_dir;
        use fake_core_write::{
            EnvVarGuard, FakeCoreWriteServer, FakeCoreWriteState, full_write_and_exec_methods,
            sample_layout_doc,
        };

        let _env_guard = crate::test_env::lock();
        let _ro = EnvVarGuard::remove("HERDR_MCP_READONLY");

        let root = temp_socket_dir("h13-refuse");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let root_canon = std::fs::canonicalize(&root).unwrap();
        let _roots = EnvVarGuard::set("HERDR_MCP_WRITE_ROOTS", root_canon.to_str().unwrap());
        let work_dir_canon = std::fs::canonicalize(&work_dir).unwrap();

        let sock_path = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);

        let unowned_term = json!({
            "address": "t1",
            "state": "live",
            "cwd": work_dir_canon.to_string_lossy(),
            "title": "unmanaged-user-shell",
            "labels": { "herdr.managed": "true" }, // labels must NEVER authorize writes
            "created_ms": 1_796_500_000_000u64,
            "reported": true,
            "keep": false,
            "turn": 1,
            "status": { "state": "idle" },
            "foreground": {
                "pid": std::process::id(),
                "name": "zsh",
                "cwd": work_dir_canon.to_string_lossy(),
            },
        });
        let server = FakeCoreWriteServer::start(
            &sock_path,
            FakeCoreWriteState {
                core_id: "core-h13-refuse".to_owned(),
                methods: full_write_and_exec_methods(),
                terminals: vec![unowned_term],
                layout_doc: sample_layout_doc("space-main", &["t1"]),
                next_seq: 1,
                drop_on_method: None,
                recorded_sends: Vec::new(),
                recorded_keys: Vec::new(),
            },
        );
        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            sock_path.clone(),
            state_dir.clone(),
        );

        // 1. Terminal without our creation receipt cannot be written (zero send/keys RPCs).
        let unowned_send = execute_with_context(
            &args(&["send", "core:t1", "forbidden", "--if", "idle"]),
            false,
            &ctx,
        );
        assert_eq!(
            unowned_send.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED,
            "{}",
            unowned_send.payload
        );
        assert_eq!(
            unowned_send.payload["code"],
            json!("creation_receipt_missing")
        );
        assert_eq!(
            unowned_send.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(server.send_rpc_count(), 0);

        let unowned_keys = execute_with_context(&args(&["keys", "core:t1", "a"]), false, &ctx);
        assert_eq!(
            unowned_keys.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED,
            "{}",
            unowned_keys.payload
        );
        assert_eq!(
            unowned_keys.payload["code"],
            json!("creation_receipt_missing")
        );
        assert_eq!(server.keys_rpc_count(), 0);

        // 2. Submit and interrupt gates refuse BEFORE touching Core (zero business RPCs).
        let rpcs_before_gates = server.business_rpc_count();
        let no_submit = execute_with_context(&args(&["keys", "core:t1", "Enter"]), false, &ctx);
        assert_eq!(no_submit.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(
            no_submit.payload["code"],
            json!("submit_key_authorization_required")
        );
        let no_interrupt = execute_with_context(&args(&["keys", "core:t1", "ctrl+c"]), false, &ctx);
        assert_eq!(no_interrupt.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(
            no_interrupt.payload["code"],
            json!("interrupt_key_authorization_required")
        );
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_gates,
            "submit/interrupt gate refusal must send zero business RPCs"
        );

        // 3. Lost response on `hm run` stays `unknown` (exit 4, no retry, spawn gap stays pending).
        server.state.lock().unwrap().drop_on_method = Some("terminal.run".to_owned());
        let runs_before_lost = server.run_rpc_count();
        let lost_run = execute_with_context(
            &args(&[
                "run",
                "--cwd",
                work_dir_canon.to_str().unwrap(),
                "--",
                "/bin/echo",
                "lost",
            ]),
            false,
            &ctx,
        );
        assert_eq!(
            lost_run.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
            "{}",
            lost_run.payload
        );
        assert_eq!(lost_run.payload["ok"], json!(false));
        assert_eq!(lost_run.payload["delivery_state"], json!("unknown"));
        assert_eq!(lost_run.payload["retryable"], json!(false));
        assert_eq!(lost_run.payload["fallback_allowed"], json!(false));
        assert_eq!(lost_run.payload["data"]["receipt_recorded"], json!(false));
        assert_eq!(
            server.run_rpc_count(),
            runs_before_lost + 1,
            "lost terminal.run response must never retry or replay"
        );
        {
            let store = StateStore::open_in_dir(&state_dir, "state").unwrap();
            let (_addrs, gaps) = core_terminal::list_runtime_core_ownership(&store).unwrap();
            assert_eq!(gaps.len(), 1, "lost run must leave a pending SpawnGap");
        }

        // Create one owned terminal normally, then simulate a lost `terminal.send` response.
        server.state.lock().unwrap().drop_on_method = None;
        let created = execute_with_context(
            &args(&[
                "run",
                "--cwd",
                work_dir_canon.to_str().unwrap(),
                "--",
                "/bin/sh",
                "-c",
                "cat",
            ]),
            false,
            &ctx,
        );
        assert_eq!(created.exit_code, exit_code::OK, "{}", created.payload);
        let owned_target = created.payload["target"]
            .as_str()
            .expect("owned target")
            .to_owned();

        server.state.lock().unwrap().drop_on_method = Some("terminal.send".to_owned());
        let sends_before_lost = server.send_rpc_count();
        let lost_send = execute_with_context(
            &args(&["send", &owned_target, "uncertain", "--if", "idle"]),
            true,
            &ctx,
        );
        assert_eq!(
            lost_send.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
            "{}",
            lost_send.payload
        );
        assert_eq!(lost_send.payload["ok"], json!(false));
        assert_eq!(lost_send.payload["delivery_state"], json!("unknown"));
        assert_eq!(lost_send.payload["retryable"], json!(false));
        assert_eq!(lost_send.payload["fallback_allowed"], json!(false));
        assert!(lost_send.stderr.contains("delivery_state: unknown"));
        assert_eq!(
            server.send_rpc_count(),
            sends_before_lost + 1,
            "lost terminal.send response must never retry or replay"
        );
        server.state.lock().unwrap().drop_on_method = None;

        // 4. Protected root refusal on `hm exec` happens pre-launch with zero business RPCs.
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var("HOME").expect("HOME set on macOS");
            let protected_cwd = format!("{home}/Documents/hm-h13-protected-never-created");
            let rpcs_before_protected = server.business_rpc_count();
            let protected_exec = execute_with_context(
                &args(&[
                    "exec",
                    "--workspace",
                    "space-main",
                    "--cwd",
                    &protected_cwd,
                    "--",
                    "/bin/echo",
                    "nope",
                ]),
                false,
                &ctx,
            );
            assert_eq!(
                protected_exec.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "{}",
                protected_exec.payload
            );
            assert_eq!(
                protected_exec.payload["code"],
                json!("core_protected_root_exec_unsupported")
            );
            assert_eq!(
                protected_exec.payload["delivery_state"],
                json!("not_delivered")
            );
            assert_eq!(protected_exec.payload["fallback_allowed"], json!(false));
            assert_eq!(
                server.business_rpc_count(),
                rpcs_before_protected,
                "protected-root exec refusal must send zero business RPCs"
            );
        }

        // 5. Core write capability refusal & cross-device `--on` refusal -> ZERO business RPCs.
        server.state.lock().unwrap().methods = vec!["templates.list".to_owned()];
        let rpcs_before_cap = server.business_rpc_count();
        for cap_args in [
            vec![
                "run",
                "--cwd",
                work_dir_canon.to_str().unwrap(),
                "--",
                "/bin/echo",
                "x",
            ],
            vec!["send", &owned_target, "x", "--if", "idle"],
            vec!["keys", &owned_target, "a"],
            vec!["exec", "--workspace", "space-main", "--", "/bin/echo", "x"],
        ] {
            let resp = execute_with_context(&args(&cap_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 on capability refusal for {cap_args:?}, got {}",
                resp.payload
            );
            assert_eq!(
                resp.payload["code"],
                json!("runtime_capability_unsupported")
            );
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        for cross_args in [
            vec!["--on", "dev_other", "run", "--", "/bin/echo", "x"],
            vec!["--on", "dev_other", "send", &owned_target, "x"],
            vec!["--on", "dev_other", "keys", &owned_target, "a"],
            vec!["--on", "dev_other", "exec", "--", "/bin/echo", "x"],
            vec!["run", "--endpoint", "tui", "--", "/bin/echo", "x"],
            vec!["send", "tui:w1:p1", "x"],
            vec!["keys", "tmux:%1", "a"],
        ] {
            let resp = execute_with_context(&args(&cross_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 (unsupported) for {cross_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!("unsupported"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_cap,
            "Core capability, cross-device, and non-Core refusals must send zero business RPCs"
        );

        // 6. Readonly mode (`HERDR_MCP_READONLY=1`) refuses ALL FOUR verbs with zero business RPCs.
        server.state.lock().unwrap().methods = full_write_and_exec_methods();
        let _ro_on = EnvVarGuard::set("HERDR_MCP_READONLY", "1");
        let rpcs_before_ro = server.business_rpc_count();
        for ro_args in [
            vec![
                "run",
                "--cwd",
                work_dir_canon.to_str().unwrap(),
                "--",
                "/bin/echo",
                "ro",
            ],
            vec!["send", &owned_target, "ro", "--if", "idle"],
            vec!["keys", &owned_target, "a"],
            vec!["exec", "--workspace", "space-main", "--", "/bin/echo", "ro"],
        ] {
            let resp = execute_with_context(&args(&ro_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 (readonly_mode) for {ro_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!("readonly_mode"));
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_ro,
            "HERDR_MCP_READONLY=1 must refuse all four verbs with zero business RPCs"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }
}
