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
//!   and `prompt::runtime_core_terminal_ownership_from_store`), `ExecRegistry::new_with_client`, and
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
use crate::device_refs;
use crate::exec_sessions::ExecRegistry;
use crate::machine_router;
use crate::mcp_stdio_shim::{
    self, CrossDeviceClientConfig, CrossDeviceTailnetRouter, RemoteRouteEvidence,
};
use crate::mutation;
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    CORE_STATUS_METHOD, CORE_TERMINALS_GET_METHOD, CORE_TERMINALS_LIST_METHOD,
    CORE_TERMINALS_READ_METHOD, MACHINE_EXEC_METHOD, MACHINE_FILE_EDIT_METHOD,
    MACHINE_FILE_READ_METHOD, MACHINE_FILE_WRITE_METHOD, TERMINAL_GET_METHOD, TERMINAL_KEYS_METHOD,
    TERMINAL_LIST_METHOD, TERMINAL_READ_METHOD, TERMINAL_RUN_METHOD, TERMINAL_SEARCH_METHOD,
    TERMINAL_SEND_METHOD,
};
use crate::projects;
use crate::pty_terminal;
use crate::rex_terminal;
use crate::runtime_adapter::{
    self, AdmittedBackendConfig, EnvOverrides, HC_TERMINAL_READ_DEFAULT_LINES,
    HC_TERMINAL_READ_DEFAULT_MAX_BYTES, HC_TERMINAL_READ_MAX_BYTES, HC_TERMINAL_READ_MAX_LINES,
    HerdrCoreClient, RuntimeBackend, RuntimeBackendSelection, RuntimeCapabilities,
};
use crate::state_store::StateStore;
use crate::terminal_router::{
    self, TERMINAL_OVERALL_DEADLINE, resolve_builtin_core_config, resolve_builtin_tui_config,
};
use crate::tmux_terminal::{self, ReadSource};
use crate::tui_terminal::{self, TUI_BUILTIN_ALIAS, TUI_REF_PREFIX, TuiEndpointConfig};
use crate::utility_exec;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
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

/// Internal dispatch marker prepended by the managed Windows `hm.cmd` shim.
///
/// A batch file cannot set the launched executable's `argv[0]`, so `hm.cmd`
/// passes this as its first argument and `herdr-mcp.exe` recognizes it before
/// public CLI parsing. It is deliberately not part of the public CLI grammar.
pub const HM_CMD_DISPATCH_ARG: &str = "--__herdr_hm_cmd";

/// Process dispatch selected from the entrypoint name or the internal marker.
#[derive(Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// Enter the `hm` command tree with the marker stripped.
    Hm(Vec<String>),
    /// Enter the public `herdr-mcp` CLI with the original arguments.
    Public,
}

/// Resolve process dispatch from `argv[0]` and the arguments following it.
///
/// `argv[0]` stays authoritative for Unix symlinks; the marker covers the
/// Windows batch shim, which always launches `herdr-mcp.exe`. Pure and
/// platform-independent so both paths are testable off Windows.
pub fn resolve_dispatch(argv0: Option<&OsStr>, args: &[String]) -> Dispatch {
    let (marked, args) = match args.split_first() {
        Some((first, rest)) if first == HM_CMD_DISPATCH_ARG => (true, rest),
        _ => (false, args),
    };
    if marked || invoked_as_hm(argv0) {
        Dispatch::Hm(args.to_vec())
    } else {
        Dispatch::Public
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
        usage: "attach <target> [--observe | --write] [--history <n>] [--allow-submit] [--allow-interrupt]",
        summary: "attach to a Core terminal (observe default; --write receipt-only; detach: ctrl+\\)",
        status: CommandStatus::Implemented,
        mutating: false,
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
        status: CommandStatus::Implemented,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "rm",
        alias: Some("terminal rm"),
        usage: "rm <target> --confirm",
        summary: "remove a receipt-owned terminal created by hm/herdr-mcp",
        status: CommandStatus::Implemented,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Terminals,
        name: "label",
        alias: Some("terminal label"),
        usage: "label <target> <label>",
        summary: "set a runtime-managed label on a receipt-owned terminal",
        status: CommandStatus::Implemented,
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
        summary: "send Ctrl+C through the keys interrupt gate",
        status: CommandStatus::Implemented,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "wait",
        alias: Some("terminal wait"),
        usage: "wait <target> --for <text> [--timeout-ms <ms>]",
        summary: "wait for output (clamped to 20s; timeout returns checkpoint)",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "put",
        alias: Some("terminal put"),
        usage: "put <target> <file>",
        summary: "send a validated file beside a local Core terminal",
        status: CommandStatus::Implemented,
        mutating: true,
        allows_on_device: true,
    },
    CommandSpec {
        group: CommandGroupId::Talk,
        name: "agent",
        alias: None,
        usage: "agent dispatch|inbox|status|ack|reclaim ...",
        summary: "dispatch an agent task or read agent inbox",
        status: CommandStatus::Implemented,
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
        status: CommandStatus::Implemented,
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
        usage: "events [--since <cursor>] [--limit <n>]",
        summary: "read bounded events with next cursor (not supported on local Core)",
        status: CommandStatus::Implemented,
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
        status: CommandStatus::Implemented,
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
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "permissions",
        alias: None,
        usage: "permissions status|verify",
        summary: "inspect/verify permissions (grant/setup stay on herdr-mcp)",
        status: CommandStatus::Implemented,
        mutating: false,
        allows_on_device: false,
    },
    CommandSpec {
        group: CommandGroupId::More,
        name: "version",
        alias: None,
        usage: "version",
        summary: "print hm/herdr-mcp runtime version and contract",
        status: CommandStatus::Implemented,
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

/// Operational/internal commands intentionally retained on `herdr-mcp` only,
/// mapped to the exact invocation `hm` suggests for them. Verified against the
/// built binary with `--help`: `server` is not a verb at all, bare `update`
/// applies an update, and every other reserved name rejects a missing action,
/// so those settle for the `herdr-mcp --help` inventory instead of a guessed or
/// mutating bare command. Names outside this table are not reserved.
fn herdr_mcp_only_next_step(name: &str) -> Option<&'static str> {
    match name {
        "server" | "service" => Some("service status"),
        "update" => Some("update status"),
        "link" => Some("link status"),
        "install" | "reinstall" | "uninstall" | "rollback" | "herdr-supervisor" | "tcc-broker"
        | "native-host" | "extension-host" | "worker" | "connector" | "automation"
        | "candidate" | "dev" | "artifact" | "browser-page" | "semantic" | "continuity"
        | "qualification" | "instance" | "config" | "scan" | "network" | "webchat" | "memory"
        | "mcp-stdio" | "lang" | "profile" | "host" | "extension" | "agent-skill"
        | "git-filter" => Some("--help"),
        _ => None,
    }
}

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
        || raw.starts_with("pty:")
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
        || value.starts_with(pty_terminal::REF_PREFIX)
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
    } else if local.starts_with("pty:") || local.starts_with(pty_terminal::REF_PREFIX) {
        "pty"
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
    if let Some(rest_ref) = local.strip_prefix(pty_terminal::REF_PREFIX) {
        let parts: Vec<_> = rest_ref.split('|').collect();
        if parts.len() == 5
            && parts[0] == pty_terminal::ALIAS
            && parts[1..].iter().all(|part| !part.is_empty())
        {
            return Ok(());
        }
        return Err((
            "malformed PTY terminal_ref".to_owned(),
            Some("Pass a valid pty_ref_v1 returned by 'hm ls' or 'hm get'.".to_owned()),
        ));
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
    if let Some(pty_id) = local.strip_prefix("pty:") {
        if !pty_id.is_empty() && !pty_id.contains(':') && !pty_id.contains('/') {
            return Ok(());
        }
        return Err((
            "invalid PTY target (expected pty:<id>)".to_owned(),
            Some("Use 'pty:<id>' or a 'pty_ref_v1|...' reference from 'hm ls pty'.".to_owned()),
        ));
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
    pub(crate) workspace_roots: Vec<String>,
    pub(crate) tmux_bin_override: Option<PathBuf>,
    pub(crate) state_dir_override: Option<PathBuf>,
    pub(crate) cross_device_config: Option<CrossDeviceClientConfig>,
    pub(crate) cross_device_tailnet: Option<Rc<RefCell<CrossDeviceTailnetRouter>>>,
    pub(crate) local_daemon_port: Option<u16>,
    pub(crate) local_daemon_token: Option<crate::cross_device_pool::RedactedDaemonToken>,
    pub(crate) daemon_pool_ready: std::rc::Rc<std::cell::Cell<Option<bool>>>,
    pub(crate) local_instance: String,
    pub(crate) admitted_config: Option<AdmittedBackendConfig>,
    daily: daily::HmDailyOverrides,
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
                    workspace_roots: Vec::new(),
                    tmux_bin_override: None,
                    state_dir_override: None,
                    cross_device_config: None,
                    cross_device_tailnet: None,
                    local_daemon_port: None,
                    local_daemon_token: None,
                    daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
                    local_instance: "default".to_owned(),
                    admitted_config: None,
                    daily: daily::HmDailyOverrides::default(),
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
                    workspace_roots: Vec::new(),
                    tmux_bin_override: None,
                    state_dir_override: None,
                    cross_device_config: None,
                    cross_device_tailnet: None,
                    local_daemon_port: None,
                    local_daemon_token: None,
                    daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
                    local_instance: "default".to_owned(),
                    admitted_config: None,
                    daily: daily::HmDailyOverrides::default(),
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
                    workspace_roots: Vec::new(),
                    tmux_bin_override: None,
                    state_dir_override: None,
                    cross_device_config: None,
                    cross_device_tailnet: None,
                    local_daemon_port: None,
                    local_daemon_token: None,
                    daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
                    local_instance: "default".to_owned(),
                    admitted_config: None,
                    daily: daily::HmDailyOverrides::default(),
                };
            }
        };
        let explicit = config.runtime_backend != RuntimeBackend::Tui
            || config.runtime_herdr_core_socket.is_some();
        let backend_selection =
            runtime_adapter::resolve_backend_selection_with_env(Some(&config), explicit, &env).ok();
        let admitted_config = AdmittedBackendConfig::capture(&paths).ok();
        let (core_config, tui_config) = (
            resolve_builtin_core_config(&config),
            resolve_builtin_tui_config(),
        );
        let cross_device_config = CrossDeviceClientConfig::from_paths_and_config(&paths, &config);
        let cross_device_tailnet = cross_device_config
            .as_ref()
            .map(|_| Rc::new(RefCell::new(CrossDeviceTailnetRouter::new_production())));
        let local_daemon_token = crate::service_manager::doctor_runtime_token()
            .ok()
            .flatten()
            .map(crate::cross_device_pool::RedactedDaemonToken);
        let local_daemon_port = (!crate::cross_device_pool::daemon_pool_disabled_by_env()
            && local_daemon_token.is_some())
        .then_some(config.runtime_port);
        let local_instance = paths.instance.name().unwrap_or("default").to_owned();
        Self {
            terminals: config.terminals,
            core_config,
            tui_config,
            backend_selection,
            config_error: None,
            workspace_roots: config.workspace_roots,
            tmux_bin_override: None,
            state_dir_override: None,
            cross_device_config,
            cross_device_tailnet,
            local_daemon_port,
            local_daemon_token,
            daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
            local_instance,
            admitted_config,
            daily: daily::HmDailyOverrides::default(),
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
        Ok(paths.default_candidate_state_dir())
    }

    pub(crate) fn open_state_store(&self) -> Result<StateStore, String> {
        if let Some(dir) = &self.state_dir_override {
            return StateStore::open_in_dir(dir, "state");
        }
        core_terminal::open_default_state_store()
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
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
            workspace_roots: Vec::new(),
            tmux_bin_override: None,
            state_dir_override: None,
            cross_device_config: None,
            cross_device_tailnet: None,
            local_daemon_port: None,
            local_daemon_token: None,
            daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
            local_instance: "default".to_owned(),
            admitted_config: None,
            daily: daily::HmDailyOverrides::isolated(),
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn for_core_socket_with_state_dir(socket_path: PathBuf, state_dir: PathBuf) -> Self {
        let mut ctx = Self::for_core_socket(socket_path);
        ctx.state_dir_override = Some(state_dir);
        ctx
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn for_none(workspace_roots: Vec<String>, state_dir: PathBuf) -> Self {
        Self {
            terminals: TerminalsConfig::default(),
            core_config: CoreEndpointConfig::Disabled,
            tui_config: TuiEndpointConfig::Disabled,
            backend_selection: Some(RuntimeBackendSelection {
                backend: RuntimeBackend::None,
                source: "hm_test_none",
                herdr_core_socket: None,
            }),
            config_error: None,
            workspace_roots,
            tmux_bin_override: None,
            state_dir_override: Some(state_dir),
            cross_device_config: None,
            cross_device_tailnet: None,
            local_daemon_port: None,
            local_daemon_token: None,
            daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
            local_instance: "default".to_owned(),
            admitted_config: None,
            daily: daily::HmDailyOverrides::isolated(),
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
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
            workspace_roots: Vec::new(),
            tmux_bin_override,
            state_dir_override: None,
            cross_device_config: None,
            cross_device_tailnet: None,
            local_daemon_port: None,
            local_daemon_token: None,
            daemon_pool_ready: std::rc::Rc::new(std::cell::Cell::new(None)),
            local_instance: "default".to_owned(),
            admitted_config: None,
            daily: daily::HmDailyOverrides::isolated(),
        }
    }

    pub(crate) fn daemon_pool_endpoint(&self) -> Option<(u16, &str)> {
        Some((
            self.local_daemon_port?,
            self.local_daemon_token.as_ref()?.expose(),
        ))
    }

    pub(crate) fn ensure_daemon_pool_ready(&self, expected_device_id: &str) -> Option<(u16, &str)> {
        let (port, token) = self.daemon_pool_endpoint()?;
        match self.daemon_pool_ready.get() {
            Some(true) => Some((port, token)),
            Some(false) => None,
            None => {
                let ready = matches!(
                    crate::cross_device_pool::DaemonCrossDeviceClient::probe_capabilities(
                        port,
                        token,
                        &self.local_instance,
                        expected_device_id,
                    ),
                    Ok(true)
                );
                self.daemon_pool_ready.set(Some(ready));
                ready.then_some((port, token))
            }
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_cross_device(
        mut self,
        cfg: CrossDeviceClientConfig,
        router: CrossDeviceTailnetRouter,
    ) -> Self {
        self.cross_device_config = Some(cfg);
        self.cross_device_tailnet = Some(Rc::new(RefCell::new(router)));
        self
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_local_daemon_port(mut self, port: u16, token: &str) -> Self {
        self.local_daemon_port = Some(port);
        self.local_daemon_token = Some(crate::cross_device_pool::RedactedDaemonToken(
            token.to_owned(),
        ));
        self.daemon_pool_ready.set(None);
        self
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_local_mcp(mut self, endpoint: String, token: String) -> Self {
        self.daily.local_mcp_override = Some((endpoint, token));
        self
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_stdin(mut self, content: impl Into<String>) -> Self {
        self.daily.stdin_override = Some(content.into());
        self
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_permissions(
        mut self,
        report: Result<crate::macos_permissions::PermissionReport, String>,
    ) -> Self {
        self.daily.permissions_override = Some(report);
        self
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn with_doctor_admission(
        mut self,
        observation: crate::runtime_adapter::RuntimeProcessAdmissionObservation,
    ) -> Self {
        self.daily.doctor_admission_override = Some(observation);
        self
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
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn execute_with_context(
    args: &[String],
    stdout_is_tty: bool,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    execute_inner(args, stdout_is_tty, Some(ctx))
}

struct ScopedInstanceEnv {
    prev: Option<std::ffi::OsString>,
}

impl ScopedInstanceEnv {
    fn enter(instance: Option<&str>) -> Option<Self> {
        let name = instance?;
        let prev = std::env::var_os("HERDR_MCP_INSTANCE");
        unsafe { std::env::set_var("HERDR_MCP_INSTANCE", name) };
        Some(Self { prev })
    }
}

impl Drop for ScopedInstanceEnv {
    fn drop(&mut self) {
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var("HERDR_MCP_INSTANCE", v),
                None => std::env::remove_var("HERDR_MCP_INSTANCE"),
            }
        }
    }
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

    let _instance_guard = if injected_ctx.is_none() {
        ScopedInstanceEnv::enter(extracted.instance.as_deref())
    } else {
        None
    };

    // `--help` / `-h` and `--version` / `-V` default to human-readable text even
    // when piped, unless `--json` was explicitly passed.
    let flag_format = if extracted.explicit_json {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    };
    let standard_format = if extracted.explicit_text {
        OutputFormat::Text
    } else {
        OutputFormat::resolve(extracted.explicit_json, stdout_is_tty)
    };

    if extracted.help_flag {
        let topic = extract_help_topic_for_flag(&extracted.positionals);
        return handle_help(&topic, flag_format);
    }
    if extracted.version_flag {
        return handle_version(flag_format);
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
            "next_step": "Run 'hm --help' to see global options and commands.",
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

fn extract_help_topic_for_flag(positionals: &[String]) -> Vec<String> {
    let Some(first) = positionals.first() else {
        return Vec::new();
    };
    if first.starts_with('-') || first == "--" {
        return Vec::new();
    }
    let mut topic = vec![first.clone()];
    if let Some(second) = positionals.get(1)
        && !second.starts_with('-')
        && second != "--"
        && matches!(
            first.as_str(),
            "terminal" | "file" | "agent" | "device" | "machine" | "permissions"
        )
    {
        topic.push(second.clone());
    }
    topic
}

#[derive(Debug)]
struct GlobalFlags {
    explicit_json: bool,
    explicit_text: bool,
    help_flag: bool,
    version_flag: bool,
    instance: Option<String>,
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
    let mut explicit_text = false;
    let mut help_flag = false;
    let mut version_flag = false;
    let mut instance: Option<String> = None;
    let mut on_device: Option<String> = None;
    let mut positionals = Vec::with_capacity(args.len());
    let mut index = 0;

    // Pre-scan `--json` before `--` so even a flag parse error honors `--json`.
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--json" || arg == "--format=json" {
            explicit_json = true;
            break;
        }
    }

    let mut seen_json = false;
    let mut seen_text = false;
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
                if seen_text {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "cannot combine '--json' with '--text'".to_owned(),
                        next_step: "Pass either '--json' or '--text', not both.".to_owned(),
                    });
                }
                seen_json = true;
                index += 1;
            }
            "--text" => {
                if seen_text {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--text' flag".to_owned(),
                        next_step: "Pass '--text' at most once.".to_owned(),
                    });
                }
                if seen_json {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "cannot combine '--text' with '--json'".to_owned(),
                        next_step: "Pass either '--text' or '--json', not both.".to_owned(),
                    });
                }
                seen_text = true;
                explicit_text = true;
                index += 1;
            }
            "--format" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "'--format' requires 'text' or 'json'".to_owned(),
                        next_step: "Pass '--format text' or '--format json'.".to_owned(),
                    });
                };
                match value.as_str() {
                    "json" => {
                        if seen_text {
                            return Err(FlagParseError {
                                explicit_json,
                                code: "invalid_argument",
                                target: None,
                                message: "cannot combine '--format json' with '--text'".to_owned(),
                                next_step: "Pass either '--json' or '--text', not both.".to_owned(),
                            });
                        }
                        seen_json = true;
                    }
                    "text" => {
                        if seen_json {
                            return Err(FlagParseError {
                                explicit_json,
                                code: "invalid_argument",
                                target: None,
                                message: "cannot combine '--format text' with '--json'".to_owned(),
                                next_step: "Pass either '--text' or '--json', not both.".to_owned(),
                            });
                        }
                        seen_text = true;
                        explicit_text = true;
                    }
                    other => {
                        return Err(FlagParseError {
                            explicit_json,
                            code: "invalid_argument",
                            target: None,
                            message: format!(
                                "invalid '--format' value '{}': expected 'text' or 'json'",
                                sanitize_for_message(other)
                            ),
                            next_step: "Pass '--format text' or '--format json'.".to_owned(),
                        });
                    }
                }
                index += 2;
            }
            value if value.starts_with("--format=") => {
                let fmt_val = &value["--format=".len()..];
                match fmt_val {
                    "json" => {
                        if seen_text {
                            return Err(FlagParseError {
                                explicit_json,
                                code: "invalid_argument",
                                target: None,
                                message: "cannot combine '--format=json' with '--text'".to_owned(),
                                next_step: "Pass either '--json' or '--text', not both.".to_owned(),
                            });
                        }
                        seen_json = true;
                    }
                    "text" => {
                        if seen_json {
                            return Err(FlagParseError {
                                explicit_json,
                                code: "invalid_argument",
                                target: None,
                                message: "cannot combine '--format=text' with '--json'".to_owned(),
                                next_step: "Pass either '--text' or '--json', not both.".to_owned(),
                            });
                        }
                        seen_text = true;
                        explicit_text = true;
                    }
                    other => {
                        return Err(FlagParseError {
                            explicit_json,
                            code: "invalid_argument",
                            target: None,
                            message: format!(
                                "invalid '--format' value '{}': expected 'text' or 'json'",
                                sanitize_for_message(other)
                            ),
                            next_step: "Pass '--format=text' or '--format=json'.".to_owned(),
                        });
                    }
                }
                index += 1;
            }
            "-h" | "--help" => {
                help_flag = true;
                index += 1;
            }
            "-V" | "--version" => {
                version_flag = true;
                index += 1;
            }
            "--instance" | "-i" => {
                if instance.is_some() {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--instance' flag".to_owned(),
                        next_step: "Specify '--instance <name>' at most once.".to_owned(),
                    });
                }
                let Some(value) = args.get(index + 1) else {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "'--instance' requires an instance name".to_owned(),
                        next_step: "Pass an instance name such as '--instance uat'.".to_owned(),
                    });
                };
                if let Err(reason) = crate::instance::InstanceId::parse(value) {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: reason,
                        next_step: "Pass a valid instance name (letters, digits, '-' or '_'; not 'server').".to_owned(),
                    });
                }
                instance = Some(value.clone());
                index += 2;
            }
            value if value.starts_with("--instance=") => {
                if instance.is_some() {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: "duplicate '--instance' flag".to_owned(),
                        next_step: "Specify '--instance <name>' at most once.".to_owned(),
                    });
                }
                let inst_val = &value["--instance=".len()..];
                if let Err(reason) = crate::instance::InstanceId::parse(inst_val) {
                    return Err(FlagParseError {
                        explicit_json,
                        code: "invalid_argument",
                        target: None,
                        message: reason,
                        next_step: "Pass a valid instance name (letters, digits, '-' or '_'; not 'server').".to_owned(),
                    });
                }
                instance = Some(inst_val.to_owned());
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
        explicit_text,
        help_flag,
        version_flag,
        instance,
        on_device,
        positionals,
    })
}

fn handle_version(format: OutputFormat) -> HmResponse {
    let version = crate::runtime_meta::runtime_version();
    let channel = crate::runtime_meta::runtime_channel();
    let (epoch, tool_count, hash) = match crate::contract::identity() {
        Ok(c) => (c.epoch, c.tool_count, c.hash),
        Err(_) => (0, 0, String::new()),
    };
    let raw = json!({
        "ok": true,
        "runtime": "hm",
        "version": version,
        "channel": channel,
        "contract_epoch": epoch,
        "tool_count": tool_count,
        "state_schema": crate::state_store::SCHEMA_VERSION,
        "contract_hash": hash,
    });
    project_tool_response("version", None, raw, format)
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

    let (spec, subtopic) = match topic {
        [verb] => (find_spec(verb.as_str()), None),
        [ns, sub] if ns == "terminal" => (find_terminal_subverb_spec(sub.as_str()), None),
        [verb, sub] => {
            let allowed = match verb.as_str() {
                "file" => &["read", "write", "edit"][..],
                "agent" => &["dispatch", "inbox", "status", "ack", "reclaim"][..],
                "device" | "machine" => &["ls"][..],
                "permissions" => &["status", "verify"][..],
                _ => &[][..],
            };
            if allowed.contains(&sub.as_str()) {
                (find_spec(verb.as_str()), Some(sub.as_str()))
            } else {
                (None, None)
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

    let details = command_help_details(spec.name, subtopic);
    let options_json: Vec<Value> = details
        .options
        .iter()
        .map(|(flag, desc)| json!({ "flag": flag, "description": desc }))
        .collect();
    let examples_json: Vec<Value> = details.examples.iter().map(|e| json!(e)).collect();
    let notes_json: Vec<Value> = details.notes.iter().map(|n| json!(n)).collect();

    let raw = json!({
        "ok": true,
        "runtime": "hm",
        "message": format!("hm {}: {}", spec.usage, spec.summary),
        "data": {
            "command": spec.name,
            "subcommand": subtopic,
            "group": spec.group.id(),
            "group_title": spec.group.title(),
            "alias": spec.alias,
            "usage": format!("hm {}", spec.usage),
            "summary": spec.summary,
            "status": spec.status.as_str(),
            "mutating": spec.mutating,
            "allows_on_device": spec.allows_on_device,
            "options": options_json,
            "examples": examples_json,
            "notes": notes_json,
        },
    });
    project_tool_response("help", None, raw, format)
}

struct CommandHelpDetails {
    options: &'static [(&'static str, &'static str)],
    examples: &'static [&'static str],
    notes: &'static [&'static str],
}

fn command_help_details(verb: &str, _sub: Option<&str>) -> CommandHelpDetails {
    match verb {
        "run" => CommandHelpDetails {
            options: &[
                ("--cwd <path>", "Working directory for the new terminal"),
                (
                    "--endpoint <alias>",
                    "Explicit backend endpoint alias (core, tui, tmux, rex, pty)",
                ),
                ("--name <name>", "Optional terminal name (Core)"),
                ("--label <k=v>", "Optional Core label metadata (Core only)"),
                (
                    "--expected-generation <gen>",
                    "Guard against endpoint restart",
                ),
            ],
            examples: &[
                "hm run --cwd /tmp -- echo hello",
                "hm run --endpoint pty --cwd /tmp -- bash -lc 'ls'",
            ],
            notes: &["Records a durable creation receipt so subsequent send/keys/kill/rm succeed."],
        },
        "ls" => CommandHelpDetails {
            options: &[
                ("--all", "Include finished Core terminals"),
                ("--limit <n>", "Maximum terminals returned"),
                ("--endpoint <alias>", "Filter to one endpoint alias"),
            ],
            examples: &["hm ls", "hm ls --all --limit 20", "hm ls tui"],
            notes: &["Metadata only; never reads screen contents."],
        },
        "get" => CommandHelpDetails {
            options: &[
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Require matching endpoint generation",
                ),
            ],
            examples: &["hm get core:t7", "hm get tui:w1:p1"],
            notes: &["Returns canonical target, terminal_ref, and object_generation."],
        },
        "attach" => CommandHelpDetails {
            options: &[
                ("--observe", "Read-only observe mode (default)"),
                (
                    "--write",
                    "Interactive writer mode (receipt-owned Core terminals only)",
                ),
                ("--allow-submit", "Allow Enter/submit keys in writer mode"),
                (
                    "--allow-interrupt",
                    "Allow Ctrl+C/interrupt keys in writer mode",
                ),
                ("--history <n>", "Initial scrollback lines"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &[
                "hm attach core:t7",
                "hm attach core:t7 --write --allow-submit",
            ],
            notes: &["Supports Core terminals only (local or tailnet). Detach with Ctrl+\\."],
        },
        "read" => CommandHelpDetails {
            options: &[
                (
                    "--history",
                    "Read bounded scrollback instead of visible screen",
                ),
                ("--lines <n>", "Maximum lines to return"),
                ("--max-bytes <n>", "Maximum bytes to return"),
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm read core:t7", "hm read tui:w1:p1 --history --lines 100"],
            notes: &[],
        },
        "search" => CommandHelpDetails {
            options: &[
                ("--history", "Search bounded scrollback"),
                ("--case-sensitive", "Case-sensitive literal match"),
                ("--lines <n>", "Lines per pane to scan"),
                ("--max-bytes <n>", "Max bytes per pane"),
                ("--max-matches <n>", "Max matches to return"),
                ("--max-panes <n>", "Max panes to scan"),
            ],
            examples: &["hm search core \"error\"", "hm search tui:w1:p1 \"PASS\""],
            notes: &[],
        },
        "kill" | "rm" => CommandHelpDetails {
            options: &[
                ("--confirm", "Required confirmation flag"),
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm kill core:t7 --confirm", "hm rm core:t7 --confirm"],
            notes: &["Receipt-owned terminals only."],
        },
        "label" => CommandHelpDetails {
            options: &[
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm label core:t7 worker-a"],
            notes: &["Receipt-owned Core and tmux terminals."],
        },
        "send" => CommandHelpDetails {
            options: &[
                ("--if <idle|working>", "Require matching OSC 7501 status"),
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &[
                "hm send core:t7 \"cargo test\"",
                "hm send core:t7 \"ls\" --if idle",
            ],
            notes: &["Receipt-owned terminals only."],
        },
        "keys" => CommandHelpDetails {
            options: &[
                ("--allow-submit", "Required for Enter/Return/Ctrl+M/Ctrl+J"),
                (
                    "--allow-interrupt",
                    "Required for Ctrl+C/Ctrl+D/Ctrl+Z/Ctrl+\\",
                ),
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &[
                "hm keys core:t7 Enter --allow-submit",
                "hm keys core:t7 ctrl+c --allow-interrupt",
            ],
            notes: &[],
        },
        "interrupt" => CommandHelpDetails {
            options: &[
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm interrupt core:t7"],
            notes: &["Sends Ctrl+C through the explicit interrupt gate."],
        },
        "wait" => CommandHelpDetails {
            options: &[
                ("--for <text>", "Expected literal text (or --output <text>)"),
                ("--timeout-ms <ms>", "Wait budget (clamped to 20000ms)"),
                ("--history", "Check scrollback instead of visible screen"),
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm wait core:t7 --for \"PASS\" --timeout-ms 10000"],
            notes: &["Timeout returns ok:true with wait.outcome=checkpoint (exit 0)."],
        },
        "put" => CommandHelpDetails {
            options: &[
                ("--endpoint <alias>", "Disambiguate endpoint alias"),
                (
                    "--expected-generation <gen>",
                    "Pin expected terminal generation",
                ),
            ],
            examples: &["hm put core:t7 ./notes.txt"],
            notes: &["Validates source path against allowed workspace roots."],
        },
        "agent" => CommandHelpDetails {
            options: &[
                (
                    "--parent <target>",
                    "Parent terminal target (dispatch / inbox)",
                ),
                (
                    "--idempotency-key <key>",
                    "Stable idempotency key (dispatch)",
                ),
                ("--wait", "Wait for idle/done/blocked (dispatch)"),
                (
                    "--timeout-ms <ms>",
                    "Wait timeout clamped to 20000ms (dispatch)",
                ),
                ("--workspace-id <id>", "Filter inbox by workspace (inbox)"),
                (
                    "--include-acknowledged",
                    "Include acknowledged tasks (inbox)",
                ),
                ("--limit <1..=100>", "Max inbox entries (inbox)"),
                ("--task-id <id>", "Target task id (status/ack/reclaim)"),
            ],
            examples: &[
                "hm agent dispatch tui:w1:p2 \"fix tests\" --parent tui:w1:p1 --idempotency-key k1",
                "hm agent inbox --limit 10",
                "hm agent status task_123",
                "hm agent ack task_123",
            ],
            notes: &[],
        },
        "exec" => CommandHelpDetails {
            options: &[
                ("--cwd <path>", "Working directory inside allowed roots"),
                ("--timeout-ms <ms>", "Execution timeout (max 60000ms)"),
            ],
            examples: &["hm exec --cwd /tmp -- ls -la"],
            notes: &["Refuses macOS TCC protected roots pre-launch."],
        },
        "file" => CommandHelpDetails {
            options: &[
                ("--old <text>", "Exact old text (file edit)"),
                ("--new <text>", "Replacement text (file edit)"),
                (
                    "--idempotency-key <key>",
                    "Durable idempotency key (write/edit)",
                ),
                ("--confirm-dirty", "Allow write/edit on dirty git worktree"),
                ("--confirm-busy", "Allow write/edit while agent is working"),
            ],
            examples: &[
                "hm file read ./README.md",
                "printf 'hi\\n' | hm file write ./note.txt --idempotency-key w1",
                "hm file edit ./note.txt --old hi --new bye --idempotency-key e1",
            ],
            notes: &[],
        },
        "events" => CommandHelpDetails {
            options: &[
                ("--since <cursor>", "Resume from event cursor"),
                ("--limit <n>", "Max events returned"),
            ],
            examples: &["hm events --since 0 --limit 50"],
            notes: &[],
        },
        "version" => CommandHelpDetails {
            options: &[("--json", "Emit machine-readable version metadata")],
            examples: &["hm version", "hm --version"],
            notes: &[],
        },
        _ => CommandHelpDetails {
            options: &[("--json", "Emit machine-readable JSON output")],
            examples: &[],
            notes: &[],
        },
    }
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
                "message": "'hm terminal' requires a subcommand (run, ls, get, attach, read, search, kill, rm, label, send, keys, interrupt, wait, put, templates)",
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
            "attach" => none_disabled_core_admission(
                "attach",
                "herdr_mcp.terminal.attach",
                rest,
                crate::hm_attach::handle_attach(rest, on_device, format, ctx),
                ctx,
            ),
            "read" => handle_read(rest, on_device, format, ctx),
            "search" => handle_search(rest, on_device, format, ctx),
            "kill" => daily::handle_kill(rest, on_device, format, ctx),
            "rm" => daily::handle_rm(rest, on_device, format, ctx),
            "label" => daily::handle_label(rest, on_device, format, ctx),
            "interrupt" => none_disabled_core_admission(
                "interrupt",
                TERMINAL_KEYS_METHOD,
                rest,
                daily::handle_interrupt(rest, on_device, format, ctx),
                ctx,
            ),
            "send" => none_disabled_core_admission(
                "send",
                TERMINAL_SEND_METHOD,
                rest,
                handle_send(rest, on_device, format, ctx),
                ctx,
            ),
            "keys" => none_disabled_core_admission(
                "keys",
                TERMINAL_KEYS_METHOD,
                rest,
                handle_keys(rest, on_device, format, ctx),
                ctx,
            ),
            "wait" => daily::handle_wait(rest, on_device, format, ctx),
            "put" => none_disabled_core_admission(
                "put",
                crate::progressive_skills::TERMINAL_PUT_METHOD,
                rest,
                daily::handle_put(rest, on_device, format, ctx),
                ctx,
            ),
            "exec" => handle_exec(rest, on_device, format, ctx),
            "file" => daily::handle_file(spec, rest, on_device, format, ctx),
            "agent" => daily::handle_agent(spec, rest, on_device, format, ctx),
            "events" => daily::handle_events(rest, on_device, format, ctx),
            "schema" => handle_schema(rest, on_device, format, ctx),
            "device" => daily::handle_device(spec, rest, on_device, format, ctx),
            "status" => handle_status(rest, on_device, format, ctx),
            "doctor" => daily::handle_doctor(rest, on_device, format, ctx),
            "permissions" => daily::handle_permissions(spec, rest, on_device, format, ctx),
            "version" => {
                if let Some(unexpected) = rest.first() {
                    return usage_error_response(
                        "version",
                        on_device,
                        format!(
                            "unexpected argument '{}' for 'hm version'",
                            sanitize_for_message(unexpected)
                        ),
                        "Usage: hm version [--json]",
                        format,
                    );
                }
                handle_version(format)
            }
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
    if spec.name == "machine" {
        return dispatch_subcommand(spec, rest, &["ls"], on_device, format);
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
    let (message, next_step) = match herdr_mcp_only_next_step(name) {
        Some(invocation) => (
            format!(
                "command '{sanitized}' is not part of the hm surface; lifecycle and administrative commands stay on 'herdr-mcp'"
            ),
            format!("Run 'herdr-mcp {invocation}' instead, or run 'hm --help' to see hm commands."),
        ),
        None => (
            format!("unknown hm command '{sanitized}'"),
            "Run 'hm --help' to see available and planned commands.".to_owned(),
        ),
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
        "next_step": "Run against a local endpoint without '--on' or '<device>/'.",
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
        "pty" => ep != pty_terminal::ALIAS,
        "tmux" => {
            ep == CORE_BUILTIN_ALIAS
                || ep == TUI_BUILTIN_ALIAS
                || ep == pty_terminal::ALIAS
                || (!ctx.terminals.tmux.contains_key(ep) && ctx.terminals.rex.contains_key(ep))
        }
        "rex" => {
            ep == CORE_BUILTIN_ALIAS
                || ep == TUI_BUILTIN_ALIAS
                || ep == pty_terminal::ALIAS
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
        || parsed.local.starts_with(pty_terminal::REF_PREFIX)
    {
        return Ok(LocalSingleTarget::Ref { raw: parsed.local });
    }

    if parsed.local.starts_with("core:")
        || parsed.local.starts_with("tui:")
        || parsed.local.starts_with("tmux:")
        || parsed.local.starts_with("rex:")
        || parsed.local.starts_with("pty:")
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
        || raw.starts_with("pty:")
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
                return handle_remote_ls(
                    &resolved,
                    None,
                    show_all,
                    limit,
                    &resolved.normalized_device,
                    format,
                    ctx,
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
                    return handle_remote_ls(
                        &resolved, None, show_all, limit, &canonical, format, ctx,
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
                return handle_remote_ls(
                    &resolved,
                    Some(local_sel),
                    show_all,
                    limit,
                    &canonical,
                    format,
                    ctx,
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
                return handle_remote_ls(
                    &resolved,
                    Some(local_sel),
                    show_all,
                    limit,
                    &canonical,
                    format,
                    ctx,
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
        return usage_error_response(
            "get",
            on_device,
            "'hm get' requires a terminal target",
            "Usage: hm get <target> (e.g. 'hm get t7', 'hm get tui:w1:p1', 'hm get <device>/t7', 'hm --on <device> get t7')",
            format,
        );
    };

    let target = match parse_single_target_maybe_remote(
        "get",
        &raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(SingleTargetDispatch::Local(target)) => target,
        Ok(SingleTargetDispatch::Remote(remote)) => {
            return handle_remote_get(
                &remote,
                endpoint_flag.as_deref(),
                expected_generation.as_deref(),
                format,
                ctx,
            );
        }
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
    let params = Value::Object(params);

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
        && !pty_terminal::selected(&params)
        && let Err(err) = runtime_adapter::none_terminal_endpoint_admission(
            &ctx.terminals,
            TERMINAL_GET_METHOD,
            &params,
        )
    {
        return project_tool_response("get", Some(target.raw()), err, format);
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let raw = terminal_router::terminal_readonly_get_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &params,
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
        return usage_error_response(
            "read",
            on_device,
            "'hm read' requires a terminal target",
            "Usage: hm read <target> [--history] (e.g. 'hm read t7', 'hm read <device>/t7', 'hm --on <device> read t7')",
            format,
        );
    };

    let target = match parse_single_target_maybe_remote(
        "read",
        &raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(SingleTargetDispatch::Local(target)) => target,
        Ok(SingleTargetDispatch::Remote(remote)) => {
            return handle_remote_read(
                &remote,
                endpoint_flag.as_deref(),
                history,
                lines,
                max_bytes,
                expected_generation.as_deref(),
                format,
                ctx,
            );
        }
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
    let params = Value::Object(params);

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
        && !pty_terminal::selected(&params)
        && let Err(err) = runtime_adapter::none_terminal_endpoint_admission(
            &ctx.terminals,
            TERMINAL_READ_METHOD,
            &params,
        )
    {
        return project_tool_response("read", Some(target.raw()), err, format);
    }

    let deadline = Instant::now() + TERMINAL_OVERALL_DEADLINE;
    let mut raw = terminal_router::terminal_readonly_read_for_cli(
        &ctx.terminals,
        &ctx.core_config,
        &ctx.tui_config,
        &params,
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
            return usage_error_response(
                "search",
                on_device,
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

/// Collects `hello.methods` from a `herdr_methods` payload and determines
/// whether the evidence is unfiltered and complete for `core_endpoint_capabilities_json`.
fn collect_core_schema_hello_methods(raw: &mut Value, query_str: &str) -> (BTreeSet<String>, bool) {
    let mut complete_evidence = query_str.is_empty()
        && raw.get("truncated").and_then(Value::as_bool) != Some(true)
        && raw.get("incomplete").and_then(Value::as_bool) != Some(true)
        && raw
            .get("query")
            .is_none_or(|v| v.is_null() || v.as_str().is_some_and(str::is_empty));
    let expected_count = raw.get("count").map(Value::as_u64);
    let mut hello_methods = BTreeSet::new();

    if let Some(methods) = raw.get_mut("methods").and_then(Value::as_array_mut) {
        if let Some(count_opt) = expected_count
            && count_opt != Some(methods.len() as u64)
        {
            complete_evidence = false;
        }
        for entry in methods.iter_mut() {
            if !entry.is_object() {
                complete_evidence = false;
                continue;
            }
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
            let is_core_route = entry.get("route").and_then(Value::as_str) == Some("herdr_core");
            if source == "herdr_core_hello" {
                if method_name.trim().is_empty() {
                    complete_evidence = false;
                } else {
                    hello_methods.insert(method_name);
                }
                if entry.get("forwardable").and_then(Value::as_bool) == Some(false)
                    && let Some(obj) = entry.as_object_mut()
                {
                    obj.insert(
                        "refusal_reason".to_owned(),
                        json!("not on herdr_call read-only forwarding allowlist"),
                    );
                }
            } else {
                if is_core_route {
                    complete_evidence = false;
                }
                if let Some((capability, reason)) =
                    runtime_adapter::herdr_core_local_method_refusal(&method_name)
                    && let Some(obj) = entry.as_object_mut()
                {
                    obj.insert("status".to_owned(), json!("unsupported"));
                    obj.insert("required_capability".to_owned(), json!(capability));
                    obj.insert("refusal_reason".to_owned(), json!(reason));
                }
            }
        }
    } else {
        complete_evidence = false;
    }

    if hello_methods.is_empty() {
        complete_evidence = false;
    }

    (hello_methods, complete_evidence)
}

/// `hm schema [query]`
///
/// Reuses `runtime_adapter::herdr_core_methods`, `RuntimeCapabilities::from_herdr_core_methods`,
/// `runtime_adapter::herdr_core_local_method_refusal`, and `terminal_router::core_endpoint_capabilities_json`
/// to return an admitted backend projection (never blindly mirroring `hello.methods`).
fn handle_schema(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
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
                    on_device,
                    "duplicate query argument for 'hm schema'",
                    "Usage: hm schema [query]",
                    format,
                );
            }
            let Some(val) = rest.get(index + 1) else {
                return usage_error_response(
                    "schema",
                    on_device,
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
                    on_device,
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
                on_device,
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
                on_device,
                "too many positional arguments for 'hm schema'",
                "Usage: hm schema [query]",
                format,
            );
        }
        query = Some(arg.to_owned());
        index += 1;
    }

    if let Some(dev) = on_device {
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return handle_remote_schema(&resolved, query.as_deref().unwrap_or(""), format, ctx);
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
    let (hello_methods, has_complete_hello_methods) =
        collect_core_schema_hello_methods(&mut raw, query_str);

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
            terminal_router::core_endpoint_capabilities_json(
                !mutation::readonly_mode(),
                has_complete_hello_methods.then_some(&hello_methods),
            ),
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
    if let Some(unexpected) = rest.first() {
        return usage_error_response(
            "status",
            on_device,
            format!(
                "unexpected argument '{}' for 'hm status'",
                sanitize_for_message(unexpected)
            ),
            "Usage: hm status [--json]",
            format,
        );
    }
    if let Some(dev) = on_device {
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return handle_remote_status(&resolved, format, ctx);
    }
    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::Tui)
    {
        return daily::handle_local_tui_status(format, ctx);
    }

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
    {
        return daily::handle_local_none_status(format, ctx);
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
    daily::enrich_local_core_status_fields(&mut raw, ctx);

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
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|msg| !msg.trim().is_empty());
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
        | "ambiguous_backend"
        | "ambiguous_machine"
        | "ambiguous_endpoint"
        | "ambiguous_target"
        | "cross_plane_target_refused"
        | "schema_error" => exit_code::USAGE,

        // 3: permission, safety gate, backend capability, or confirmation missing
        "unsupported"
        | "runtime_capability_unsupported"
        | "capability_unsupported"
        | "capability_unavailable"
        | "pty_unsupported_platform"
        | "write_opt_in_required"
        | "edge_credential_unsupported"
        | "cross_device_grant_disabled"
        | "automation_device_scope_violation"
        | "device_principal_denied"
        | "device_revoked"
        | "device_suspended"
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
        | "core_template_argv_unsupported"
        | "none_protected_root_exec_unsupported"
        | "protected_root_authorization_required"
        | "macos_tcc_authorization_required"
        | "macos_tcc_access_blocked"
        | "protected_path"
        | "secret_path"
        | "secret_path_denied"
        | "outside_managed_roots"
        | "path_outside_allowed_roots"
        | "symlink_escape"
        | "symlink_not_allowed"
        | "path_escape_refused"
        | "insecure_permissions"
        | "tmux_hooks_present"
        | "tmux_hook_check_failed"
        | "operational_root_mutation_unsupported"
        | "agent_working"
        | "file_dirty_confirmation_required"
        | "single_writer_lease_conflict"
        | "task_blocked_on_gate"
        | "gate_resolution_requires_human"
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
        | "tmux_timeout"
        | "rex_timeout"
        | "pty_timeout"
        | "request_timeout"
        | "remote_tui_timeout"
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
        | "device_inventory_unavailable"
        | "invalid_runtime_response" => exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,

        // 5: local CLI/runtime config or active-runtime ownership unavailable
        "invalid_runtime_backend"
        | "invalid_workspace_roots"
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
        | "tui_unconfigured"
        | "endpoint_not_registered"
        | "herdr_cli_unavailable"
        | "hc_machine_unreachable"
        | "hc_machine_not_connected"
        | "remote_tui_unreachable"
        | "rex_unreachable"
        | "tmux_unreachable"
        | "runtime_backend_drift"
        | "tmux_not_installed"
        | "pty_unavailable"
        | "terminal_runtime_not_configured"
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
    match code {
        "cross_device_grant_disabled" => {
            "Edge cross-device read grant is disabled (CROSS_DEVICE_GRANT_ENABLED is not enabled); request was not delivered and local fallback is forbidden".to_owned()
        }
        "automation_device_scope_violation" => {
            "Edge rejected cross-device routing for this device credential (automation_device_scope_violation); request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_principal_denied" => {
            "Edge denied this device credential for the requested operation; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_not_routable"
        | "target_device_not_routable"
        | "automation_device_not_routable"
        | "target_not_routable" => {
            "target device is not routable on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_revoked" => {
            "target device is revoked on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_suspended" => {
            "target device is suspended on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_paused" => {
            "target device scheduling is paused on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_unavailable" => {
            "target device is unavailable on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_offline" | "workstation_offline" => {
            "target device is offline on Edge; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_not_found" => {
            "target device was not found in the Edge device directory; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_ambiguous" => {
            "target device selector is ambiguous in the Edge device directory; request was not delivered and local fallback is forbidden".to_owned()
        }
        "device_ref_conflict" => {
            "target device selector conflicts with an opaque device reference; request was not delivered and local fallback is forbidden".to_owned()
        }
        _ => format!("operation failed with code '{code}'"),
    }
}

fn default_next_step(code: &str, delivery_state: Option<&str>) -> String {
    if delivery_state.is_some_and(is_unknown_delivery_state) {
        return "Delivery state is unknown; do not blindly retry this write. Inspect target state first and reuse the same idempotency key only if confirmed not applied.".to_owned();
    }
    match code {
        "unsupported" | "runtime_capability_unsupported" | "capability_unsupported" => {
            "This operation is not supported by the current runtime or backend; no fallback was attempted. Run 'hm --help' or 'hm doctor' to inspect supported capabilities.".to_owned()
        }
        "edge_credential_unsupported" => {
            "Enroll this device with 'herdr-mcp worker connect' (or restore its Edge device credential) to run cross-device operations; local fallback is forbidden.".to_owned()
        }
        "cross_device_grant_disabled" => {
            "Cross-device grants are disabled on the configured Edge deployment; enable CROSS_DEVICE_GRANT_ENABLED or run on the target device directly.".to_owned()
        }
        "automation_device_scope_violation" => {
            "This Edge credential is not permitted to perform the requested cross-device operation; verify CROSS_DEVICE_GRANT_ENABLED and same-owner cross-device grants on Edge; local fallback is forbidden.".to_owned()
        }
        "local_loopback_required" => {
            "The target runtime currently restricts this terminal operation to local loopback callers; no fallback was attempted.".to_owned()
        }
        "device_principal_denied" => {
            "This device credential is not authorized for the requested Edge operation; local fallback is forbidden.".to_owned()
        }
        "device_not_routable"
        | "target_device_not_routable"
        | "automation_device_not_routable"
        | "target_not_routable"
        | "workstation_offline" => {
            "Verify the target device is active, enabled, and online in 'hm device ls' before retrying; local fallback is forbidden.".to_owned()
        }
        "device_not_found" => {
            "Run 'hm device ls' to inspect enrolled herdr-mcp devices (only enrolled devices are valid targets; local fallback is forbidden).".to_owned()
        }
        "device_ambiguous" => {
            "Disambiguate the target using its canonical 'dev_...' device_id from 'hm device ls'.".to_owned()
        }
        "device_offline" | "device_paused" | "device_unavailable" => {
            "Verify the target device's herdr-mcp Link is online and enabled before retrying; local fallback is forbidden.".to_owned()
        }
        "device_revoked" | "device_suspended" => {
            "Target device authorization is revoked or suspended; inspect 'hm device ls' before re-enrolling.".to_owned()
        }
        "device_ref_conflict" => {
            "Pass a target or opaque reference belonging to the selected device; never mix refs across devices.".to_owned()
        }
        "device_inventory_unavailable" => {
            "Check Edge connectivity and device credentials, then retry; local fallback is forbidden.".to_owned()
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
        "core_template_argv_unsupported" => {
            "'hm run' runs executables, not herdr-core templates. Launch templates with 'herdr-mcp agent dispatch --spawn-kind core:<template> ...', or pass the executable's absolute path.".to_owned()
        }
        "protected_root_authorization_required" => {
            crate::tcc_auth::TCC_GRANT_NEXT_STEP.to_owned()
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
        "ambiguous_endpoint" | "ambiguous_target" => {
            "Disambiguate the endpoint with '--endpoint <alias>' or pass an opaque terminal_ref from 'hm ls'.".to_owned()
        }
        "endpoint_not_registered" => {
            "Verify the endpoint alias in config.json or run 'hm ls' / 'herdr-mcp doctor' to inspect registered endpoints.".to_owned()
        }
        "terminal_not_found" => {
            "Run 'hm ls' to verify the target terminal still exists and pass its current target or terminal_ref.".to_owned()
        }
        "tmux_not_installed" => {
            "Install tmux on the target host or target another configured terminal backend (Core/TUI/PTY).".to_owned()
        }
        "tmux_hooks_present" | "tmux_hook_check_failed" => {
            "Inspect or remove unexpected tmux hooks on the target session before retrying.".to_owned()
        }
        "pty_unavailable" => {
            "Check PTY support on this host or target another configured terminal backend.".to_owned()
        }
        "outside_managed_roots" | "path_outside_allowed_roots" => {
            "Pass a path inside an allowed workspace root configured for this workstation.".to_owned()
        }
        "symlink_escape" | "symlink_not_allowed" | "path_escape_refused" => {
            "Pass a direct non-escaping path inside the allowed workspace root.".to_owned()
        }
        "secret_path_denied" => {
            "Secret and credential files are blocked; target a non-secret workspace file instead.".to_owned()
        }
        "insecure_permissions" => {
            "Fix file/socket ownership and permissions (mode 0600/0700) before retrying.".to_owned()
        }
        "file_dirty_confirmation_required" => {
            "Inspect git status in the workspace and re-run with '--confirm-dirty' if overwriting dirty changes is intended.".to_owned()
        }
        "agent_working" => {
            "Wait for the active agent to finish or pass '--confirm-busy' if modifying a busy workspace is intended.".to_owned()
        }
        "single_writer_lease_conflict" => {
            "Another writer holds the lease; wait for it to release or re-check target state with 'hm get <target>'.".to_owned()
        }
        "tcc_denied" | "tcc_unverified" | "macos_tcc_authorization_required" => {
            "Run 'herdr-mcp permissions grant' on the target Mac, then re-run 'hm permissions verify'.".to_owned()
        }
        "service_unavailable" => {
            "Run 'herdr-mcp status' or 'herdr-mcp service start' to verify the local runtime service.".to_owned()
        }
        "config_invalid" => {
            "Run 'herdr-mcp doctor' to inspect local configuration errors.".to_owned()
        }
        "runtime_backend_drift" => {
            "Run 'herdr-mcp service restart' so the running service admits the current runtime.backend configuration.".to_owned()
        }
        "idempotency_in_flight" => {
            "An identical request with this idempotency key is still in flight; wait briefly and inspect target state before retrying.".to_owned()
        }
        "transport_interrupted" => {
            "Transport was interrupted; inspect target state with 'hm ls' or 'hm get <target>' before deciding whether to retry.".to_owned()
        }
        "invalid_target" => {
            "Use a local target like 't7', 'core:t7', 'tui:w1:p1', or '<device>/<target>' (or '--on <device> <target>').".to_owned()
        }
        "invalid_runtime_backend" | "runtime_unavailable" | "active_runtime_unavailable" => {
            "Run 'herdr-mcp doctor' to inspect active runtime ownership and backend configuration.".to_owned()
        }
        "terminal_runtime_not_configured" => {
            "Configure 'runtime.backend' (e.g. 'herdr-core' or 'tui') or register a tmux/rex endpoint, start Herdr, and retry.".to_owned()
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
            let cmd_name = payload.get("command").and_then(Value::as_str);
            let is_doctor_snapshot =
                cmd_name == Some("doctor") && payload.pointer("/data/runtime_backend").is_some();
            if payload.get("ok").and_then(Value::as_bool) == Some(true) || is_doctor_snapshot {
                let text = match cmd_name {
                    Some("help") => render_help_text(payload),
                    Some("version") => render_version_text(payload),
                    Some("ls") => render_ls_text(payload),
                    Some("get") => render_get_text(payload),
                    Some("read") => render_read_text(payload),
                    Some("search") => render_search_text(payload),
                    Some("schema") => render_schema_text(payload),
                    Some("status") => render_status_text(payload),
                    Some(cmd @ ("run" | "send" | "keys")) => {
                        let mut out = render_write_status_header(payload);
                        match cmd {
                            "run" => render_run_text(payload, &mut out),
                            "send" => render_send_text(payload, &mut out),
                            "keys" => render_keys_text(payload, &mut out),
                            _ => {}
                        }
                        out
                    }
                    Some("exec") => render_exec_text(payload),
                    other => other
                        .and_then(|cmd| daily::render_text(cmd, payload))
                        .unwrap_or_else(|| {
                            let mut out = String::new();
                            if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                                out.push_str(msg);
                                out.push('\n');
                            }
                            out
                        }),
                };
                (text, String::new())
            } else {
                (String::new(), render_error_text(payload))
            }
        }
    }
}

fn render_version_text(payload: &Value) -> String {
    let data = payload.get("data").and_then(Value::as_object);
    let version = data
        .and_then(|d| d.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let epoch = data
        .and_then(|d| d.get("contract_epoch"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tools = data
        .and_then(|d| d.get("tool_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    format!("hm {version} (herdr-mcp {version}, contract epoch {epoch}, {tools} tools)\n")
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
    if let Some(next) = payload.get("next_step") {
        match next {
            Value::String(step) => out.push_str(&format!("  next: {step}\n")),
            Value::Object(map) => {
                if let Some(cmd) = map.get("command").and_then(Value::as_str) {
                    out.push_str(&format!("  next: {cmd}\n"));
                } else if let Some(msg) = map
                    .get("message")
                    .or_else(|| map.get("action"))
                    .and_then(Value::as_str)
                {
                    out.push_str(&format!("  next: {msg}\n"));
                } else if let Ok(compact) = serde_json::to_string(next) {
                    out.push_str(&format!("  next: {compact}\n"));
                }
            }
            _ => {}
        }
    }
    let mut ctx_parts = Vec::new();
    if let Some(command) = payload.get("command").and_then(Value::as_str) {
        ctx_parts.push(format!("command={command}"));
    }
    if let Some(target) = payload.get("target").and_then(Value::as_str) {
        ctx_parts.push(format!("target={target}"));
    }
    if let Some(runtime) = payload.get("runtime").and_then(Value::as_str) {
        ctx_parts.push(format!("runtime={runtime}"));
    }
    if let Some(delivery) = payload.get("delivery_state").and_then(Value::as_str) {
        if is_unknown_delivery_state(delivery) {
            ctx_parts.push(format!(
                "delivery_state: {delivery} (retryable=false, fallback_allowed=false)"
            ));
        } else {
            ctx_parts.push(format!("delivery_state: {delivery}"));
        }
    }
    if !ctx_parts.is_empty() {
        out.push_str(&format!("  ctx: {}\n", ctx_parts.join(" ")));
    }
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("  {device_line}\n"));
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
                    "flag": "--text / --format text|json",
                    "description": "Force text or JSON output even when piped",
                },
                {
                    "flag": "--on <device>",
                    "description": "Target an enrolled herdr-mcp device (cannot be combined with <device>/<target>)",
                },
                {
                    "flag": "-i, --instance <name>",
                    "description": "Select a named herdr-mcp instance",
                },
                {
                    "flag": "-V, --version",
                    "description": "Print hm/herdr-mcp runtime version and contract",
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
        if let Some(options) = data.get("options").and_then(Value::as_array)
            && !options.is_empty()
        {
            out.push_str("\nOptions:\n");
            for opt in options {
                let flag = opt.get("flag").and_then(Value::as_str).unwrap_or("");
                let desc = opt.get("description").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("  {flag:<26} {desc}\n"));
            }
        }
        if let Some(examples) = data.get("examples").and_then(Value::as_array)
            && !examples.is_empty()
        {
            out.push_str("\nExamples:\n");
            for ex in examples {
                if let Some(line) = ex.as_str() {
                    out.push_str(&format!("  {line}\n"));
                }
            }
        }
        if let Some(notes) = data.get("notes").and_then(Value::as_array)
            && !notes.is_empty()
        {
            out.push_str("\nNotes:\n");
            for note in notes {
                if let Some(line) = note.as_str() {
                    out.push_str(&format!("  - {line}\n"));
                }
            }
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

    // Fixed usage column: most usages fit; longer ones put the summary on the
    // next line indented to the same column. Never truncate or probe COLUMNS.
    const USAGE_COL: usize = 32;
    let summary_indent = " ".repeat(2 + USAGE_COL + 1);
    for group in CommandGroupId::ALL {
        out.push_str(group.title());
        out.push('\n');
        for spec in COMMAND_CATALOG.iter().filter(|spec| spec.group == group) {
            let tag = match spec.status {
                CommandStatus::Implemented => "",
                CommandStatus::Planned => " [planned]",
            };
            if spec.usage.chars().count() <= USAGE_COL {
                out.push_str(&format!(
                    "  {:<width$} {}{tag}\n",
                    spec.usage,
                    spec.summary,
                    width = USAGE_COL
                ));
            } else {
                out.push_str(&format!("  {}\n", spec.usage));
                out.push_str(&format!("{summary_indent}{}{tag}\n", spec.summary));
            }
        }
        out.push('\n');
    }

    out.push_str(
        "Targets: t7, core:t7, tui:<w>:<p>, tmux:<target>, rex:<block>, pty:<id>, *_ref_v1|..., <device>/<target>, or --on <device> <target>.\n",
    );
    out.push_str("Options: --json, --text, --format text|json, --on <device>, -i/--instance <name>, -V/--version, -h/--help.\n");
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
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("{device_line}\n"));
    }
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
        let multi = endpoints.len() > 1;
        if multi {
            out.push_str(&format!(
                "  {:<22}  {:<10}  {:<10}  {:<28}  {}\n",
                "TARGET", "ENDPOINT", "STATE", "CWD", "TITLE"
            ));
        } else {
            out.push_str(&format!(
                "  {:<22}  {:<10}  {:<28}  {}\n",
                "TARGET", "STATE", "CWD", "TITLE"
            ));
        }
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
            if multi {
                out.push_str(&format!(
                    "  {target:<22}  {backend:<10}  {state:<10}  {cwd:<28}  {title}\n"
                ));
            } else {
                out.push_str(&format!(
                    "  {target:<22}  {state:<10}  {cwd:<28}  {title}\n"
                ));
            }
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
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("{device_line}\n"));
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

    let req_suffix = if requested != canonical {
        format!(" requested={requested}")
    } else {
        String::new()
    };
    let mut out = format!("# {canonical} ({status} · {lines} lines, {bytes} B){req_suffix}\n");
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("# {device_line}\n"));
    }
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
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("{device_line}\n"));
    }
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
    let link_health = data
        .and_then(|d| d.get("link_health"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let tcc_status = data
        .and_then(|d| d.get("tcc_status"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let tcc_verified = data
        .and_then(|d| d.get("tcc_verified"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let drifted = data
        .and_then(|d| d.get("core_identity_drift"))
        .and_then(|c| c.get("drifted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ready = data
        .and_then(|d| d.get("ready"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tui_status = data
        .and_then(|d| d.get("tui_status"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let mut reasons = Vec::new();
    if drifted {
        reasons.push("drift");
    }
    if runtime == "tui" && tui_status != "reachable" {
        reasons.push("tui_unreachable");
    }
    if runtime == "none" {
        reasons.push("terminal_not_configured");
    }
    if !tcc_verified && tcc_status != "granted" && tcc_status != "not_applicable" {
        reasons.push("tcc_unverified");
    }
    if link_health != "healthy" {
        reasons.push("link_not_healthy");
    }

    let mut out = if ready {
        "Ready:   yes\n".to_owned()
    } else if reasons.is_empty() {
        "Ready:   no\n".to_owned()
    } else {
        format!("Ready:   no ({})\n", reasons.join(", "))
    };
    if let Some(device_line) = format_remote_device_text_line(payload) {
        out.push_str(&format!("Device:  {device_line}\n"));
    }

    match runtime {
        "tui" => {
            let ver = data
                .and_then(|d| d.get("tui_version"))
                .and_then(Value::as_str)
                .map(|v| format!(", v{v}"))
                .unwrap_or_default();
            out.push_str(&format!("Runtime: tui ({tui_status}{ver})\n"));
        }
        "none" => {
            let term = data
                .and_then(|d| d.get("terminal"))
                .and_then(Value::as_str)
                .unwrap_or("not_configured");
            out.push_str(&format!("Runtime: none (terminal={term})\n"));
        }
        _ => {
            let version = data
                .and_then(|d| d.get("core"))
                .and_then(|c| c.get("version"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let live = data
                .and_then(|d| d.get("live_terminals"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let finished = data
                .and_then(|d| d.get("finished_terminals"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            out.push_str(&format!(
                "Runtime: herdr-core {version} (live={live}, finished={finished})\n"
            ));
            out.push_str(&format!("Endpoint: {endpoint_id} (gen={endpoint_gen})\n"));
        }
    }
    if drifted {
        out.push_str("Drift:   drifted\n");
    }
    out.push_str(&format!("TCC:     {tcc_status}\n"));
    out.push_str(&format!("Link:    {link_health}\n"));
    if !ready {
        let next = if drifted {
            "herdr-mcp service restart"
        } else if !tcc_verified && tcc_status != "granted" && tcc_status != "not_applicable" {
            "herdr-mcp permissions grant"
        } else if runtime == "tui" && tui_status != "reachable" {
            "Start Herdr TUI or run 'herdr-mcp doctor'"
        } else if runtime == "none" {
            "Configure runtime.backend or register a tmux/rex endpoint"
        } else if link_health != "healthy" {
            "herdr-mcp link status"
        } else {
            "herdr-mcp doctor"
        };
        out.push_str(&format!("Next:    {next}\n"));
    }
    out
}

// ---------------------------------------------------------------------------
// H1-3: Local Core write verbs (`run`, `send`, `keys`), `exec`, and text renderers
// ---------------------------------------------------------------------------

const HM_EXEC_MAX_TIMEOUT_MS: u64 = 60_000;

/// Parse a `--flag <value>` or `--flag=<value>` option, advancing `index`.
/// Returns `Ok(None)` if `rest[*index]` does not match any flag in `names`.
#[allow(clippy::too_many_arguments)]
fn match_value_flag<'a>(
    rest: &'a [String],
    index: &mut usize,
    names: &[&str],
    already_set: bool,
    command: &str,
    on_device: Option<&str>,
    missing_msg: &str,
    usage: &str,
    format: OutputFormat,
) -> Result<Option<&'a str>, HmResponse> {
    let arg = rest[*index].as_str();
    let Some((matched, inline)) = names.iter().find_map(|&name| {
        if arg == name {
            Some((name, None))
        } else {
            arg.strip_prefix(name)
                .and_then(|tail| tail.strip_prefix('='))
                .map(|val| (name, Some(val)))
        }
    }) else {
        return Ok(None);
    };
    if already_set {
        return Err(usage_error_response(
            command,
            on_device,
            format!("duplicate '{matched}' flag"),
            format!("Pass '{matched}' at most once."),
            format,
        ));
    }
    match inline {
        Some(val) => {
            *index += 1;
            Ok(Some(val))
        }
        None => {
            let Some(val) = rest.get(*index + 1) else {
                return Err(usage_error_response(
                    command,
                    on_device,
                    missing_msg,
                    usage,
                    format,
                ));
            };
            *index += 2;
            Ok(Some(val.as_str()))
        }
    }
}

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

/// Re-project the one `endpoint_not_registered` shape that a disabled Core
/// endpoint produces under `RuntimeBackend::None`. The verb has already parsed
/// arguments and applied its readonly guard, so argument/readonly errors are
/// returned unchanged. This is the shared none-admission rule for the local
/// Core verbs whose handlers live outside `parse_write_prelude`; registered
/// tmux/rex endpoints never surface as a disabled Core endpoint here.
fn none_disabled_core_admission(
    verb: &str,
    method: &str,
    rest: &[String],
    resp: HmResponse,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    if resp.payload["code"] != json!("endpoint_not_registered")
        || !ctx
            .backend_selection
            .as_ref()
            .is_some_and(|sel| sel.backend == RuntimeBackend::None)
    {
        return resp;
    }
    let target = resp.payload["target"].as_str();
    if verb == "attach"
        && rest.iter().any(|arg| arg == "--write")
        && let Err(read_only) = check_readonly_for_hm(
            verb,
            target,
            "herdr_mcp.terminal.attach",
            "core",
            resp.format,
        )
    {
        return read_only;
    }
    let admission_params = match target {
        Some(target) => json!({ "target": target }),
        None => json!({ "backend_instance": CORE_BUILTIN_ALIAS }),
    };
    match runtime_adapter::none_terminal_endpoint_admission(
        &ctx.terminals,
        method,
        &admission_params,
    ) {
        Err(err) => project_tool_response(verb, target, err, resp.format),
        Ok(()) => resp,
    }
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

fn should_route_terminal_write_via_router(params: &Value, ctx: &HmLocalCoreContext) -> bool {
    ctx.admitted_config.is_some() || pty_terminal::selected(params)
}

fn dispatch_terminal_write_via_router(
    method: &str,
    params: &Value,
    ctx: &HmLocalCoreContext,
) -> Value {
    let backend = ctx.backend_selection.as_ref().map(|sel| sel.backend);
    terminal_router::terminal_namespace_call_for_caller_with_backend(
        ctx.admitted_config.as_ref(),
        backend,
        method,
        params,
        false,
    )
}

/// `hm run [--cwd <path>] [--endpoint <alias>] [--name <name>] [--label k=v]... [--expected-generation <gen>] -- <cmd...>`
/// / `hm terminal run ...`
fn handle_run(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    const USAGE: &str = "Usage: hm run [--cwd <path>] [--name <name>] [--label k=v] -- <cmd...>";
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
        if arg == "--" {
            saw_double_dash = true;
            argv.extend(rest[index + 1..].iter().cloned());
            break;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--cwd"],
            cwd_flag.is_some(),
            "run",
            on_device,
            "'--cwd' requires an absolute directory path",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
            cwd_flag = Some(val.to_owned());
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--endpoint"],
            endpoint_flag.is_some(),
            "run",
            on_device,
            "'--endpoint' requires an endpoint alias",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
            match parse_endpoint_flag("run", val, format) {
                Ok(parsed) => endpoint_flag = Some(parsed),
                Err(resp) => return resp,
            }
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--name"],
            name_flag.is_some(),
            "run",
            on_device,
            "'--name' requires a terminal name",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
            name_flag = Some(val.to_owned());
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--label"],
            false,
            "run",
            on_device,
            "'--label' requires a 'key=value' entry",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--expected-generation"],
            expected_generation.is_some(),
            "run",
            on_device,
            "'--expected-generation' requires a value",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
            match parse_expected_generation_flag("run", val, format) {
                Ok(parsed) => expected_generation = Some(parsed),
                Err(resp) => return resp,
            }
            continue;
        }
        match arg {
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
                    USAGE,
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
                    USAGE,
                    format,
                );
            }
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

    if argv.is_empty() {
        return usage_error_response(
            "run",
            on_device.or(Some(CORE_BUILTIN_ALIAS)),
            "'hm run' requires a command after '--'",
            USAGE,
            format,
        );
    }
    if let Some(dev) = on_device {
        let resolved = ResolvedDeviceSelector::resolve(dev, DeviceSelectorSource::FlagOn);
        return handle_remote_run(
            &resolved,
            &argv,
            cwd_flag.as_deref(),
            endpoint_flag.as_deref(),
            name_flag.as_deref(),
            &labels,
            expected_generation.as_deref(),
            format,
            ctx,
        );
    }
    if ctx.admitted_config.is_some() || endpoint_flag.as_deref() == Some(pty_terminal::ALIAS) {
        let cwd = match cwd_flag {
            Some(raw) => raw,
            None => match std::env::current_dir() {
                Ok(dir) => dir.to_string_lossy().into_owned(),
                Err(error) => {
                    return usage_error_response(
                        "run",
                        endpoint_flag.as_deref(),
                        format!("cannot determine current working directory: {error}"),
                        "Pass an explicit absolute directory via '--cwd <path>'.",
                        format,
                    );
                }
            },
        };
        let mut params = Map::new();
        params.insert("argv".to_owned(), json!(argv));
        params.insert("cwd".to_owned(), json!(cwd));
        if let Some(ep) = endpoint_flag.as_deref() {
            params.insert("backend_instance".to_owned(), json!(ep));
        }
        if let Some(name) = name_flag {
            params.insert("name".to_owned(), json!(name));
        }
        if !labels.is_empty() {
            let is_core_endpoint = match endpoint_flag.as_deref() {
                Some(ep) => ep == CORE_BUILTIN_ALIAS,
                None => ctx
                    .backend_selection
                    .as_ref()
                    .is_some_and(|sel| sel.backend == RuntimeBackend::HerdrCore),
            };
            if !is_core_endpoint {
                return project_tool_response(
                    "run",
                    endpoint_flag.as_deref(),
                    json!({
                        "ok": false,
                        "code": "unsupported",
                        "runtime": "hm",
                        "delivery_state": "not_delivered",
                        "retryable": false,
                        "fallback_allowed": false,
                        "message": "'hm run --label' is supported only on Herdr Core endpoints",
                        "next_step": "Omit '--label' when creating non-Core terminals, then set a label with 'hm label <target> <label>'.",
                    }),
                    format,
                );
            }
            let label_map: Map<String, Value> = labels
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            params.insert("labels".to_owned(), Value::Object(label_map));
        }
        if let Some(expected) = expected_generation {
            params.insert("expected_generation".to_owned(), json!(expected));
        }
        let raw =
            dispatch_terminal_write_via_router(TERMINAL_RUN_METHOD, &Value::Object(params), ctx);
        let sanitized = sanitize_context_sockets(raw, ctx);
        let fallback_target = if sanitized.get("target").is_some() {
            None
        } else {
            endpoint_flag.as_deref()
        };
        return project_tool_response("run", fallback_target, sanitized, format);
    }

    if ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None)
    {
        let target_alias = endpoint_flag.as_deref().unwrap_or(CORE_BUILTIN_ALIAS);
        let admission_params = json!({ "backend_instance": target_alias });
        if let Err(err) = runtime_adapter::none_terminal_endpoint_admission(
            &ctx.terminals,
            TERMINAL_RUN_METHOD,
            &admission_params,
        ) {
            return project_tool_response("run", Some(target_alias), err, format);
        }
    }
    if let Some(ep) = endpoint_flag.as_deref()
        && ep != CORE_BUILTIN_ALIAS
    {
        return local_write_unsupported_response("run", Some(ep), ep, format);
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
        let label_map: Map<String, Value> = labels
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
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
fn handle_send(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    const USAGE: &str = "Usage: hm send <target> <text> [--if idle|working]";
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
            if let Some(val) = match match_value_flag(
                rest,
                &mut index,
                &["--if"],
                if_state.is_some(),
                "send",
                on_device,
                "'--if' requires 'idle' or 'working'",
                USAGE,
                format,
            ) {
                Ok(v) => v,
                Err(resp) => return resp,
            } {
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
                continue;
            }
            if let Some(val) = match match_value_flag(
                rest,
                &mut index,
                &["--endpoint"],
                endpoint_flag.is_some(),
                "send",
                on_device,
                "'--endpoint' requires an endpoint alias",
                USAGE,
                format,
            ) {
                Ok(v) => v,
                Err(resp) => return resp,
            } {
                match parse_endpoint_flag("send", val, format) {
                    Ok(parsed) => endpoint_flag = Some(parsed),
                    Err(resp) => return resp,
                }
                continue;
            }
            if let Some(val) = match match_value_flag(
                rest,
                &mut index,
                &["--expected-generation"],
                expected_generation.is_some(),
                "send",
                on_device,
                "'--expected-generation' requires a value",
                USAGE,
                format,
            ) {
                Ok(v) => v,
                Err(resp) => return resp,
            } {
                match parse_expected_generation_flag("send", val, format) {
                    Ok(parsed) => expected_generation = Some(parsed),
                    Err(resp) => return resp,
                }
                continue;
            }
            match arg {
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
                        USAGE,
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
            return usage_error_response(
                "send",
                on_device,
                "'hm send' requires a terminal target and text",
                USAGE,
                format,
            );
        }
        [only_target] => {
            let dispatch = match parse_single_target_maybe_remote(
                "send",
                only_target,
                on_device,
                endpoint_flag.as_deref(),
                ctx,
                format,
            ) {
                Ok(dispatch) => dispatch,
                Err(resp) => return resp,
            };
            let target_label = match &dispatch {
                SingleTargetDispatch::Local(target) => {
                    if ctx.admitted_config.is_none()
                        && !is_core_local_target(target)
                        && local_target_namespace(target) != "pty"
                    {
                        return local_write_unsupported_response(
                            "send",
                            Some(target.raw()),
                            local_target_namespace(target),
                            format,
                        );
                    }
                    target.raw().to_owned()
                }
                SingleTargetDispatch::Remote(remote) => remote.canonical_target.clone(),
            };
            return usage_error_response(
                "send",
                Some(&target_label),
                "'hm send' requires text to send",
                USAGE,
                format,
            );
        }
        [target, text] => (target.as_str(), text.as_str()),
        _ => {
            return usage_error_response(
                "send",
                on_device,
                "too many positional arguments for 'hm send'",
                USAGE,
                format,
            );
        }
    };

    let target = match parse_single_target_maybe_remote(
        "send",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(SingleTargetDispatch::Local(target)) => target,
        Ok(SingleTargetDispatch::Remote(remote)) => {
            return handle_remote_send(
                &remote,
                text,
                if_state.as_deref(),
                endpoint_flag.as_deref(),
                expected_generation.as_deref(),
                format,
                ctx,
            );
        }
        Err(resp) => return resp,
    };
    let mut router_params = Map::new();
    target.insert_into_params(&mut router_params);
    if let Some(ep) = endpoint_flag.as_deref() {
        router_params.insert("backend_instance".to_owned(), json!(ep));
    }
    router_params.insert("text".to_owned(), json!(text));
    if is_core_local_target(&target) {
        router_params.insert(
            "if".to_owned(),
            json!(if_state.as_deref().unwrap_or("idle")),
        );
        router_params.insert("force".to_owned(), json!(false));
        router_params.insert("wait".to_owned(), json!(false));
    } else if let Some(state) = if_state.as_deref() {
        router_params.insert("if".to_owned(), json!(state));
    }
    if let Some(expected) = expected_generation.as_deref() {
        router_params.insert("expected_generation".to_owned(), json!(expected));
    }
    let router_params_val = Value::Object(router_params);
    if should_route_terminal_write_via_router(&router_params_val, ctx) {
        let raw = dispatch_terminal_write_via_router(TERMINAL_SEND_METHOD, &router_params_val, ctx);
        let sanitized = sanitize_context_sockets(raw, ctx);
        return project_tool_response("send", Some(target.raw()), sanitized, format);
    }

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
fn handle_keys(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    const USAGE: &str = "Usage: hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]";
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
            if let Some(val) = match match_value_flag(
                rest,
                &mut index,
                &["--endpoint"],
                endpoint_flag.is_some(),
                "keys",
                on_device,
                "'--endpoint' requires an endpoint alias",
                USAGE,
                format,
            ) {
                Ok(v) => v,
                Err(resp) => return resp,
            } {
                match parse_endpoint_flag("keys", val, format) {
                    Ok(parsed) => endpoint_flag = Some(parsed),
                    Err(resp) => return resp,
                }
                continue;
            }
            if let Some(val) = match match_value_flag(
                rest,
                &mut index,
                &["--expected-generation"],
                expected_generation.is_some(),
                "keys",
                on_device,
                "'--expected-generation' requires a value",
                USAGE,
                format,
            ) {
                Ok(v) => v,
                Err(resp) => return resp,
            } {
                match parse_expected_generation_flag("keys", val, format) {
                    Ok(parsed) => expected_generation = Some(parsed),
                    Err(resp) => return resp,
                }
                continue;
            }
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
                other if other.starts_with('-') => {
                    return usage_error_response(
                        "keys",
                        on_device,
                        format!(
                            "unknown option '{}' for 'hm keys'",
                            sanitize_for_message(other)
                        ),
                        USAGE,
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
        return usage_error_response(
            "keys",
            on_device,
            "'hm keys' requires a terminal target and at least one key token",
            USAGE,
            format,
        );
    };

    let keys = &positionals[1..];
    let target = match parse_single_target_maybe_remote(
        "keys",
        raw_target,
        on_device,
        endpoint_flag.as_deref(),
        ctx,
        format,
    ) {
        Ok(SingleTargetDispatch::Local(target)) => target,
        Ok(SingleTargetDispatch::Remote(remote)) => {
            if keys.is_empty() {
                return usage_error_response(
                    "keys",
                    Some(&remote.canonical_target),
                    "'hm keys' requires at least one key token",
                    USAGE,
                    format,
                );
            }
            return handle_remote_keys(
                &remote,
                keys,
                allow_submit,
                allow_interrupt,
                endpoint_flag.as_deref(),
                expected_generation.as_deref(),
                format,
                ctx,
            );
        }
        Err(resp) => return resp,
    };
    let mut router_params = Map::new();
    target.insert_into_params(&mut router_params);
    if let Some(ep) = endpoint_flag.as_deref() {
        router_params.insert("backend_instance".to_owned(), json!(ep));
    }
    router_params.insert("keys".to_owned(), json!(keys));
    router_params.insert("allow_submit".to_owned(), json!(allow_submit));
    router_params.insert("allow_interrupt".to_owned(), json!(allow_interrupt));
    if let Some(expected) = expected_generation.as_deref() {
        router_params.insert("expected_generation".to_owned(), json!(expected));
    }
    let router_params_val = Value::Object(router_params);
    if should_route_terminal_write_via_router(&router_params_val, ctx) {
        if keys.is_empty() {
            return usage_error_response(
                "keys",
                Some(target.raw()),
                "'hm keys' requires at least one key token",
                USAGE,
                format,
            );
        }
        let raw = dispatch_terminal_write_via_router(TERMINAL_KEYS_METHOD, &router_params_val, ctx);
        let sanitized = sanitize_context_sockets(raw, ctx);
        return project_tool_response("keys", Some(target.raw()), sanitized, format);
    }

    if !is_core_local_target(&target) {
        return local_write_unsupported_response(
            "keys",
            Some(target.raw()),
            local_target_namespace(&target),
            format,
        );
    }
    if keys.is_empty() {
        return usage_error_response(
            "keys",
            Some(target.raw()),
            "'hm keys' requires at least one key token",
            USAGE,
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

    if let Some(cwd) = cwd_filter {
        let topology = projects::derive_routing_cached(snapshot);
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
fn handle_exec(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    const USAGE: &str = "Usage: hm exec [--workspace <id>] [--cwd <path>] [--timeout-ms <ms>] [--confirm-busy] -- <cmd...>";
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
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--workspace"],
            workspace_flag.is_some(),
            "exec",
            on_device,
            "'--workspace' requires a workspace id",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--cwd", "--project-root"],
            cwd_flag.is_some(),
            "exec",
            on_device,
            "'--cwd' requires a directory path",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--timeout-ms"],
            timeout_ms.is_some(),
            "exec",
            on_device,
            "'--timeout-ms' requires an integer value",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--intent"],
            intent_flag.is_some(),
            "exec",
            on_device,
            "'--intent' requires read_only, idempotent_write, or non_idempotent_write",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        if let Some(val) = match match_value_flag(
            rest,
            &mut index,
            &["--idempotency-key"],
            idempotency_key.is_some(),
            "exec",
            on_device,
            "'--idempotency-key' requires a non-empty key",
            USAGE,
            format,
        ) {
            Ok(v) => v,
            Err(resp) => return resp,
        } {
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
            continue;
        }
        match arg {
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
            other if other.starts_with('-') => {
                return usage_error_response(
                    "exec",
                    on_device,
                    format!(
                        "unknown option '{}' for 'hm exec'",
                        sanitize_for_message(other)
                    ),
                    USAGE,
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

    let target_hint = workspace_flag.as_deref().or(cwd_flag.as_deref());
    if argv.is_empty() {
        return usage_error_response(
            "exec",
            target_hint,
            "'hm exec' requires a command after '--'",
            USAGE,
            format,
        );
    }
    if argv[0].is_empty() || argv.iter().any(|part| part.contains('\0')) {
        return usage_error_response(
            "exec",
            target_hint,
            "command executable must be non-empty and arguments must not contain NUL bytes",
            USAGE,
            format,
        );
    }
    if idempotency_key.is_some() && intent_flag.is_none() {
        return usage_error_response(
            "exec",
            target_hint,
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
            target_hint,
            "a write '--intent' requires '--idempotency-key' for durable replay",
            "Pass '--idempotency-key <key>' with write intents.",
            format,
        );
    }

    let is_none_backend = ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::None);
    let is_tui_backend = ctx
        .backend_selection
        .as_ref()
        .is_some_and(|sel| sel.backend == RuntimeBackend::Tui);
    let exec_runtime = if is_none_backend {
        "none"
    } else if is_tui_backend {
        "tui"
    } else {
        "herdr-core"
    };

    // Readonly, machine_router admission, and protected-root refusals run before any RPC or subprocess launch.
    if let Err(resp) =
        check_readonly_for_hm("exec", target_hint, "herdr_exec", exec_runtime, format)
    {
        return resp;
    }
    let mut machine_admit_args = Map::new();
    machine_admit_args.insert(
        "steps".to_owned(),
        json!([{ "program": argv[0], "args": &argv[1..] }]),
    );
    if let Some(ws) = workspace_flag.as_deref() {
        machine_admit_args.insert("workspace".to_owned(), json!(ws));
    }
    if let Some(cwd) = cwd_flag.as_deref() {
        machine_admit_args.insert("project_root".to_owned(), json!(cwd));
    }
    if let Some(ms) = timeout_ms {
        machine_admit_args.insert("timeout_ms".to_owned(), json!(ms));
    }
    if let Err(mut refusal) = machine_router::admit_machine_call(
        MACHINE_EXEC_METHOD,
        &json!({}),
        &Value::Object(machine_admit_args),
        None,
    ) {
        if let Some(obj) = refusal.as_object_mut() {
            obj.entry("runtime".to_owned())
                .or_insert_with(|| json!(exec_runtime));
        }
        let sanitized = sanitize_context_sockets(refusal, ctx);
        return project_tool_response("exec", target_hint, sanitized, format);
    }
    let mut precheck_args = Map::new();
    if let Some(ws) = workspace_flag.as_deref() {
        precheck_args.insert("workspace".to_owned(), json!(ws));
    }
    if let Some(cwd) = cwd_flag.as_deref() {
        precheck_args.insert("project_root".to_owned(), json!(cwd));
    }
    precheck_args.insert("command".to_owned(), json!(argv.join(" ")));

    if is_none_backend {
        if let Some(refusal) = if crate::tcc_auth::is_managed_host_tcc_active() {
            crate::tcc_auth::check_protected_root_exec_request_args(
                "herdr_exec",
                &["project_root", "root", "cwd"],
                true,
                &Value::Object(precheck_args),
            )
        } else {
            crate::exec_tools::none_protected_root_refusal_for(
                "herdr_exec",
                &["project_root", "root", "cwd"],
                true,
                &Value::Object(precheck_args),
            )
        } {
            let sanitized = sanitize_context_sockets(refusal, ctx);
            return project_tool_response("exec", target_hint, sanitized, format);
        }

        let topology =
            match daily::derive_none_topology("exec", target_hint, "herdr_exec", ctx, format) {
                Ok(topology) => topology,
                Err(resp) => return resp,
            };
        let state_dir = match ctx.resolve_state_dir() {
            Ok(dir) => dir,
            Err(error) => {
                return state_store_unavailable_response(
                    "exec",
                    target_hint,
                    "none",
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
                    "none",
                    &error,
                    format,
                );
            }
        };
        if let Some(mut conflict) =
            daily::check_root_lease_for_none_exec(&store, cwd_flag.as_deref(), &topology)
        {
            if let Some(obj) = conflict.as_object_mut() {
                obj.entry("runtime".to_owned())
                    .or_insert_with(|| json!("none"));
                obj.entry("fallback_allowed".to_owned())
                    .or_insert_with(|| json!(false));
            }
            let sanitized = sanitize_context_sockets(conflict, ctx);
            return project_tool_response("exec", target_hint, sanitized, format);
        }
        let workspace_label = workspace_flag
            .as_deref()
            .map(str::trim)
            .filter(|ws| !ws.is_empty())
            .unwrap_or("none");
        let registry = match ExecRegistry::new_with_client(state_dir, None) {
            Ok(registry) => registry,
            Err(error) => {
                return state_store_unavailable_response(
                    "exec",
                    Some(workspace_label),
                    "none",
                    &error,
                    format,
                );
            }
        };
        let store_arc = Arc::new(Mutex::new(store));

        let mut exec_args = Map::new();
        exec_args.insert("workspace".to_owned(), json!(workspace_label));
        exec_args.insert(
            "steps".to_owned(),
            json!([{ "program": argv[0], "args": &argv[1..] }]),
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

        let mut raw = utility_exec::run_durable_for_none(
            &topology,
            &registry,
            &store_arc,
            &Value::Object(exec_args),
        );
        machine_router::attach_native_selection_echo(&mut raw, MACHINE_EXEC_METHOD);
        if let Some(obj) = raw.as_object_mut() {
            obj.entry("runtime".to_owned())
                .or_insert_with(|| json!("none"));
            obj.entry("fallback_allowed".to_owned())
                .or_insert_with(|| json!(false));
            if !obj.contains_key("delivery_state") {
                match (
                    obj.get("phase").and_then(Value::as_str),
                    obj.get("code").and_then(Value::as_str),
                ) {
                    (Some("completed"), _) => {
                        obj.insert("delivery_state".to_owned(), json!("delivered"));
                    }
                    (_, Some("exec_timeout")) => {
                        obj.insert("delivery_state".to_owned(), json!("unknown"));
                    }
                    _ => {}
                }
            }
        }
        let sanitized = sanitize_context_sockets(raw, ctx);
        return project_tool_response("exec", Some(workspace_label), sanitized, format);
    }

    if is_tui_backend {
        let tui_sock = match &ctx.tui_config {
            TuiEndpointConfig::Configured(path) => path.clone(),
            TuiEndpointConfig::Unconfigured(reason) => {
                let raw = json!({
                    "ok": false,
                    "code": "herdr_tui_socket_unconfigured",
                    "runtime": "tui",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": reason,
                });
                return project_tool_response("exec", target_hint, raw, format);
            }
            TuiEndpointConfig::Disabled => {
                let raw = json!({
                    "ok": false,
                    "code": "endpoint_not_registered",
                    "runtime": "tui",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": "Herdr TUI endpoint is disabled in this context",
                });
                return project_tool_response("exec", target_hint, raw, format);
            }
        };
        let state_dir = match ctx.resolve_state_dir() {
            Ok(dir) => dir,
            Err(error) => {
                return state_store_unavailable_response(
                    "exec",
                    target_hint,
                    "tui",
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
                    "tui",
                    &error,
                    format,
                );
            }
        };
        let tui_client = crate::herdr::HerdrClient::new(tui_sock);
        let tui_snapshot = match crate::snapshot::fetch(&tui_client) {
            Ok(fetched) => fetched.value,
            Err(error) => {
                let raw = json!({
                    "ok": false,
                    "code": "herdr_tui_unreachable",
                    "runtime": "tui",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": format!("cannot fetch Herdr TUI topology snapshot: {error}"),
                });
                return project_tool_response(
                    "exec",
                    target_hint,
                    sanitize_context_sockets(raw, ctx),
                    format,
                );
            }
        };
        let effective_workspace = match resolve_exec_workspace(
            &tui_snapshot,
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
                    "tui",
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
            json!([{ "program": argv[0], "args": &argv[1..] }]),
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
        let mut raw = utility_exec::run_durable(
            &tui_client,
            &tui_snapshot,
            &registry,
            &store_arc,
            &Value::Object(exec_args),
        );
        machine_router::attach_native_selection_echo(&mut raw, MACHINE_EXEC_METHOD);
        if let Some(obj) = raw.as_object_mut() {
            obj.entry("runtime".to_owned())
                .or_insert_with(|| json!("tui"));
            obj.entry("fallback_allowed".to_owned())
                .or_insert_with(|| json!(false));
            if !obj.contains_key("delivery_state") {
                match (
                    obj.get("phase").and_then(Value::as_str),
                    obj.get("code").and_then(Value::as_str),
                ) {
                    (Some("completed"), _) => {
                        obj.insert("delivery_state".to_owned(), json!("delivered"));
                    }
                    (_, Some("exec_timeout")) => {
                        obj.insert("delivery_state".to_owned(), json!("unknown"));
                    }
                    _ => {}
                }
            }
        }
        let sanitized = sanitize_context_sockets(raw, ctx);
        return project_tool_response("exec", Some(&effective_workspace), sanitized, format);
    }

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
        json!([{ "program": argv[0], "args": &argv[1..] }]),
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
    machine_router::attach_native_selection_echo(&mut raw, MACHINE_EXEC_METHOD);
    if let Some(obj) = raw.as_object_mut() {
        obj.entry("runtime".to_owned())
            .or_insert_with(|| json!("herdr-core"));
        obj.entry("fallback_allowed".to_owned())
            .or_insert_with(|| json!(false));
        if !obj.contains_key("delivery_state") {
            match (
                obj.get("phase").and_then(Value::as_str),
                obj.get("code").and_then(Value::as_str),
            ) {
                (Some("completed"), _) => {
                    obj.insert("delivery_state".to_owned(), json!("delivered"));
                }
                (_, Some("exec_timeout")) => {
                    obj.insert("delivery_state".to_owned(), json!("unknown"));
                }
                _ => {}
            }
        }
    }
    let sanitized = sanitize_context_sockets(raw, ctx);
    project_tool_response("exec", Some(&effective_workspace), sanitized, format)
}

/// Shared status header rendered by `render_payload` for successful Core write verbs.
fn render_write_status_header(payload: &Value) -> String {
    let field =
        |k: &str, default: &'static str| payload.get(k).and_then(Value::as_str).unwrap_or(default);
    format!(
        "target: {}\nruntime: {}\nendpoint_identity: {}\nobject_generation: {}\ndelivery_state: {}\n",
        field("target", "-"),
        field("runtime", "core"),
        field("endpoint_identity", "-"),
        field("object_generation", "-"),
        field("delivery_state", "delivered"),
    )
}

fn render_run_text(payload: &Value, out: &mut String) {
    let data = payload.get("data").and_then(Value::as_object);
    let str_field = |k: &str| {
        data.and_then(|d| d.get(k))
            .and_then(Value::as_str)
            .unwrap_or("-")
    };
    let receipt_recorded = data
        .and_then(|d| d.get("receipt_recorded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    out.push_str(&format!(
        "endpoint_generation: {}\nterminal_ref: {}\nop_id: {}\nreceipt_recorded: {receipt_recorded}\ncwd: {}\nstate: {}\n",
        str_field("endpoint_generation"),
        str_field("terminal_ref"),
        str_field("op_id"),
        str_field("cwd"),
        str_field("state"),
    ));
}

fn render_send_text(payload: &Value, out: &mut String) {
    let data = payload.get("data").and_then(Value::as_object);
    let str_field = |k: &str| {
        data.and_then(|d| d.get(k))
            .and_then(Value::as_str)
            .unwrap_or("-")
    };
    out.push_str(&format!(
        "if: {}\ncreation_receipt_op_id: {}\n",
        str_field("if"),
        str_field("creation_receipt_op_id"),
    ));
    if let Some(turn) = data.and_then(|d| d.get("turn")).and_then(Value::as_u64) {
        out.push_str(&format!("turn: {turn}\n"));
    }
}

fn render_keys_text(payload: &Value, out: &mut String) {
    let data = payload.get("data").and_then(Value::as_object);
    let keys_sent = data
        .and_then(|d| d.get("keys_sent"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let receipt_op = data
        .and_then(|d| d.get("creation_receipt_op_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    out.push_str(&format!(
        "keys_sent: {keys_sent}\ncreation_receipt_op_id: {receipt_op}\n"
    ));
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
        "# workspace={workspace} cwd={cwd} backend={backend} exit_code={exit_code_str} session_id={session_id}\n{output}"
    );
    if !output.is_empty() && !output.ends_with('\n') {
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// H1-5: Cross-device read-only verbs (`ls`, `get`, `read`, `schema`, `status`)
//
// Reuses:
// - Source identity: `CrossDeviceClientConfig::from_paths_and_config`
//   (`paths::RuntimePaths::discover`, `config::Config::read_only_for_instance`,
//   `config::normalize_device_id`, `worker::stored_bootstrap_credential`,
//   `contract::identity`, `device_refs::decode_device_ref`).
// - Device inventory: `mcp_stdio_shim::fetch_cross_device_inventory`
//   (`mcp_stdio_shim::build_edge_client`, `mcp_stdio_shim::edge_headers`,
//   `mcp_stdio_shim::forward_edge_devices` -> Edge `GET /devices`).
// - Direct (tailnet) / Edge routes: `mcp_stdio_shim::call_cross_device_readonly_rpc`
//   (`mcp_stdio_shim::forward_tailnet_or_edge` -> `TailnetRouter`,
//   `ensure_peer_session`, `issue_direct_token`, `verify_peer_handshake`,
//   `post_tailnet_json`, `forward_edge_mcp`, `verify_upstream_response`).
//
// Invariants:
// - Enrolled herdr-mcp devices only (never SSH profiles or hostnames).
// - Offline, unknown, ambiguous, paused, suspended, or revoked devices fail
//   closed with `delivery_state: "not_delivered"`, `fallback_allowed: false`,
//   zero local calls, and zero remote MCP calls.
// - Reads work on all terminals on the target device (no creation receipt gate).
// - Direct (tailnet) and Edge routes emit one shared `hm` output contract with
//   auditable `target_device`, `source_device`, and `route` metadata.
// - Writes with `--on` stay `unsupported` (never routed here).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteSingleTarget {
    device: ResolvedDeviceSelector,
    local_target: String,
    target_namespace: &'static str,
    canonical_target: String,
}

enum SingleTargetDispatch {
    Local(LocalSingleTarget),
    Remote(RemoteSingleTarget),
}

fn validate_remote_endpoint_namespace_compat(
    command: &str,
    raw_target: &str,
    target_namespace: &str,
    endpoint_flag: Option<&str>,
    format: OutputFormat,
) -> Result<(), HmResponse> {
    let Some(ep) = endpoint_flag else {
        return Ok(());
    };
    let conflict = match target_namespace {
        "short" | "core" => ep != CORE_BUILTIN_ALIAS,
        "tui" => ep != TUI_BUILTIN_ALIAS,
        "tmux" | "rex" => ep == CORE_BUILTIN_ALIAS || ep == TUI_BUILTIN_ALIAS,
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

fn parse_single_target_maybe_remote(
    command: &str,
    raw: &str,
    on_device: Option<&str>,
    endpoint_flag: Option<&str>,
    ctx: &HmLocalCoreContext,
    format: OutputFormat,
) -> Result<SingleTargetDispatch, HmResponse> {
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
    if let Some(resolved_dev) = parsed.resolved_device() {
        validate_remote_endpoint_namespace_compat(command, raw, namespace, endpoint_flag, format)?;
        return Ok(SingleTargetDispatch::Remote(RemoteSingleTarget {
            device: resolved_dev,
            local_target: parsed.local,
            target_namespace: namespace,
            canonical_target: parsed.canonical,
        }));
    }
    parse_single_target_for_verb(command, raw, None, endpoint_flag, ctx, format)
        .map(SingleTargetDispatch::Local)
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedInventoryDevice {
    pub(crate) device_id: String,
    pub(crate) name: String,
    pub(crate) authorization: String,
    pub(crate) scheduling: String,
    pub(crate) connection: String,
    pub(crate) health: String,
    pub(crate) runtime_version: Option<String>,
    pub(crate) runtime_generation: Option<String>,
    pub(crate) last_seen_at_ms: Option<u64>,
}

impl ResolvedInventoryDevice {
    fn from_json(item: &Value) -> Option<Self> {
        let obj = item.as_object()?;
        let raw_id = obj.get("device_id").and_then(Value::as_str)?;
        let device_id = normalize_device_id(raw_id).ok()?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&device_id)
            .to_owned();
        let authorization = obj
            .get("authorization")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let scheduling = obj
            .get("scheduling")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let connection = obj
            .get("connection")
            .and_then(Value::as_str)
            .unwrap_or("offline")
            .to_owned();
        let health = obj
            .get("health")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let runtime_version = obj
            .get("runtime_version")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let runtime_generation = obj
            .get("runtime_generation")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let last_seen_at_ms = obj.get("last_seen_at_ms").and_then(Value::as_u64);
        Some(Self {
            device_id,
            name,
            authorization,
            scheduling,
            connection,
            health,
            runtime_version,
            runtime_generation,
            last_seen_at_ms,
        })
    }

    fn matches_name(&self, item: &Value, selector: &str) -> bool {
        if self.name == selector {
            return true;
        }
        item.get("aliases")
            .and_then(Value::as_array)
            .is_some_and(|aliases| aliases.iter().any(|alias| alias.as_str() == Some(selector)))
    }

    pub(crate) fn target_device_json(
        &self,
        selector: &ResolvedDeviceSelector,
        route: Option<&RemoteRouteEvidence>,
    ) -> Value {
        json!({
            "device_id": self.device_id,
            "name": self.name,
            "selector": selector.raw_device,
            "selector_kind": selector.kind.as_str(),
            "selector_source": selector.source.as_str(),
            "authorization": self.authorization,
            "scheduling": self.scheduling,
            "connection": self.connection,
            "health": self.health,
            "runtime_version": self.runtime_version,
            "runtime_generation": self.runtime_generation,
            "last_seen_at_ms": self.last_seen_at_ms,
            "verified_peer_instance": route.and_then(|r| r.peer_instance.clone()),
            "verified_peer_runtime_generation": route.and_then(|r| r.peer_runtime_generation.clone()),
        })
    }
}

fn resolved_selector_json(
    selector: &ResolvedDeviceSelector,
    local_target: Option<&str>,
    target_namespace: &'static str,
    endpoint_hint: Option<&str>,
    canonical_target: &str,
) -> Value {
    json!({
        "device": selector.normalized_device,
        "raw_device": selector.raw_device,
        "device_selector_kind": selector.kind.as_str(),
        "selector_source": selector.source.as_str(),
        "local_target": local_target,
        "target_namespace": target_namespace,
        "endpoint": endpoint_hint,
        "canonical_target": canonical_target,
    })
}

pub(crate) fn source_device_json(cfg: &CrossDeviceClientConfig) -> Value {
    json!({
        "device_id": cfg.source_device_id,
        "instance": cfg.source_instance,
    })
}

pub(crate) fn route_evidence_json(route: Option<&RemoteRouteEvidence>) -> Value {
    match route {
        Some(r) => json!({
            "transport": r.transport.as_str(),
            "fallback_from_tailnet": r.fallback_from_tailnet,
            "local_fallback_allowed": false,
        }),
        None => json!({
            "transport": "none",
            "fallback_from_tailnet": false,
            "local_fallback_allowed": false,
        }),
    }
}

fn cross_device_credential_refusal(
    command: &str,
    selector: &ResolvedDeviceSelector,
    local_target: Option<&str>,
    target_namespace: &'static str,
    endpoint_hint: Option<&str>,
    canonical_target: &str,
    format: OutputFormat,
) -> HmResponse {
    let raw = json!({
        "ok": false,
        "code": "edge_credential_unsupported",
        "runtime": "hm",
        "delivery_state": "not_delivered",
        "retryable": false,
        "fallback_allowed": false,
        "message": format!(
            "cannot route 'hm {command}' to '{}': enrolled herdr-mcp Edge identity/credential is unavailable; local fallback is forbidden",
            sanitize_for_message(&selector.normalized_device)
        ),
        "data": {
            "reason": "cross_device_credential_unavailable",
            "resolved_selector": resolved_selector_json(
                selector,
                local_target,
                target_namespace,
                endpoint_hint,
                canonical_target,
            ),
            "target_device": {
                "device_id": (selector.kind == DeviceSelectorKind::DeviceId).then_some(selector.normalized_device.as_str()),
                "name": (selector.kind == DeviceSelectorKind::DeviceName).then_some(selector.raw_device.as_str()),
                "selector": selector.raw_device,
                "selector_kind": selector.kind.as_str(),
                "selector_source": selector.source.as_str(),
                "status": "unverified",
            },
            "route": route_evidence_json(None),
        }
    });
    project_tool_response(command, Some(canonical_target), raw, format)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_enrolled_target_device<'a>(
    command: &str,
    selector: &ResolvedDeviceSelector,
    local_target: Option<&str>,
    target_namespace: &'static str,
    endpoint_hint: Option<&str>,
    canonical_target: &str,
    format: OutputFormat,
    ctx: &'a HmLocalCoreContext,
) -> Result<(&'a CrossDeviceClientConfig, ResolvedInventoryDevice), HmResponse> {
    let Some(cfg) = ctx.cross_device_config.as_ref() else {
        return Err(cross_device_credential_refusal(
            command,
            selector,
            local_target,
            target_namespace,
            endpoint_hint,
            canonical_target,
            format,
        ));
    };

    let (inventory, mut from_cache) = match ctx.daemon_pool_endpoint() {
        Some((port, token)) => {
            match crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
                port,
                token,
                &ctx.local_instance,
                &cfg.source_device_id,
                false,
            ) {
                Ok(resp) => {
                    ctx.daemon_pool_ready.set(Some(true));
                    (resp.inventory, resp.cached)
                }
                Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                    match mcp_stdio_shim::fetch_cross_device_inventory(cfg) {
                        Ok(payload) => (payload, false),
                        Err(err) => {
                            let raw = json!({
                                "ok": false,
                                "code": err.code,
                                "runtime": "hm",
                                "delivery_state": err.delivery_state,
                                "retryable": err.retryable,
                                "fallback_allowed": false,
                                "message": format!(
                                    "cannot resolve target device '{}' from herdr-mcp device inventory: {}; local fallback is forbidden",
                                    sanitize_for_message(&selector.normalized_device),
                                    err.message
                                ),
                                "data": {
                                    "resolved_selector": resolved_selector_json(
                                        selector,
                                        local_target,
                                        target_namespace,
                                        endpoint_hint,
                                        canonical_target,
                                    ),
                                    "source_device": source_device_json(cfg),
                                    "target_device": {
                                        "device_id": (selector.kind == DeviceSelectorKind::DeviceId).then_some(selector.normalized_device.as_str()),
                                        "name": (selector.kind == DeviceSelectorKind::DeviceName).then_some(selector.raw_device.as_str()),
                                        "selector": selector.raw_device,
                                        "selector_kind": selector.kind.as_str(),
                                        "selector_source": selector.source.as_str(),
                                        "status": "inventory_unavailable",
                                    },
                                    "route": route_evidence_json(None),
                                }
                            });
                            return Err(project_tool_response(
                                command,
                                Some(canonical_target),
                                raw,
                                format,
                            ));
                        }
                    }
                }
                Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => {
                    let raw = json!({
                        "ok": false,
                        "code": err.code,
                        "runtime": "hm",
                        "delivery_state": err.delivery_state,
                        "retryable": err.retryable,
                        "fallback_allowed": false,
                        "message": format!(
                            "cannot resolve target device '{}' from herdr-mcp device inventory: {}; local fallback is forbidden",
                            sanitize_for_message(&selector.normalized_device),
                            err.message
                        ),
                        "data": {
                            "resolved_selector": resolved_selector_json(
                                selector,
                                local_target,
                                target_namespace,
                                endpoint_hint,
                                canonical_target,
                            ),
                            "source_device": source_device_json(cfg),
                            "target_device": {
                                "device_id": (selector.kind == DeviceSelectorKind::DeviceId).then_some(selector.normalized_device.as_str()),
                                "name": (selector.kind == DeviceSelectorKind::DeviceName).then_some(selector.raw_device.as_str()),
                                "selector": selector.raw_device,
                                "selector_kind": selector.kind.as_str(),
                                "selector_source": selector.source.as_str(),
                                "status": "inventory_unavailable",
                            },
                            "route": route_evidence_json(None),
                        }
                    });
                    return Err(project_tool_response(
                        command,
                        Some(canonical_target),
                        raw,
                        format,
                    ));
                }
            }
        }
        None => match mcp_stdio_shim::fetch_cross_device_inventory(cfg) {
            Ok(payload) => (payload, false),
            Err(err) => {
                let raw = json!({
                    "ok": false,
                    "code": err.code,
                    "runtime": "hm",
                    "delivery_state": err.delivery_state,
                    "retryable": err.retryable,
                    "fallback_allowed": false,
                    "message": format!(
                        "cannot resolve target device '{}' from herdr-mcp device inventory: {}; local fallback is forbidden",
                        sanitize_for_message(&selector.normalized_device),
                        err.message
                    ),
                    "data": {
                        "resolved_selector": resolved_selector_json(
                            selector,
                            local_target,
                            target_namespace,
                            endpoint_hint,
                            canonical_target,
                        ),
                        "source_device": source_device_json(cfg),
                        "target_device": {
                            "device_id": (selector.kind == DeviceSelectorKind::DeviceId).then_some(selector.normalized_device.as_str()),
                            "name": (selector.kind == DeviceSelectorKind::DeviceName).then_some(selector.raw_device.as_str()),
                            "selector": selector.raw_device,
                            "selector_kind": selector.kind.as_str(),
                            "selector_source": selector.source.as_str(),
                            "status": "inventory_unavailable",
                        },
                        "route": route_evidence_json(None),
                    }
                });
                return Err(project_tool_response(
                    command,
                    Some(canonical_target),
                    raw,
                    format,
                ));
            }
        },
    };
    let mut current_inventory = inventory;
    let resolved = loop {
        let attempt = resolve_device_from_inventory_payload(
            command,
            selector,
            local_target,
            target_namespace,
            endpoint_hint,
            canonical_target,
            format,
            cfg,
            &current_inventory,
        );
        match attempt {
            Ok(target) => break Ok(target),
            Err((err_resp, can_refresh)) if from_cache && can_refresh => {
                from_cache = false;
                if let Some((port, token)) = ctx.daemon_pool_endpoint()
                    && let Ok(refreshed) =
                        crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
                            port,
                            token,
                            &ctx.local_instance,
                            &cfg.source_device_id,
                            true,
                        )
                {
                    current_inventory = refreshed.inventory;
                    continue;
                }
                break Err(err_resp);
            }
            Err((err_resp, _)) => break Err(err_resp),
        }
    };
    resolved.map(|target| (cfg, target))
}

#[allow(clippy::too_many_arguments)]
fn resolve_device_from_inventory_payload(
    command: &str,
    selector: &ResolvedDeviceSelector,
    local_target: Option<&str>,
    target_namespace: &'static str,
    endpoint_hint: Option<&str>,
    canonical_target: &str,
    format: OutputFormat,
    cfg: &CrossDeviceClientConfig,
    inventory: &Value,
) -> Result<ResolvedInventoryDevice, (HmResponse, bool)> {
    if inventory.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = inventory
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("device_inventory_unavailable");
        let msg = inventory
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Edge device inventory returned ok=false");
        let raw = json!({
            "ok": false,
            "code": code,
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!(
                "cannot resolve target device '{}': {msg}; local fallback is forbidden",
                sanitize_for_message(&selector.normalized_device)
            ),
            "data": {
                "resolved_selector": resolved_selector_json(
                    selector,
                    local_target,
                    target_namespace,
                    endpoint_hint,
                    canonical_target,
                ),
                "source_device": source_device_json(cfg),
                "route": route_evidence_json(None),
            }
        });
        return Err((
            project_tool_response(command, Some(canonical_target), raw, format),
            false,
        ));
    }

    let Some(raw_devices) = inventory.get("devices").and_then(Value::as_array) else {
        let raw = json!({
            "ok": false,
            "code": "invalid_runtime_response",
            "runtime": "hm",
            "delivery_state": "unknown",
            "retryable": false,
            "fallback_allowed": false,
            "message": "herdr-mcp device inventory response missing 'devices' array; local fallback is forbidden",
            "data": {
                "source_device": source_device_json(cfg),
                "route": route_evidence_json(None),
            }
        });
        return Err((
            project_tool_response(command, Some(canonical_target), raw, format),
            false,
        ));
    };

    let mut matches: Vec<ResolvedInventoryDevice> = Vec::new();
    for item in raw_devices {
        let Some(dev) = ResolvedInventoryDevice::from_json(item) else {
            continue;
        };
        let hit = match selector.kind {
            DeviceSelectorKind::DeviceId => dev.device_id == selector.normalized_device,
            DeviceSelectorKind::DeviceName => dev.matches_name(item, &selector.raw_device),
        };
        if hit {
            matches.push(dev);
        }
    }

    if matches.is_empty() {
        let raw = json!({
            "ok": false,
            "code": "device_not_found",
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!(
                "target device '{}' is not an enrolled herdr-mcp device; local fallback is forbidden",
                sanitize_for_message(&selector.normalized_device)
            ),
            "data": {
                "resolved_selector": resolved_selector_json(
                    selector,
                    local_target,
                    target_namespace,
                    endpoint_hint,
                    canonical_target,
                ),
                "source_device": source_device_json(cfg),
                "target_device": {
                    "device_id": Value::Null,
                    "name": Value::Null,
                    "selector": selector.raw_device,
                    "selector_kind": selector.kind.as_str(),
                    "selector_source": selector.source.as_str(),
                    "status": "not_found",
                },
                "route": route_evidence_json(None),
            }
        });
        return Err((
            project_tool_response(command, Some(canonical_target), raw, format),
            true,
        ));
    }

    if matches.len() > 1 {
        let candidates: Vec<Value> = matches
            .iter()
            .map(|dev| {
                json!({
                    "device_id": dev.device_id,
                    "name": dev.name,
                    "connection": dev.connection,
                })
            })
            .collect();
        let raw = json!({
            "ok": false,
            "code": "device_ambiguous",
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": format!(
                "target device selector '{}' matches {} enrolled herdr-mcp devices; specify a canonical 'dev_...' device_id",
                sanitize_for_message(&selector.raw_device),
                matches.len()
            ),
            "data": {
                "resolved_selector": resolved_selector_json(
                    selector,
                    local_target,
                    target_namespace,
                    endpoint_hint,
                    canonical_target,
                ),
                "source_device": source_device_json(cfg),
                "candidate_devices": candidates,
                "target_device": {
                    "device_id": Value::Null,
                    "name": Value::Null,
                    "selector": selector.raw_device,
                    "selector_kind": selector.kind.as_str(),
                    "selector_source": selector.source.as_str(),
                    "status": "ambiguous",
                },
                "route": route_evidence_json(None),
            }
        });
        return Err((
            project_tool_response(command, Some(canonical_target), raw, format),
            false,
        ));
    }

    let target = matches.remove(0);
    let refusal: Option<(&'static str, String)> = if target.authorization == "revoked" {
        Some((
            "device_revoked",
            format!(
                "target device '{}' ({}) is revoked; local fallback is forbidden",
                target.device_id, target.name
            ),
        ))
    } else if target.authorization == "suspended" {
        Some((
            "device_suspended",
            format!(
                "target device '{}' ({}) is suspended; local fallback is forbidden",
                target.device_id, target.name
            ),
        ))
    } else if target.scheduling != "enabled" {
        Some((
            "device_paused",
            format!(
                "target device '{}' ({}) has scheduling '{}'; local fallback is forbidden",
                target.device_id, target.name, target.scheduling
            ),
        ))
    } else if target.connection != "online" {
        Some((
            "device_offline",
            format!(
                "target device '{}' ({}) is {} (not online); local fallback is forbidden",
                target.device_id, target.name, target.connection
            ),
        ))
    } else {
        None
    };

    if let Some((code, message)) = refusal {
        let audited_target = match local_target {
            Some(local) => format!("{}/{local}", target.device_id),
            None => target.device_id.clone(),
        };
        let raw = json!({
            "ok": false,
            "code": code,
            "runtime": "hm",
            "delivery_state": "not_delivered",
            "retryable": false,
            "fallback_allowed": false,
            "message": message,
            "data": {
                "resolved_selector": resolved_selector_json(
                    selector,
                    local_target,
                    target_namespace,
                    endpoint_hint,
                    &audited_target,
                ),
                "source_device": source_device_json(cfg),
                "target_device": target.target_device_json(selector, None),
                "route": route_evidence_json(None),
            }
        });
        return Err((
            project_tool_response(command, Some(&audited_target), raw, format),
            true,
        ));
    }

    Ok(target)
}

pub(crate) fn attach_remote_audit_metadata(
    payload: &mut Value,
    cfg: &CrossDeviceClientConfig,
    selector: &ResolvedDeviceSelector,
    target_device: &ResolvedInventoryDevice,
    route: &RemoteRouteEvidence,
) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("fallback_allowed".to_owned(), json!(false));
        obj.insert(
            "target_device".to_owned(),
            target_device.target_device_json(selector, Some(route)),
        );
        obj.insert("source_device".to_owned(), source_device_json(cfg));
        obj.insert("route".to_owned(), route_evidence_json(Some(route)));
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_readonly_tool_call(
    command: &str,
    audited_target: &str,
    cfg: &CrossDeviceClientConfig,
    selector: &ResolvedDeviceSelector,
    target_device: &ResolvedInventoryDevice,
    tool_name: &str,
    mut arguments: Map<String, Value>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<(Value, RemoteRouteEvidence), HmResponse> {
    arguments.insert("device".to_owned(), json!(target_device.device_id));
    let request_id = json!(format!("hm-{command}-{}", target_device.device_id));
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": Value::Object(arguments),
        }
    });

    let outcome = if let Some((port, token)) = ctx.ensure_daemon_pool_ready(&cfg.source_device_id) {
        match crate::cross_device_pool::DaemonCrossDeviceClient::dispatch_rpc(
            port,
            token,
            &ctx.local_instance,
            &cfg.source_device_id,
            &target_device.device_id,
            &request,
            &request_id,
            false,
        ) {
            Ok(outcome) => Ok(outcome),
            Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                match ctx.cross_device_tailnet.as_ref() {
                    Some(shared_router) => {
                        let mut router = shared_router.borrow_mut();
                        mcp_stdio_shim::call_cross_device_readonly_rpc(
                            cfg,
                            &mut router,
                            &target_device.device_id,
                            &request,
                            &request_id,
                        )
                    }
                    None => {
                        let mut router = CrossDeviceTailnetRouter::new_production();
                        mcp_stdio_shim::call_cross_device_readonly_rpc(
                            cfg,
                            &mut router,
                            &target_device.device_id,
                            &request,
                            &request_id,
                        )
                    }
                }
            }
            Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => Err(err),
        }
    } else {
        match ctx.cross_device_tailnet.as_ref() {
            Some(shared_router) => {
                let mut router = shared_router.borrow_mut();
                mcp_stdio_shim::call_cross_device_readonly_rpc(
                    cfg,
                    &mut router,
                    &target_device.device_id,
                    &request,
                    &request_id,
                )
            }
            None => {
                let mut router = CrossDeviceTailnetRouter::new_production();
                mcp_stdio_shim::call_cross_device_readonly_rpc(
                    cfg,
                    &mut router,
                    &target_device.device_id,
                    &request,
                    &request_id,
                )
            }
        }
    };

    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            let raw = json!({
                "ok": false,
                "code": err.code,
                "runtime": "hm",
                "delivery_state": err.delivery_state,
                "retryable": err.retryable,
                "fallback_allowed": false,
                "message": format!(
                    "cross-device read '{}' on '{}' ({}) failed: {}; local fallback is forbidden",
                    command, target_device.device_id, target_device.name, err.message
                ),
                "data": {
                    "source_device": source_device_json(cfg),
                    "target_device": target_device.target_device_json(selector, None),
                    "route": route_evidence_json(None),
                }
            });
            return Err(project_tool_response(
                command,
                Some(audited_target),
                raw,
                format,
            ));
        }
    };

    decode_remote_mcp_outcome(
        command,
        audited_target,
        cfg,
        selector,
        target_device,
        outcome,
        "not_delivered",
        format,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_remote_mcp_outcome(
    command: &str,
    audited_target: &str,
    cfg: &CrossDeviceClientConfig,
    selector: &ResolvedDeviceSelector,
    target_device: &ResolvedInventoryDevice,
    outcome: mcp_stdio_shim::RemoteCallOutcome,
    default_rpc_err_delivery_state: &'static str,
    format: OutputFormat,
) -> Result<(Value, RemoteRouteEvidence), HmResponse> {
    if let Some(rpc_err) = outcome.response.get("error").and_then(Value::as_object) {
        let data = rpc_err.get("data").and_then(Value::as_object);
        let code = data
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("command_failed");
        let delivery_state = data
            .and_then(|d| d.get("delivery_state"))
            .and_then(Value::as_str)
            .unwrap_or(default_rpc_err_delivery_state);
        let retryable = data
            .and_then(|d| d.get("retryable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let message = rpc_err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("remote runtime returned JSON-RPC error");
        let mut raw = json!({
            "ok": false,
            "code": code,
            "runtime": "hm",
            "delivery_state": delivery_state,
            "retryable": retryable,
            "fallback_allowed": false,
            "message": message,
        });
        attach_remote_audit_metadata(&mut raw, cfg, selector, target_device, &outcome.route);
        return Err(project_tool_response(
            command,
            Some(audited_target),
            raw,
            format,
        ));
    }

    let Some(result) = outcome.response.get("result").and_then(Value::as_object) else {
        let mut raw = json!({
            "ok": false,
            "code": "invalid_runtime_response",
            "runtime": "hm",
            "delivery_state": "unknown",
            "retryable": false,
            "fallback_allowed": false,
            "message": "remote runtime returned a JSON-RPC envelope missing 'result'",
        });
        attach_remote_audit_metadata(&mut raw, cfg, selector, target_device, &outcome.route);
        return Err(project_tool_response(
            command,
            Some(audited_target),
            raw,
            format,
        ));
    };

    let Some(text) = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    else {
        let mut raw = json!({
            "ok": false,
            "code": "invalid_runtime_response",
            "runtime": "hm",
            "delivery_state": "unknown",
            "retryable": false,
            "fallback_allowed": false,
            "message": "remote MCP tool result missing text content payload",
        });
        attach_remote_audit_metadata(&mut raw, cfg, selector, target_device, &outcome.route);
        return Err(project_tool_response(
            command,
            Some(audited_target),
            raw,
            format,
        ));
    };

    let parsed = match serde_json::from_str::<Value>(text) {
        Ok(val) if val.is_object() => val,
        _ => {
            let mut raw = json!({
                "ok": false,
                "code": "invalid_runtime_response",
                "runtime": "hm",
                "delivery_state": "unknown",
                "retryable": false,
                "fallback_allowed": false,
                "message": "remote MCP tool result text is not a JSON object",
            });
            attach_remote_audit_metadata(&mut raw, cfg, selector, target_device, &outcome.route);
            return Err(project_tool_response(
                command,
                Some(audited_target),
                raw,
                format,
            ));
        }
    };

    Ok((parsed, outcome.route))
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_write_call(
    command: &str,
    audited_target: &str,
    cfg: &CrossDeviceClientConfig,
    selector: &ResolvedDeviceSelector,
    target_device: &ResolvedInventoryDevice,
    method: &str,
    params: Map<String, Value>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> Result<(Value, RemoteRouteEvidence), HmResponse> {
    let client_request_id = crate::cross_device_pool::generate_hm_client_request_id();
    let mut arguments = Map::new();
    arguments.insert("device".to_owned(), json!(target_device.device_id));
    arguments.insert("method".to_owned(), json!(method));
    arguments.insert("client_request_id".to_owned(), json!(client_request_id));
    arguments.insert("params".to_owned(), Value::Object(params));

    let request_id = json!(format!("hm-{command}-{}", target_device.device_id));
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": {
            "name": "herdr_call",
            "arguments": Value::Object(arguments),
        }
    });

    let rpc_res = if let Some((port, token)) = ctx.ensure_daemon_pool_ready(&cfg.source_device_id) {
        match crate::cross_device_pool::DaemonCrossDeviceClient::dispatch_rpc(
            port,
            token,
            &ctx.local_instance,
            &cfg.source_device_id,
            &target_device.device_id,
            &request,
            &request_id,
            false,
        ) {
            Ok(outcome) => Ok(outcome),
            Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                match ctx.cross_device_tailnet.as_ref() {
                    Some(shared_router) => {
                        let mut router = shared_router.borrow_mut();
                        mcp_stdio_shim::call_cross_device_rpc(
                            cfg,
                            &mut router,
                            &target_device.device_id,
                            &request,
                            &request_id,
                        )
                    }
                    None => {
                        let mut router = CrossDeviceTailnetRouter::new_production();
                        mcp_stdio_shim::call_cross_device_rpc(
                            cfg,
                            &mut router,
                            &target_device.device_id,
                            &request,
                            &request_id,
                        )
                    }
                }
            }
            Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => Err(err),
        }
    } else {
        match ctx.cross_device_tailnet.as_ref() {
            Some(shared_router) => {
                let mut router = shared_router.borrow_mut();
                mcp_stdio_shim::call_cross_device_rpc(
                    cfg,
                    &mut router,
                    &target_device.device_id,
                    &request,
                    &request_id,
                )
            }
            None => {
                let mut router = CrossDeviceTailnetRouter::new_production();
                mcp_stdio_shim::call_cross_device_rpc(
                    cfg,
                    &mut router,
                    &target_device.device_id,
                    &request,
                    &request_id,
                )
            }
        }
    };

    let outcome = match rpc_res {
        Ok(outcome) => outcome,
        Err(err) => {
            let raw = json!({
                "ok": false,
                "code": err.code,
                "runtime": "hm",
                "delivery_state": err.delivery_state,
                "retryable": false,
                "fallback_allowed": false,
                "message": format!(
                    "cross-device write '{}' on '{}' ({}) failed: {}; local fallback is forbidden",
                    command, target_device.device_id, target_device.name, err.message
                ),
                "data": {
                    "client_request_id": client_request_id,
                    "source_device": source_device_json(cfg),
                    "target_device": target_device.target_device_json(selector, None),
                    "route": route_evidence_json(None),
                }
            });
            return Err(project_tool_response(
                command,
                Some(audited_target),
                raw,
                format,
            ));
        }
    };

    match decode_remote_mcp_outcome(
        command,
        audited_target,
        cfg,
        selector,
        target_device,
        outcome,
        "unknown",
        format,
    ) {
        Ok(ok) => Ok(ok),
        Err(mut resp) => {
            if let Some(data) = resp.payload.get_mut("data").and_then(Value::as_object_mut) {
                data.entry("client_request_id".to_owned())
                    .or_insert_with(|| json!(client_request_id));
            }
            Err(resp)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_remote_run(
    selector: &ResolvedDeviceSelector,
    argv: &[String],
    cwd_flag: Option<&str>,
    endpoint_flag: Option<&str>,
    name_flag: Option<&str>,
    labels: &[(String, String)],
    expected_generation: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let backend_instance = endpoint_flag.unwrap_or(CORE_BUILTIN_ALIAS);
    let target_namespace = if endpoint_flag.is_some() {
        "endpoint"
    } else {
        "core"
    };
    let Some(cwd) = cwd_flag.filter(|raw| !raw.trim().is_empty()) else {
        return usage_error_response(
            "run",
            Some(&selector.normalized_device),
            "'hm run --on <device>' requires an explicit remote working directory via '--cwd <path>'",
            "Pass '--cwd <remote-dir>' (local current_dir is never forwarded to a remote device).",
            format,
        );
    };
    if let Err(resp) = check_readonly_for_hm(
        "run",
        Some(&selector.normalized_device),
        TERMINAL_RUN_METHOD,
        backend_instance,
        format,
    ) {
        return resp;
    }
    if !labels.is_empty() && backend_instance != CORE_BUILTIN_ALIAS {
        return project_tool_response(
            "run",
            Some(&selector.normalized_device),
            json!({
                "ok": false,
                "code": "unsupported",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": "'hm run --label' is supported only on Herdr Core endpoints",
                "next_step": "Omit '--label' when creating non-Core terminals, then set a label with 'hm label <target> <label>'.",
            }),
            format,
        );
    }
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "run",
        selector,
        None,
        target_namespace,
        endpoint_flag,
        &selector.normalized_device,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    params.insert("backend_instance".to_owned(), json!(backend_instance));
    params.insert("argv".to_owned(), json!(argv));
    params.insert("cwd".to_owned(), json!(cwd));
    params.insert("wait".to_owned(), json!(false));
    params.insert("keep".to_owned(), json!(false));
    if let Some(name) = name_flag {
        params.insert("name".to_owned(), json!(name));
    }
    if !labels.is_empty() {
        let label_map: Map<String, Value> = labels
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        params.insert("labels".to_owned(), Value::Object(label_map));
    }
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let (mut raw, route) = match execute_remote_write_call(
        "run",
        &target_device.device_id,
        cfg,
        selector,
        &target_device,
        TERMINAL_RUN_METHOD,
        params,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }
    let projected_target = raw
        .get("target")
        .and_then(Value::as_str)
        .map(|t| format!("{}/{t}", target_device.device_id))
        .unwrap_or_else(|| target_device.device_id.clone());
    if let Some(obj) = raw.as_object_mut()
        && obj.get("ok").and_then(Value::as_bool) == Some(true)
    {
        obj.insert("device_target".to_owned(), json!(projected_target));
    }
    attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
    project_tool_response("run", Some(&projected_target), raw, format)
}

fn insert_remote_write_target_params(
    params: &mut Map<String, Value>,
    remote: &RemoteSingleTarget,
    resolved_target: &ResolvedRemoteTarget,
) {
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
            if let Some(ep) = endpoint_alias {
                params.insert("backend_instance".to_owned(), json!(ep));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_remote_send(
    remote: &RemoteSingleTarget,
    text: &str,
    if_state: Option<&str>,
    endpoint_flag: Option<&str>,
    expected_generation: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    if let Err(resp) = check_readonly_for_hm(
        "send",
        Some(&remote.canonical_target),
        TERMINAL_SEND_METHOD,
        remote.target_namespace,
        format,
    ) {
        return resp;
    }
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "send",
        &remote.device,
        Some(&remote.local_target),
        remote.target_namespace,
        endpoint_flag,
        &remote.canonical_target,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    let audited_target = format!("{}/{}", target_device.device_id, remote.local_target);
    let resolved_target = match resolve_remote_target_for_device(
        "send",
        remote,
        endpoint_flag,
        &target_device,
        &audited_target,
        format,
    ) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    insert_remote_write_target_params(&mut params, remote, &resolved_target);
    params.insert("text".to_owned(), json!(text));
    match (&resolved_target, if_state) {
        (ResolvedRemoteTarget::Core { .. }, state) => {
            params.insert("if".to_owned(), json!(state.unwrap_or("idle")));
        }
        (ResolvedRemoteTarget::NonCore { .. }, Some(state)) => {
            params.insert("if".to_owned(), json!(state));
        }
        (ResolvedRemoteTarget::NonCore { .. }, None) => {}
    }
    params.insert("force".to_owned(), json!(false));
    params.insert("wait".to_owned(), json!(false));
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let (mut raw, route) = match execute_remote_write_call(
        "send",
        &audited_target,
        cfg,
        &remote.device,
        &target_device,
        TERMINAL_SEND_METHOD,
        params,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }
    attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
    project_tool_response("send", Some(&audited_target), raw, format)
}

#[allow(clippy::too_many_arguments)]
fn handle_remote_keys(
    remote: &RemoteSingleTarget,
    keys: &[String],
    allow_submit: bool,
    allow_interrupt: bool,
    endpoint_flag: Option<&str>,
    expected_generation: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    if let Err(resp) = check_readonly_for_hm(
        "keys",
        Some(&remote.canonical_target),
        TERMINAL_KEYS_METHOD,
        remote.target_namespace,
        format,
    ) {
        return resp;
    }
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "keys",
        &remote.device,
        Some(&remote.local_target),
        remote.target_namespace,
        endpoint_flag,
        &remote.canonical_target,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    let audited_target = format!("{}/{}", target_device.device_id, remote.local_target);
    let resolved_target = match resolve_remote_target_for_device(
        "keys",
        remote,
        endpoint_flag,
        &target_device,
        &audited_target,
        format,
    ) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let mut params = Map::new();
    insert_remote_write_target_params(&mut params, remote, &resolved_target);
    params.insert("keys".to_owned(), json!(keys));
    params.insert("allow_submit".to_owned(), json!(allow_submit));
    params.insert("allow_interrupt".to_owned(), json!(allow_interrupt));
    if let Some(expected) = expected_generation {
        params.insert("expected_generation".to_owned(), json!(expected));
    }

    let (mut raw, route) = match execute_remote_write_call(
        "keys",
        &audited_target,
        cfg,
        &remote.device,
        &target_device,
        TERMINAL_KEYS_METHOD,
        params,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }
    attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
    project_tool_response("keys", Some(&audited_target), raw, format)
}

fn strip_list_body_fields(item: &mut Value) {
    if let Some(obj) = item.as_object_mut() {
        for forbidden in [
            "text",
            "content",
            "preview",
            "body",
            "screen",
            "scrollback",
            "argv",
            "socket_path",
        ] {
            obj.remove(forbidden);
        }
    }
}

fn normalize_remote_core_list_item(
    item: &Value,
    core_id: Option<&str>,
    endpoint_gen: Option<&str>,
    device_id: &str,
) -> Value {
    let mut normalized = item.clone();
    strip_list_body_fields(&mut normalized);
    if let Some(obj) = normalized.as_object_mut() {
        let address = obj
            .get("address")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(addr) = address.as_deref() {
            obj.entry("target".to_owned())
                .or_insert_with(|| json!(format!("core:{addr}")));
            obj.insert(
                "device_target".to_owned(),
                json!(format!("{device_id}/core:{addr}")),
            );
            if let (Some(cid), Some(created_ms)) =
                (core_id, obj.get("created_ms").and_then(Value::as_u64))
            {
                let obj_gen = format!("{cid}:{addr}:{created_ms}");
                obj.entry("object_generation".to_owned())
                    .or_insert_with(|| json!(obj_gen));
                if let Some(ep_gen) = endpoint_gen {
                    let tref = format!(
                        "{CORE_REF_PREFIX}{CORE_BUILTIN_ALIAS}|{cid}|{ep_gen}|{addr}|{created_ms}"
                    );
                    obj.entry("terminal_ref".to_owned())
                        .or_insert_with(|| json!(tref));
                }
            }
        }
        obj.entry("runtime".to_owned())
            .or_insert_with(|| json!("herdr-core"));
        obj.entry("backend_instance".to_owned())
            .or_insert_with(|| json!(CORE_BUILTIN_ALIAS));
        if let Some(cid) = core_id {
            obj.entry("endpoint_identity".to_owned())
                .or_insert_with(|| json!(cid));
        }
        if let Some(ep_gen) = endpoint_gen {
            obj.entry("endpoint_generation".to_owned())
                .or_insert_with(|| json!(ep_gen));
        }
    }
    normalized
}

fn handle_remote_ls(
    selector: &ResolvedDeviceSelector,
    endpoint_selector: Option<&str>,
    show_all: bool,
    limit: Option<usize>,
    canonical_target: &str,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let namespace = if endpoint_selector.is_some() {
        "endpoint"
    } else {
        "all"
    };
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "ls",
        selector,
        endpoint_selector,
        namespace,
        endpoint_selector,
        canonical_target,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let audited_target = match endpoint_selector {
        Some(ep) => format!("{}/{ep}", target_device.device_id),
        None => target_device.device_id.clone(),
    };
    let effective_limit = limit.unwrap_or(HM_LIST_DEFAULT_LIMIT);
    let use_core_method =
        endpoint_selector.is_none() || endpoint_selector == Some(CORE_BUILTIN_ALIAS);

    let (method, params) = if use_core_method {
        let mut p = Map::new();
        p.insert("all".to_owned(), json!(show_all));
        p.insert("limit".to_owned(), json!(effective_limit));
        (CORE_TERMINALS_LIST_METHOD, Value::Object(p))
    } else {
        let mut p = Map::new();
        if let Some(alias) = endpoint_selector {
            p.insert("backend_instance".to_owned(), json!(alias));
        }
        p.insert("limit".to_owned(), json!(effective_limit));
        (TERMINAL_LIST_METHOD, Value::Object(p))
    };

    let mut args = Map::new();
    args.insert("method".to_owned(), json!(method));
    args.insert("params".to_owned(), params);

    let (mut raw, route) = match execute_remote_readonly_tool_call(
        "ls",
        &audited_target,
        cfg,
        selector,
        &target_device,
        "herdr_call",
        args,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }

    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
        return project_tool_response("ls", Some(&audited_target), raw, format);
    }

    if use_core_method {
        let core_id = raw
            .get("core")
            .and_then(|c| c.get("core_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let endpoint_gen = raw
            .get("core")
            .and_then(|c| c.get("target_ref"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let normalized_terminals: Vec<Value> = raw
            .get("terminals")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        normalize_remote_core_list_item(
                            item,
                            core_id.as_deref(),
                            endpoint_gen.as_deref(),
                            &target_device.device_id,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let count = normalized_terminals.len();
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("terminals".to_owned(), Value::Array(normalized_terminals));
            obj.insert("count".to_owned(), json!(count));
            obj.insert("all".to_owned(), json!(show_all));
            obj.insert("metadata_only".to_owned(), json!(true));
            if let Some(cid) = core_id {
                obj.entry("endpoint_identity".to_owned())
                    .or_insert_with(|| json!(cid));
            }
            if let Some(ep_gen) = endpoint_gen {
                obj.entry("endpoint_generation".to_owned())
                    .or_insert_with(|| json!(ep_gen));
            }
        }
    } else if let Some(obj) = raw.as_object_mut() {
        if let Some(items) = obj.get_mut("terminals").and_then(Value::as_array_mut) {
            for item in items.iter_mut() {
                strip_list_body_fields(item);
                if let Some(item_obj) = item.as_object_mut()
                    && let Some(t) = item_obj
                        .get("target")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                {
                    item_obj.insert(
                        "device_target".to_owned(),
                        json!(format!("{}/{t}", target_device.device_id)),
                    );
                }
            }
        }
        let count = obj
            .get("terminals")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        obj.insert("count".to_owned(), json!(count));
        obj.insert("all".to_owned(), json!(show_all));
        obj.insert("metadata_only".to_owned(), json!(true));
    }

    attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
    project_tool_response("ls", Some(&audited_target), raw, format)
}

enum ResolvedRemoteTarget {
    Core {
        address: String,
        pinned_core_id: Option<String>,
        pinned_endpoint_generation: Option<String>,
        pinned_created_ms: Option<u64>,
    },
    NonCore {
        canonical_target: Option<String>,
        terminal_ref: Option<String>,
        endpoint_alias: Option<String>,
    },
}

fn resolve_remote_target_for_device(
    command: &str,
    remote: &RemoteSingleTarget,
    endpoint_flag: Option<&str>,
    target_device: &ResolvedInventoryDevice,
    audited_target: &str,
    format: OutputFormat,
) -> Result<ResolvedRemoteTarget, HmResponse> {
    let local = remote.local_target.as_str();
    if local.starts_with("herdr_ref_") {
        let Some(decoded) = device_refs::decode_device_ref(local) else {
            return Err(invalid_target_response(
                command,
                Some(audited_target),
                "malformed device-bound 'herdr_ref_*' reference",
                "Pass a valid target ('<device>/t7', '<device>/core:t7', '<device>/tui:w1:p1') or opaque reference belonging to the target device.",
                format,
            ));
        };
        if decoded.device_id != target_device.device_id {
            let raw = json!({
                "ok": false,
                "code": "device_ref_conflict",
                "runtime": "hm",
                "delivery_state": "not_delivered",
                "retryable": false,
                "fallback_allowed": false,
                "message": format!(
                    "opaque reference belongs to device '{}', which conflicts with selected device '{}'",
                    decoded.device_id, target_device.device_id
                ),
            });
            return Err(project_tool_response(
                command,
                Some(audited_target),
                raw,
                format,
            ));
        }
        let Some(pane_id) = decoded.pane_id else {
            return Err(invalid_target_response(
                command,
                Some(audited_target),
                "workspace 'herdr_ref_*' cannot be used as a single terminal target",
                "Pass a pane reference or explicit terminal target.",
                format,
            ));
        };
        return Ok(ResolvedRemoteTarget::NonCore {
            canonical_target: Some(format!("tui:{pane_id}")),
            terminal_ref: None,
            endpoint_alias: Some(TUI_BUILTIN_ALIAS.to_owned()),
        });
    }

    if local.starts_with(CORE_REF_PREFIX) {
        let parsed = core_terminal::parse_core_terminal_ref(local).map_err(|err| {
            invalid_target_response(
                command,
                Some(audited_target),
                err.message,
                "Pass a valid core_ref_v1 reference returned by 'hm ls' or 'hm get'.",
                format,
            )
        })?;
        return Ok(ResolvedRemoteTarget::Core {
            address: parsed.address,
            pinned_core_id: Some(parsed.endpoint_identity),
            pinned_endpoint_generation: Some(parsed.endpoint_generation),
            pinned_created_ms: Some(parsed.created_ms),
        });
    }

    if local.starts_with("core:") {
        let address = core_terminal::parse_core_target(local).map_err(|err| {
            invalid_target_response(
                command,
                Some(audited_target),
                err.message,
                "Use '<device>/t7' or '<device>/core:t7'.",
                format,
            )
        })?;
        return Ok(ResolvedRemoteTarget::Core {
            address,
            pinned_core_id: None,
            pinned_endpoint_generation: None,
            pinned_created_ms: None,
        });
    }

    if local.starts_with(TUI_REF_PREFIX)
        || local.starts_with("tmux_ref_v1|")
        || local.starts_with("rex_ref_v1|")
    {
        let inferred_ep = if local.starts_with(TUI_REF_PREFIX) {
            Some(TUI_BUILTIN_ALIAS.to_owned())
        } else {
            endpoint_flag.map(str::to_owned)
        };
        return Ok(ResolvedRemoteTarget::NonCore {
            canonical_target: None,
            terminal_ref: Some(local.to_owned()),
            endpoint_alias: inferred_ep,
        });
    }

    if local.starts_with("tui:") || local.starts_with("tmux:") || local.starts_with("rex:") {
        let inferred_ep = if local.starts_with("tui:") {
            Some(TUI_BUILTIN_ALIAS.to_owned())
        } else {
            endpoint_flag.map(str::to_owned)
        };
        return Ok(ResolvedRemoteTarget::NonCore {
            canonical_target: Some(local.to_owned()),
            terminal_ref: None,
            endpoint_alias: inferred_ep,
        });
    }

    // Bare short address (`device/t7` or `--on device t7`) maps to remote Core `t7`.
    let canonical = format!("core:{local}");
    let address = core_terminal::parse_core_target(&canonical).map_err(|err| {
        invalid_target_response(
            command,
            Some(audited_target),
            err.message,
            "Use '<device>/t7', '<device>/core:t7', '<device>/tui:w1:p1', '<device>/tmux:%0', or '<device>/rex:...'.",
            format,
        )
    })?;
    Ok(ResolvedRemoteTarget::Core {
        address,
        pinned_core_id: None,
        pinned_endpoint_generation: None,
        pinned_created_ms: None,
    })
}

fn handle_remote_get(
    remote: &RemoteSingleTarget,
    endpoint_flag: Option<&str>,
    expected_generation: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "get",
        &remote.device,
        Some(&remote.local_target),
        remote.target_namespace,
        endpoint_flag,
        &remote.canonical_target,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let audited_target = format!("{}/{}", target_device.device_id, remote.local_target);
    let resolved_target = match resolve_remote_target_for_device(
        "get",
        remote,
        endpoint_flag,
        &target_device,
        &audited_target,
        format,
    ) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    match resolved_target {
        ResolvedRemoteTarget::Core {
            address,
            pinned_core_id,
            pinned_endpoint_generation,
            pinned_created_ms,
        } => {
            let mut params = Map::new();
            params.insert("terminal".to_owned(), json!(address));
            if let Some(expected) = expected_generation
                && expected.starts_with("unix:")
            {
                params.insert("expected_core_target".to_owned(), json!(expected));
            }
            let mut args = Map::new();
            args.insert("method".to_owned(), json!(CORE_TERMINALS_GET_METHOD));
            args.insert("params".to_owned(), Value::Object(params));

            let (mut raw, route) = match execute_remote_readonly_tool_call(
                "get",
                &audited_target,
                cfg,
                &remote.device,
                &target_device,
                "herdr_call",
                args,
                format,
                ctx,
            ) {
                Ok(res) => res,
                Err(resp) => return resp,
            };

            if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
                core_obj.remove("socket_path");
            }
            if raw.get("ok").and_then(Value::as_bool) != Some(true) {
                attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
                return project_tool_response("get", Some(&audited_target), raw, format);
            }

            let core_id = raw
                .get("core")
                .and_then(|c| c.get("core_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let endpoint_gen = raw
                .get("core")
                .and_then(|c| c.get("target_ref"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let term_obj = raw
                .get("terminal")
                .and_then(|v| {
                    v.get("terminal")
                        .filter(|inner| inner.is_object())
                        .or(Some(v))
                })
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            let term_addr = term_obj
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or(&address)
                .to_owned();
            let created_ms = term_obj.get("created_ms").and_then(Value::as_u64);

            if let Some(ref expected_cid) = pinned_core_id
                && core_id.as_deref() != Some(expected_cid.as_str())
            {
                let mut err = json!({
                    "ok": false,
                    "code": "stale_target",
                    "runtime": "herdr-core",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": "remote Core endpoint identity does not match terminal_ref",
                });
                attach_remote_audit_metadata(&mut err, cfg, &remote.device, &target_device, &route);
                return project_tool_response("get", Some(&audited_target), err, format);
            }
            if let Some(expected_created) = pinned_created_ms
                && created_ms != Some(expected_created)
            {
                let mut err = json!({
                    "ok": false,
                    "code": "stale_target",
                    "runtime": "herdr-core",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": "remote Core terminal creation timestamp does not match terminal_ref",
                });
                attach_remote_audit_metadata(&mut err, cfg, &remote.device, &target_device, &route);
                return project_tool_response("get", Some(&audited_target), err, format);
            }

            let object_gen = match (core_id.as_deref(), created_ms) {
                (Some(cid), Some(ms)) => Some(format!("{cid}:{term_addr}:{ms}")),
                _ => None,
            };
            let terminal_ref = match (core_id.as_deref(), endpoint_gen.as_deref(), created_ms) {
                (Some(cid), Some(ep_gen), Some(ms)) => Some(format!(
                    "{CORE_REF_PREFIX}{CORE_BUILTIN_ALIAS}|{cid}|{ep_gen}|{term_addr}|{ms}"
                )),
                _ => None,
            };
            if let Some(expected) = expected_generation {
                let matches_ep = endpoint_gen.as_deref() == Some(expected);
                let matches_obj = object_gen.as_deref() == Some(expected);
                if !matches_ep && !matches_obj {
                    let mut err = json!({
                        "ok": false,
                        "code": "stale_generation",
                        "runtime": "herdr-core",
                        "delivery_state": "not_delivered",
                        "retryable": false,
                        "fallback_allowed": false,
                        "message": "remote Core endpoint/object generation does not match --expected-generation",
                        "endpoint_identity": core_id,
                        "endpoint_generation": endpoint_gen,
                        "object_generation": object_gen,
                    });
                    attach_remote_audit_metadata(
                        &mut err,
                        cfg,
                        &remote.device,
                        &target_device,
                        &route,
                    );
                    return project_tool_response("get", Some(&audited_target), err, format);
                }
            }

            let ep_changed = pinned_endpoint_generation
                .as_deref()
                .is_some_and(|prev| endpoint_gen.as_deref() != Some(prev));

            let mut projected = Map::new();
            projected.insert("ok".to_owned(), json!(true));
            projected.insert("runtime".to_owned(), json!("herdr-core"));
            projected.insert("backend_instance".to_owned(), json!(CORE_BUILTIN_ALIAS));
            projected.insert("target".to_owned(), json!(format!("core:{term_addr}")));
            projected.insert(
                "device_target".to_owned(),
                json!(format!("{}/core:{term_addr}", target_device.device_id)),
            );
            projected.insert("address".to_owned(), json!(term_addr));
            if let Some(cid) = core_id {
                projected.insert("endpoint_identity".to_owned(), json!(cid));
            }
            if let Some(ep_gen) = endpoint_gen {
                projected.insert("endpoint_generation".to_owned(), json!(ep_gen));
            }
            if let Some(obj_gen) = object_gen {
                projected.insert("object_generation".to_owned(), json!(obj_gen));
            }
            if let Some(tref) = terminal_ref {
                projected.insert("terminal_ref".to_owned(), json!(tref));
            }
            projected.insert("endpoint_generation_changed".to_owned(), json!(ep_changed));
            projected.insert(
                "previous_endpoint_generation".to_owned(),
                if ep_changed {
                    json!(pinned_endpoint_generation)
                } else {
                    Value::Null
                },
            );
            for (k, v) in term_obj {
                if k != "socket_path" {
                    projected.entry(k).or_insert(v);
                }
            }
            if let Some(core_meta) = raw.get("core") {
                projected.insert("core".to_owned(), core_meta.clone());
            }

            let mut projected_val = Value::Object(projected);
            attach_remote_audit_metadata(
                &mut projected_val,
                cfg,
                &remote.device,
                &target_device,
                &route,
            );
            project_tool_response("get", Some(&audited_target), projected_val, format)
        }
        ResolvedRemoteTarget::NonCore {
            canonical_target,
            terminal_ref,
            endpoint_alias,
        } => {
            let mut params = Map::new();
            if let Some(alias) = endpoint_alias.as_deref() {
                params.insert("backend_instance".to_owned(), json!(alias));
            }
            params.insert("limit".to_owned(), json!(HM_LIST_MAX_LIMIT));
            let mut args = Map::new();
            args.insert("method".to_owned(), json!(TERMINAL_LIST_METHOD));
            args.insert("params".to_owned(), Value::Object(params));

            let (mut raw, route) = match execute_remote_readonly_tool_call(
                "get",
                &audited_target,
                cfg,
                &remote.device,
                &target_device,
                "herdr_call",
                args,
                format,
                ctx,
            ) {
                Ok(res) => res,
                Err(resp) => return resp,
            };

            if raw.get("ok").and_then(Value::as_bool) != Some(true) {
                attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
                return project_tool_response("get", Some(&audited_target), raw, format);
            }

            let found = raw
                .get("terminals")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items.iter().find(|item| {
                        let match_ref = terminal_ref.as_deref().is_some_and(|r| {
                            item.get("terminal_ref").and_then(Value::as_str) == Some(r)
                        });
                        let match_target = canonical_target
                            .as_deref()
                            .is_some_and(|t| item.get("target").and_then(Value::as_str) == Some(t));
                        match_ref || match_target
                    })
                })
                .cloned();

            let Some(mut item) = found else {
                let mut err = json!({
                    "ok": false,
                    "code": "terminal_not_found",
                    "runtime": raw.get("runtime").cloned().unwrap_or_else(|| json!("terminal")),
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": format!(
                        "terminal '{}' was not found on remote device '{}' ({})",
                        sanitize_for_message(&remote.local_target),
                        target_device.device_id,
                        target_device.name
                    ),
                });
                attach_remote_audit_metadata(&mut err, cfg, &remote.device, &target_device, &route);
                return project_tool_response("get", Some(&audited_target), err, format);
            };

            strip_list_body_fields(&mut item);
            if let Some(expected) = expected_generation {
                let ep_gen = item.get("endpoint_generation").and_then(Value::as_str);
                let obj_gen = item.get("object_generation").and_then(Value::as_str);
                if ep_gen != Some(expected) && obj_gen != Some(expected) {
                    let mut err = json!({
                        "ok": false,
                        "code": "stale_generation",
                        "runtime": item.get("runtime").cloned().unwrap_or_else(|| json!("terminal")),
                        "delivery_state": "not_delivered",
                        "retryable": false,
                        "fallback_allowed": false,
                        "message": "remote terminal generation does not match --expected-generation",
                    });
                    attach_remote_audit_metadata(
                        &mut err,
                        cfg,
                        &remote.device,
                        &target_device,
                        &route,
                    );
                    return project_tool_response("get", Some(&audited_target), err, format);
                }
            }
            if let Some(obj) = item.as_object_mut() {
                obj.insert("ok".to_owned(), json!(true));
                if let Some(t) = obj.get("target").and_then(Value::as_str).map(str::to_owned) {
                    obj.insert(
                        "device_target".to_owned(),
                        json!(format!("{}/{t}", target_device.device_id)),
                    );
                }
            }
            attach_remote_audit_metadata(&mut item, cfg, &remote.device, &target_device, &route);
            project_tool_response("get", Some(&audited_target), item, format)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_remote_read(
    remote: &RemoteSingleTarget,
    endpoint_flag: Option<&str>,
    history: bool,
    lines: Option<usize>,
    max_bytes: Option<usize>,
    expected_generation: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "read",
        &remote.device,
        Some(&remote.local_target),
        remote.target_namespace,
        endpoint_flag,
        &remote.canonical_target,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let audited_target = format!("{}/{}", target_device.device_id, remote.local_target);
    let resolved_target = match resolve_remote_target_for_device(
        "read",
        remote,
        endpoint_flag,
        &target_device,
        &audited_target,
        format,
    ) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let source = if history {
        ReadSource::History
    } else {
        ReadSource::Visible
    };
    let effective_lines = lines.unwrap_or(HC_TERMINAL_READ_DEFAULT_LINES as usize);
    let effective_max_bytes = max_bytes.unwrap_or(HC_TERMINAL_READ_DEFAULT_MAX_BYTES);

    match resolved_target {
        ResolvedRemoteTarget::Core {
            address,
            pinned_core_id,
            pinned_endpoint_generation,
            ..
        } => {
            let mut params = Map::new();
            params.insert("terminal".to_owned(), json!(address));
            params.insert("lines".to_owned(), json!(effective_lines));
            params.insert("max_bytes".to_owned(), json!(effective_max_bytes));
            let mut args = Map::new();
            args.insert("method".to_owned(), json!(CORE_TERMINALS_READ_METHOD));
            args.insert("params".to_owned(), Value::Object(params));

            let (mut raw, route) = match execute_remote_readonly_tool_call(
                "read",
                &audited_target,
                cfg,
                &remote.device,
                &target_device,
                "herdr_call",
                args,
                format,
                ctx,
            ) {
                Ok(res) => res,
                Err(resp) => return resp,
            };

            if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
                core_obj.remove("socket_path");
            }
            if raw.get("ok").and_then(Value::as_bool) != Some(true) {
                attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
                return project_tool_response("read", Some(&audited_target), raw, format);
            }

            let core_id = raw
                .get("core")
                .and_then(|c| c.get("core_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let endpoint_gen = raw
                .get("core")
                .and_then(|c| c.get("target_ref"))
                .and_then(Value::as_str)
                .map(str::to_owned);

            if let Some(ref expected_cid) = pinned_core_id
                && core_id.as_deref() != Some(expected_cid.as_str())
            {
                let mut err = json!({
                    "ok": false,
                    "code": "stale_target",
                    "runtime": "herdr-core",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": "remote Core endpoint identity does not match terminal_ref",
                });
                attach_remote_audit_metadata(&mut err, cfg, &remote.device, &target_device, &route);
                return project_tool_response("read", Some(&audited_target), err, format);
            }
            if let Some(expected) = expected_generation
                && endpoint_gen.as_deref() != Some(expected)
            {
                let mut err = json!({
                    "ok": false,
                    "code": "stale_generation",
                    "runtime": "herdr-core",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                    "fallback_allowed": false,
                    "message": "remote Core endpoint generation does not match --expected-generation",
                    "endpoint_identity": core_id,
                    "endpoint_generation": endpoint_gen,
                });
                attach_remote_audit_metadata(&mut err, cfg, &remote.device, &target_device, &route);
                return project_tool_response("read", Some(&audited_target), err, format);
            }

            let ep_changed = pinned_endpoint_generation
                .as_deref()
                .is_some_and(|prev| endpoint_gen.as_deref() != Some(prev));

            if let Some(obj) = raw.as_object_mut() {
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let lines_returned = if text.is_empty() {
                    0
                } else {
                    text.lines().count()
                };
                let bytes_returned = obj
                    .get("returned_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(text.len() as u64);
                let truncated = obj
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let complete = obj
                    .get("complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(!truncated);
                let status = if truncated {
                    "truncated"
                } else if complete {
                    "ok"
                } else {
                    "partial"
                };
                obj.insert("target".to_owned(), json!(format!("core:{address}")));
                obj.insert(
                    "device_target".to_owned(),
                    json!(format!("{}/core:{address}", target_device.device_id)),
                );
                obj.entry("backend_instance".to_owned())
                    .or_insert_with(|| json!(CORE_BUILTIN_ALIAS));
                if let Some(cid) = core_id {
                    obj.entry("endpoint_identity".to_owned())
                        .or_insert_with(|| json!(cid));
                }
                if let Some(ep_gen) = endpoint_gen {
                    obj.entry("endpoint_generation".to_owned())
                        .or_insert_with(|| json!(ep_gen));
                }
                obj.entry("requested_source".to_owned())
                    .or_insert_with(|| json!(source.as_str()));
                obj.entry("lines_returned".to_owned())
                    .or_insert_with(|| json!(lines_returned));
                obj.entry("bytes_returned".to_owned())
                    .or_insert_with(|| json!(bytes_returned));
                obj.entry("status".to_owned())
                    .or_insert_with(|| json!(status));
                obj.insert("endpoint_generation_changed".to_owned(), json!(ep_changed));
                obj.insert(
                    "previous_endpoint_generation".to_owned(),
                    if ep_changed {
                        json!(pinned_endpoint_generation)
                    } else {
                        Value::Null
                    },
                );
            }

            attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
            project_tool_response("read", Some(&audited_target), raw, format)
        }
        ResolvedRemoteTarget::NonCore {
            canonical_target,
            terminal_ref,
            endpoint_alias,
        } => {
            let mut params = Map::new();
            if let Some(target) = canonical_target {
                params.insert("target".to_owned(), json!(target));
            }
            if let Some(tref) = terminal_ref {
                params.insert("terminal_ref".to_owned(), json!(tref));
            }
            if let Some(alias) = endpoint_alias {
                params.insert("backend_instance".to_owned(), json!(alias));
            }
            if let Some(expected) = expected_generation {
                params.insert("expected_generation".to_owned(), json!(expected));
            }
            params.insert("source".to_owned(), json!(source.as_str()));
            params.insert("lines".to_owned(), json!(effective_lines));
            params.insert("max_bytes".to_owned(), json!(effective_max_bytes));

            let mut args = Map::new();
            args.insert("method".to_owned(), json!(TERMINAL_READ_METHOD));
            args.insert("params".to_owned(), Value::Object(params));

            let (mut raw, route) = match execute_remote_readonly_tool_call(
                "read",
                &audited_target,
                cfg,
                &remote.device,
                &target_device,
                "herdr_call",
                args,
                format,
                ctx,
            ) {
                Ok(res) => res,
                Err(resp) => return resp,
            };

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
                    && let Some(detail) =
                        obj.insert("endpoint_generation".to_owned(), json!(gen_str))
                {
                    obj.insert("endpoint_generation_detail".to_owned(), detail);
                }
            }

            attach_remote_audit_metadata(&mut raw, cfg, &remote.device, &target_device, &route);
            project_tool_response("read", Some(&audited_target), raw, format)
        }
    }
}

fn handle_remote_schema(
    selector: &ResolvedDeviceSelector,
    query_str: &str,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "schema",
        selector,
        None,
        "none",
        None,
        &selector.normalized_device,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let audited_target = target_device.device_id.clone();
    let mut args = Map::new();
    if !query_str.is_empty() {
        args.insert("query".to_owned(), json!(query_str));
    }

    let (mut raw, route) = match execute_remote_readonly_tool_call(
        "schema",
        &audited_target,
        cfg,
        selector,
        &target_device,
        "herdr_methods",
        args,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
        return project_tool_response("schema", Some(&audited_target), raw, format);
    }

    let is_core_schema = raw.get("herdr_core").is_some_and(Value::is_object);
    let (hello_methods, has_complete_hello_methods) = if is_core_schema {
        collect_core_schema_hello_methods(&mut raw, query_str)
    } else {
        (BTreeSet::new(), false)
    };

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
    let capabilities = if is_core_schema && query_str.is_empty() {
        Some(RuntimeCapabilities::from_herdr_core_methods(&hello_methods).as_json())
    } else {
        None
    };

    if let Some(obj) = raw.as_object_mut() {
        if is_core_schema {
            obj.insert("runtime".to_owned(), json!("herdr-core"));
            obj.insert("endpoint_identity".to_owned(), endpoint_identity);
            obj.insert("endpoint_generation".to_owned(), endpoint_generation);
            obj.insert(
                "terminal_capabilities".to_owned(),
                terminal_router::core_endpoint_capabilities_json(
                    false,
                    has_complete_hello_methods.then_some(&hello_methods),
                ),
            );
            if let Some(caps) = capabilities {
                obj.insert("runtime_capabilities".to_owned(), caps);
            }
        } else {
            obj.entry("runtime".to_owned())
                .or_insert_with(|| json!("herdr-tui"));
        }
        obj.insert("query".to_owned(), json!(query_str));
    }

    attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
    project_tool_response("schema", Some(&audited_target), raw, format)
}

fn handle_remote_status(
    selector: &ResolvedDeviceSelector,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    let (cfg, target_device) = match resolve_enrolled_target_device(
        "status",
        selector,
        None,
        "none",
        None,
        &selector.normalized_device,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let audited_target = target_device.device_id.clone();
    let mut args = Map::new();
    args.insert("method".to_owned(), json!(CORE_STATUS_METHOD));
    args.insert("params".to_owned(), json!({}));

    let (mut raw, route) = match execute_remote_readonly_tool_call(
        "status",
        &audited_target,
        cfg,
        selector,
        &target_device,
        "herdr_call",
        args,
        format,
        ctx,
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if let Some(core_obj) = raw.get_mut("core").and_then(Value::as_object_mut) {
        core_obj.remove("socket_path");
    }

    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
        return project_tool_response("status", Some(&audited_target), raw, format);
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

    if let Some(obj) = raw.as_object_mut() {
        obj.insert("endpoint_identity".to_owned(), endpoint_identity);
        obj.insert("endpoint_generation".to_owned(), endpoint_generation);
        obj.insert("core_status".to_owned(), json!("reachable"));
        obj.insert(
            "link_health".to_owned(),
            json!(format!(
                "{} (health={})",
                target_device.connection, target_device.health
            )),
        );
        // Permissions on the remote device are not probed by `core.status`.
        obj.insert("ready".to_owned(), json!(false));
        obj.insert(
            "readiness_note".to_owned(),
            json!("remote Core endpoint responded and device inventory is online; remote permission state is unknown in this status check"),
        );
    }

    attach_remote_audit_metadata(&mut raw, cfg, selector, &target_device, &route);
    project_tool_response("status", Some(&audited_target), raw, format)
}

fn format_remote_device_text_line(payload: &Value) -> Option<String> {
    let data = payload.get("data").and_then(Value::as_object)?;
    let target_device = data.get("target_device").and_then(Value::as_object)?;
    let device_id = target_device
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let device_name = target_device
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| target_device.get("selector").and_then(Value::as_str))
        .unwrap_or("-");
    let route = data
        .get("route")
        .and_then(|r| r.get("transport"))
        .and_then(Value::as_str)
        .unwrap_or("none");
    let source_id = data
        .get("source_device")
        .and_then(|s| s.get("device_id"))
        .and_then(Value::as_str);
    match source_id {
        Some(src) => Some(format!(
            "device={device_id} ({device_name}) route={route} source_device={src}"
        )),
        None => Some(format!("device={device_id} ({device_name}) route={route}")),
    }
}

#[path = "hm_daily.rs"]
mod daily;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| (*s).to_owned()).collect()
    }

    /// user hm command | Given the managed Windows hm.cmd prepends its internal marker | When process dispatch resolves herdr-mcp.exe plus that marker and `help` | Then the marker is stripped and hm returns hm help.
    #[test]
    fn user_hm_cmd_marker_routes_to_hm_command_tree() {
        let argv = vec![HM_CMD_DISPATCH_ARG.to_owned(), "help".to_owned()];
        assert!(
            crate::cli::parse(argv.clone()).is_err(),
            "the internal marker must not be a public argument"
        );

        let dispatch = resolve_dispatch(Some(OsStr::new("herdr-mcp.exe")), &argv);
        let Dispatch::Hm(hm_args) = dispatch else {
            panic!("the marker must enter the hm command tree");
        };
        assert_eq!(hm_args, vec!["help".to_owned()]);
        assert_eq!(
            resolve_dispatch(Some(OsStr::new("hm")), &argv),
            Dispatch::Hm(hm_args.clone())
        );

        let response = execute(&hm_args, false);
        assert_eq!(response.exit_code, exit_code::OK);
        assert!(response.stdout.contains("Terminals"));
    }

    /// user herdr-mcp command | Given a normal public invocation with no leading marker | When process dispatch resolves the same argv | Then arguments stay unchanged and the public CLI still parses them.
    #[test]
    fn user_public_cli_args_unchanged_without_hm_marker() {
        let argv = vec!["--help".to_owned()];
        assert_eq!(
            resolve_dispatch(Some(OsStr::new("herdr-mcp.exe")), &argv),
            Dispatch::Public
        );
        assert_eq!(
            crate::cli::parse(argv).unwrap().command,
            crate::cli::Command::Help {
                section: crate::cli::HelpSection::General
            }
        );

        let shifted = vec!["status".to_owned(), HM_CMD_DISPATCH_ARG.to_owned()];
        assert_eq!(resolve_dispatch(None, &shifted), Dispatch::Public);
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
        let planned_piped = execute(&args(&["templates"]), false);
        assert_eq!(
            planned_piped.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(planned_piped.format, OutputFormat::Json);
        assert_eq!(planned_piped.payload["ok"], json!(false));
        assert_eq!(planned_piped.payload["code"], json!("unsupported"));
        assert_eq!(planned_piped.payload["target"], Value::Null);
        assert_eq!(
            planned_piped.payload["delivery_state"],
            json!("not_delivered")
        );
        assert!(planned_piped.stderr.is_empty());

        let planned_tty = execute(&args(&["templates"]), true);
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
    pub(crate) mod fake_core {
        use super::*;
        use std::ffi::OsString;
        use std::io::{BufRead, BufReader, ErrorKind, Write};
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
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
        pub struct FakeCoreState {
            pub core_id: String,
            pub methods: Vec<String>,
            pub terminals: Vec<Value>,
            pub hidden_finished: u64,
            pub screen_by_addr: Vec<(String, String)>,
        }

        #[derive(Debug, Clone, Default)]
        pub struct FakeCoreWriteExt {
            pub layout_doc: Value,
            pub next_seq: u64,
            pub drop_on_method: Option<String>,
            pub timeout_on_method: Option<String>,
            pub read_replies: std::collections::VecDeque<String>,
            pub recorded_sends: Vec<Value>,
            pub recorded_keys: Vec<Value>,
            pub recorded_puts: Vec<Value>,
            pub recorded_kills: Vec<Value>,
            pub put_omit_bytes: bool,
            pub put_wrong_bytes: Option<u64>,
            /// Reply body for `templates.list`; empty means "no templates".
            pub templates: Vec<Value>,
            /// Reply body for `machine.list`; empty means "no machines".
            pub machines: Vec<Value>,
            /// Queued replies for `machine.exec` (popped FIFO; default ok=0 if empty).
            pub machine_exec_replies: std::collections::VecDeque<Value>,
            /// Simulated remote files keyed by `(machine_name, path)`.
            pub remote_files: std::collections::HashMap<(String, String), String>,
            pub recorded_machine_execs: Vec<Value>,
            pub recorded_file_reads: Vec<Value>,
            pub recorded_file_writes: Vec<Value>,
            pub recorded_file_edits: Vec<Value>,
            /// When set, `templates.list` answers with this JSON-RPC error message
            /// instead of a template list (probe failure with a live stream).
            pub templates_error: Option<String>,
            /// When set, `templates.list` stalls in the middle of its reply line:
            /// only a fragment without a trailing newline is written, and the rest
            /// is written when the next request arrives on that same connection.
            /// Models a probe whose read deadline expires half-way through the
            /// reply.
            pub templates_hold_partial: bool,
        }

        pub struct FakeCoreServer {
            pub state: Arc<Mutex<FakeCoreState>>,
            pub write: Arc<Mutex<FakeCoreWriteExt>>,
            pub business_rpcs: Arc<AtomicUsize>,
            pub run_rpcs: Arc<AtomicUsize>,
            pub send_rpcs: Arc<AtomicUsize>,
            pub keys_rpcs: Arc<AtomicUsize>,
            pub machine_exec_rpcs: Arc<AtomicUsize>,
            pub file_read_rpcs: Arc<AtomicUsize>,
            pub file_write_rpcs: Arc<AtomicUsize>,
            pub file_edit_rpcs: Arc<AtomicUsize>,
            shutdown: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl FakeCoreServer {
            pub fn start(socket_path: &Path, state: FakeCoreState) -> Self {
                Self::start_with_write(socket_path, state, FakeCoreWriteExt::default())
            }

            pub fn start_with_write(
                socket_path: &Path,
                state: FakeCoreState,
                write: FakeCoreWriteExt,
            ) -> Self {
                let listener = UnixListener::bind(socket_path).expect("bind fake core socket");
                Self::from_listener(listener, state, write)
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
                Self::from_listener(listener, state, FakeCoreWriteExt::default())
            }

            fn from_listener(
                listener: UnixListener,
                state: FakeCoreState,
                write: FakeCoreWriteExt,
            ) -> Self {
                listener
                    .set_nonblocking(true)
                    .expect("set fake core listener nonblocking");
                let state = Arc::new(Mutex::new(state));
                let write = Arc::new(Mutex::new(write));
                let business_rpcs = Arc::new(AtomicUsize::new(0));
                let run_rpcs = Arc::new(AtomicUsize::new(0));
                let send_rpcs = Arc::new(AtomicUsize::new(0));
                let keys_rpcs = Arc::new(AtomicUsize::new(0));
                let machine_exec_rpcs = Arc::new(AtomicUsize::new(0));
                let file_read_rpcs = Arc::new(AtomicUsize::new(0));
                let file_write_rpcs = Arc::new(AtomicUsize::new(0));
                let file_edit_rpcs = Arc::new(AtomicUsize::new(0));
                let shutdown = Arc::new(AtomicBool::new(false));

                let state_bg = Arc::clone(&state);
                let write_bg = Arc::clone(&write);
                let business_bg = Arc::clone(&business_rpcs);
                let run_bg = Arc::clone(&run_rpcs);
                let send_bg = Arc::clone(&send_rpcs);
                let keys_bg = Arc::clone(&keys_rpcs);
                let machine_exec_bg = Arc::clone(&machine_exec_rpcs);
                let file_read_bg = Arc::clone(&file_read_rpcs);
                let file_write_bg = Arc::clone(&file_write_rpcs);
                let file_edit_bg = Arc::clone(&file_edit_rpcs);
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
                        // Tail of a deliberately half-written `templates.list` reply,
                        // flushed when the next request arrives on this connection.
                        let mut held_templates_suffix: Option<&'static str> = None;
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
                            let timeout_match =
                                write_bg.lock().unwrap().timeout_on_method.as_deref()
                                    == Some(method);
                            let reply = if method == "hello" {
                                if timeout_match {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32000,
                                            "message": "simulated timeout on hello",
                                            "data": { "kind": "timeout" },
                                        }
                                    })
                                } else {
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
                                }
                            } else {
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
                                    "machine.exec" => {
                                        machine_exec_bg.fetch_add(1, Ordering::SeqCst);
                                    }
                                    "file.read" => {
                                        file_read_bg.fetch_add(1, Ordering::SeqCst);
                                    }
                                    "file.write" => {
                                        file_write_bg.fetch_add(1, Ordering::SeqCst);
                                    }
                                    "file.edit" => {
                                        file_edit_bg.fetch_add(1, Ordering::SeqCst);
                                    }
                                    _ => {}
                                }
                                if write_bg.lock().unwrap().drop_on_method.as_deref()
                                    == Some(method)
                                {
                                    // Simulate a lost response after the server received the request.
                                    drop(stream);
                                    break;
                                }
                                match method {
                                    _ if timeout_match => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32000,
                                            "message": format!("simulated timeout on {method}"),
                                            "data": { "kind": "timeout" },
                                        }
                                    }),
                                    "templates.list"
                                        if write_bg.lock().unwrap().templates_hold_partial =>
                                    {
                                        let _ = stream.write_all(
                                            format!(
                                                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"templates\":[",
                                                id.as_u64().unwrap_or_default(),
                                            )
                                            .as_bytes(),
                                        );
                                        let _ = stream.flush();
                                        held_templates_suffix =
                                            Some("{\"name\":\"held-template\"}]}}\n");
                                        continue;
                                    }
                                    "templates.list" => {
                                        let error =
                                            write_bg.lock().unwrap().templates_error.clone();
                                        match error {
                                            Some(message) => json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32603,
                                                    "message": message,
                                                    "data": { "kind": "config" },
                                                }
                                            }),
                                            None => json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "templates": write_bg.lock().unwrap().templates.clone(),
                                                }
                                            }),
                                        }
                                    }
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
                                    "machine.list" => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "machines": write_bg.lock().unwrap().machines.clone(),
                                        }
                                    }),
                                    "machine.exec" => {
                                        use base64::Engine as _;
                                        let mut wg = write_bg.lock().unwrap();
                                        wg.recorded_machine_execs.push(params.clone());
                                        let reply_result = wg
                                            .machine_exec_replies
                                            .pop_front()
                                            .unwrap_or_else(|| {
                                                json!({
                                                    "code": 0,
                                                    "signal": null,
                                                    "stdout": base64::engine::general_purpose::STANDARD.encode(b"hc-exec-ok\n"),
                                                    "stderr": "",
                                                    "truncated": false,
                                                    "timed_out": false,
                                                    "ms": 12,
                                                })
                                            });
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": reply_result,
                                        })
                                    }
                                    "file.read" => {
                                        let mut wg = write_bg.lock().unwrap();
                                        wg.recorded_file_reads.push(params.clone());
                                        let on = params
                                            .get("on")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        let path = params
                                            .get("path")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        if let Some(content) =
                                            wg.remote_files.get(&(on, path.clone()))
                                        {
                                            let lines: Vec<&str> =
                                                content.split_inclusive('\n').collect();
                                            let total_lines = lines.len() as u64;
                                            let offset = params
                                                .get("offset")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(1)
                                                .max(1)
                                                as usize;
                                            let limit = params
                                                .get("limit")
                                                .and_then(Value::as_u64)
                                                .map(|v| v as usize);
                                            let start_idx = offset.saturating_sub(1);
                                            let (text, first, last) = if start_idx >= lines.len() {
                                                (
                                                    String::new(),
                                                    offset as u64,
                                                    offset.saturating_sub(1) as u64,
                                                )
                                            } else {
                                                let end_idx = match limit {
                                                    Some(0) => start_idx,
                                                    Some(n) => {
                                                        start_idx.saturating_add(n).min(lines.len())
                                                    }
                                                    None => lines.len(),
                                                };
                                                if end_idx <= start_idx {
                                                    (
                                                        String::new(),
                                                        offset as u64,
                                                        offset.saturating_sub(1) as u64,
                                                    )
                                                } else {
                                                    (
                                                        lines[start_idx..end_idx].concat(),
                                                        (start_idx + 1) as u64,
                                                        end_idx as u64,
                                                    )
                                                }
                                            };
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "text": text,
                                                    "first": first,
                                                    "last": last,
                                                    "lines": total_lines,
                                                }
                                            })
                                        } else {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32000,
                                                    "message": format!("file '{path}' not found"),
                                                    "data": { "kind": "not_found" },
                                                }
                                            })
                                        }
                                    }
                                    "file.write" => {
                                        use base64::Engine as _;
                                        let mut wg = write_bg.lock().unwrap();
                                        wg.recorded_file_writes.push(params.clone());
                                        let on = params
                                            .get("on")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        let path = params
                                            .get("path")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        let data_b64 = params
                                            .get("data")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        match base64::engine::general_purpose::STANDARD
                                            .decode(data_b64)
                                        {
                                            Ok(bytes) => {
                                                let byte_len = bytes.len();
                                                let text =
                                                    String::from_utf8_lossy(&bytes).into_owned();
                                                wg.remote_files.insert((on, path.clone()), text);
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "result": {
                                                        "path": path,
                                                        "bytes": byte_len,
                                                    }
                                                })
                                            }
                                            Err(err) => json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32602,
                                                    "message": format!("invalid base64 data: {err}"),
                                                    "data": { "kind": "invalid_params" },
                                                }
                                            }),
                                        }
                                    }
                                    "file.edit" => {
                                        let mut wg = write_bg.lock().unwrap();
                                        wg.recorded_file_edits.push(params.clone());
                                        let on = params
                                            .get("on")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        let path = params
                                            .get("path")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        let edits = params
                                            .get("edits")
                                            .and_then(Value::as_array)
                                            .cloned()
                                            .unwrap_or_default();
                                        if let Some(existing) = wg
                                            .remote_files
                                            .get(&(on.clone(), path.clone()))
                                            .cloned()
                                        {
                                            let mut updated = existing;
                                            let mut edit_err = None;
                                            for edit in edits {
                                                let old = edit
                                                    .get("old")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default();
                                                let new = edit
                                                    .get("new")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or_default();
                                                if old.is_empty()
                                                    || updated.matches(old).count() != 1
                                                {
                                                    edit_err =
                                                        Some(format!("edit_failed for '{old}'"));
                                                    break;
                                                }
                                                updated = updated.replacen(old, new, 1);
                                            }
                                            if let Some(message) = edit_err {
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "error": {
                                                        "code": -32000,
                                                        "message": message,
                                                        "data": { "kind": "edit_failed" },
                                                    }
                                                })
                                            } else {
                                                let byte_len = updated.len();
                                                wg.remote_files.insert((on, path.clone()), updated);
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "result": {
                                                        "path": path,
                                                        "bytes": byte_len,
                                                    }
                                                })
                                            }
                                        } else {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32000,
                                                    "message": format!("file '{path}' not found"),
                                                    "data": { "kind": "not_found" },
                                                }
                                            })
                                        }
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
                                        let queued =
                                            write_bg.lock().unwrap().read_replies.pop_front();
                                        if let Some(body) = queued.or_else(|| {
                                            snapshot
                                                .screen_by_addr
                                                .iter()
                                                .find(|(addr, _)| addr == target)
                                                .map(|(_, body)| body.clone())
                                        }) {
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
                                    "doc.get" => {
                                        let layout_doc =
                                            write_bg.lock().unwrap().layout_doc.clone();
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": layout_doc,
                                        })
                                    }
                                    "terminal.run" => {
                                        let seq = {
                                            let mut wg = write_bg.lock().unwrap();
                                            wg.next_seq += 1;
                                            wg.next_seq
                                        };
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
                                            "address": format!("t{seq}"),
                                            "state": "live",
                                            "cwd": cwd,
                                            "title": title,
                                            "created_ms": 1_796_600_000_000u64 + seq,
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
                                        state_bg.lock().unwrap().terminals.push(term.clone());
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": term,
                                        })
                                    }
                                    "terminal.send" => {
                                        write_bg
                                            .lock()
                                            .unwrap()
                                            .recorded_sends
                                            .push(params.clone());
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
                                        write_bg.lock().unwrap().recorded_keys.push(params.clone());
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "turn": 3,
                                                "status": "idle",
                                            }
                                        })
                                    }
                                    "terminal.put" => {
                                        use base64::Engine as _;
                                        let target = params
                                            .get("terminal")
                                            .and_then(Value::as_str)
                                            .unwrap_or("t1");
                                        let name = params
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("file");
                                        let decoded_len = params
                                            .get("data")
                                            .and_then(Value::as_str)
                                            .and_then(|b64| {
                                                base64::engine::general_purpose::STANDARD
                                                    .decode(b64)
                                                    .ok()
                                            })
                                            .map(|b| b.len())
                                            .unwrap_or(0);
                                        write_bg.lock().unwrap().recorded_puts.push(params.clone());
                                        let (omit_bytes, wrong_bytes) = {
                                            let wg = write_bg.lock().unwrap();
                                            (wg.put_omit_bytes, wg.put_wrong_bytes)
                                        };
                                        let mut put_result = json!({
                                            "path": format!("/tmp/core-sidecar/{target}/{name}"),
                                        });
                                        if let Some(forced) = wrong_bytes {
                                            put_result["bytes"] = json!(forced);
                                        } else if !omit_bytes {
                                            put_result["bytes"] = json!(decoded_len);
                                        }
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": put_result,
                                        })
                                    }
                                    "terminal.kill" => {
                                        let target = params
                                            .get("terminal")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        write_bg
                                            .lock()
                                            .unwrap()
                                            .recorded_kills
                                            .push(params.clone());
                                        let mut guard = state_bg.lock().unwrap();
                                        if let Some(found) = guard.terminals.iter_mut().find(|t| {
                                            t.get("address").and_then(Value::as_str) == Some(target)
                                        }) {
                                            if let Some(obj) = found.as_object_mut() {
                                                obj.insert("state".to_owned(), json!("finished"));
                                                obj.insert("reason".to_owned(), json!("killed"));
                                                obj.insert("signal".to_owned(), json!(1));
                                                obj.insert(
                                                    "finished_ms".to_owned(),
                                                    json!(1_796_700_000_100u64),
                                                );
                                            }
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": found.clone(),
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
                            if let Some(suffix) = held_templates_suffix.take() {
                                let _ = stream.write_all(suffix.as_bytes());
                                let _ = stream.flush();
                            }
                            if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
                                break;
                            }
                        }
                    }
                });

                Self {
                    state,
                    write,
                    business_rpcs,
                    run_rpcs,
                    send_rpcs,
                    keys_rpcs,
                    machine_exec_rpcs,
                    file_read_rpcs,
                    file_write_rpcs,
                    file_edit_rpcs,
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

            pub fn machine_exec_rpc_count(&self) -> usize {
                self.machine_exec_rpcs.load(Ordering::SeqCst)
            }

            pub fn file_read_rpc_count(&self) -> usize {
                self.file_read_rpcs.load(Ordering::SeqCst)
            }

            pub fn file_write_rpc_count(&self) -> usize {
                self.file_write_rpcs.load(Ordering::SeqCst)
            }

            pub fn file_edit_rpc_count(&self) -> usize {
                self.file_edit_rpcs.load(Ordering::SeqCst)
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
    fn hm_core_readonly_main_path_with_fake_core_socket() {
        use fake_core::{
            FakeCoreServer, FakeCoreState, full_readonly_methods, sample_t7_terminal,
            temp_socket_dir,
        };

        // `hm` reads reach the router's label projection, which opens the
        // default state store from process env and accepts no state-dir
        // override; hold the env lock for the whole body.
        let _env_guard = crate::test_env::lock_unless_owned();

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
        assert!(ls_text.stdout.contains("core:t7"), "{}", ls_text.stdout);
        assert!(ls_text.stdout.contains("TARGET"), "{}", ls_text.stdout);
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
        let rpcs_before_schema = server.business_rpc_count();
        const DIRECT_READS: &[&str] = &["list", "get", "read"];
        const DIRECT_WRITES: &[&str] = &["run", "send", "keys", "kill", "rm", "put"];
        const NON_DIRECT_READS: &[&str] = &["search", "wait", "events"];
        const ALL_WRITES: &[&str] = &["run", "send", "keys", "kill", "rm", "put", "label", "exec"];
        const LEGACY_UNSUPPORTED: &[&str] = &["send_keys", "send_text", "dispatch_agent"];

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
        assert_schema_caps(
            "local.unfiltered",
            &schema_json.payload["data"]["terminal_capabilities"],
            &[
                (DIRECT_READS, "supported"),
                (DIRECT_WRITES, "unsupported"),
                (NON_DIRECT_READS, "supported"),
                (&["label", "exec"], "supported"),
                (LEGACY_UNSUPPORTED, "unsupported"),
            ],
        );
        assert_eq!(
            schema_json.payload["data"]["runtime_capabilities"]["terminal_list"],
            json!(true)
        );
        assert_eq!(
            schema_json.payload["data"]["runtime_capabilities"]["terminal_send"],
            json!(false)
        );
        assert!(!schema_json.stdout.contains(&sock_str));

        let schema_text = execute_with_context(&args(&["schema", "terminal"]), true, &ctx);
        assert_eq!(schema_text.exit_code, exit_code::OK);
        assert!(schema_text.stdout.contains("terminal.list"));
        assert_schema_caps(
            "local.filtered",
            &schema_text.payload["data"]["terminal_capabilities"],
            &[
                (DIRECT_READS, "unknown"),
                (DIRECT_WRITES, "unknown"),
                (NON_DIRECT_READS, "supported"),
                (&["label", "exec"], "supported"),
                (LEGACY_UNSUPPORTED, "unsupported"),
            ],
        );
        assert!(
            schema_text.payload["data"]
                .get("runtime_capabilities")
                .is_none()
        );

        // Local readonly honors HERDR_MCP_READONLY=1 across advertised & omitted writes;
        // filtered queries keep unverified direct reads as "unknown".
        {
            let _ro = crate::test_env::readonly(true);
            server.state.lock().unwrap().methods = [
                "server.status",
                "terminal.list",
                "terminal.get",
                "terminal.run",
                "terminal.send",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            for (lbl, argv, list_get_state, read_state) in [
                (
                    "local.ro.unfiltered",
                    &["schema"][..],
                    "supported",
                    "unsupported",
                ),
                (
                    "local.ro.filtered",
                    &["schema", "terminal"][..],
                    "unknown",
                    "unknown",
                ),
            ] {
                let resp = execute_with_context(&args(argv), false, &ctx);
                assert_eq!(resp.exit_code, exit_code::OK, "{lbl}");
                assert_schema_caps(
                    lbl,
                    &resp.payload["data"]["terminal_capabilities"],
                    &[
                        (&["list", "get"], list_get_state),
                        (&["read"], read_state),
                        (ALL_WRITES, "unavailable"),
                        (NON_DIRECT_READS, "supported"),
                        (LEGACY_UNSUPPORTED, "unsupported"),
                    ],
                );
            }
        }
        server.state.lock().unwrap().methods = full_readonly_methods();
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_schema,
            "hm schema must not issue extra Core business RPCs"
        );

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
            status_text.stdout.contains("Endpoint: core_h11_main_01"),
            "{}",
            status_text.stdout
        );
        assert!(
            status_text.stdout.contains("Link:    unknown"),
            "{}",
            status_text.stdout
        );
        assert!(
            status_text.stdout.contains("Ready:   no"),
            "{}",
            status_text.stdout
        );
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

        // `hm` reads reach the router's label projection, which opens the
        // default state store from process env and accepts no state-dir
        // override; hold the env lock for the whole body.
        let _env_guard = crate::test_env::lock_unless_owned();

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

        // 2. terminal_ref to a removed terminal: herdr-core addresses are
        //    permanent within their core.id, so not_found is positive proof of
        //    removal -> `target_not_found`, exit 1.
        let missing_ref = valid_ref.replace("|t7|", "|t99|");
        let stale_missing = execute_with_context(&args(&["read", &missing_ref]), false, &ctx);
        assert_eq!(stale_missing.exit_code, exit_code::FAILED);
        assert_eq!(stale_missing.payload["code"], json!("target_not_found"));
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
                exit_code::RUNTIME_UNAVAILABLE,
                "expected exit 5 (endpoint_not_registered) for {disabled_ep_args:?}, got {}",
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
            assert_eq!(resp.payload["code"], json!("edge_credential_unsupported"));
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
    pub(crate) mod fake_endpoints {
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
            pub write_rpc_count: Arc<AtomicUsize>,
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
                let write_rpc_count = Arc::new(AtomicUsize::new(0));
                let shutdown = Arc::new(AtomicBool::new(false));

                let state_bg = Arc::clone(&state);
                let rpc_bg = Arc::clone(&rpc_count);
                let read_bg = Arc::clone(&read_rpc_count);
                let write_bg = Arc::clone(&write_rpc_count);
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
                            "tab.create" => {
                                let pane = snapshot.panes.first().cloned().unwrap_or_else(|| {
                                    json!({
                                        "pane_id": "w1:p1",
                                        "terminal_id": "term_tui_created",
                                        "workspace_id": params.get("workspace_id").and_then(Value::as_str).unwrap_or("w1"),
                                    })
                                });
                                json!({"id": id, "result": {"root_pane": pane}})
                            }
                            "pane.send_text" | "pane.send_keys" | "pane.close" => {
                                write_bg.fetch_add(1, Ordering::SeqCst);
                                json!({"id": id, "result": {"ok": true}})
                            }
                            "agent.get" => {
                                let pane_id = params
                                    .get("pane_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if let Some(pane) = snapshot.panes.iter().find(|p| {
                                    p.get("pane_id").and_then(Value::as_str) == Some(pane_id)
                                }) && let Some(agent) =
                                    pane.get("agent").filter(|a| a.is_object())
                                {
                                    let mut payload = agent.clone();
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.entry("pane_id".to_owned())
                                            .or_insert_with(|| json!(pane_id));
                                    }
                                    json!({"id": id, "result": {"agent": payload}})
                                } else {
                                    json!({
                                        "id": id,
                                        "error": {
                                            "code": "agent_not_found",
                                            "message": format!("no agent on pane '{pane_id}'")
                                        }
                                    })
                                }
                            }
                            "agent.prompt" => {
                                write_bg.fetch_add(1, Ordering::SeqCst);
                                let pane_id = params
                                    .get("pane_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let ack_only = snapshot
                                    .panes
                                    .iter()
                                    .find(|p| {
                                        p.get("pane_id").and_then(Value::as_str) == Some(pane_id)
                                    })
                                    .and_then(|p| p.get("prompt_ack_only"))
                                    .and_then(Value::as_bool)
                                    == Some(true);
                                if ack_only {
                                    json!({"id": id, "result": {"ok": true}})
                                } else {
                                    json!({
                                        "id": id,
                                        "result": {
                                            "prompt": {
                                                "prompt_id": "fake_prompt_1",
                                                "status": "submitted",
                                                "accepted": true,
                                            }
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
                    write_rpc_count,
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

            pub fn write_rpc_count(&self) -> usize {
                self.write_rpc_count.load(Ordering::SeqCst)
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

        // `hm` reads reach the router's label projection, which opens the
        // default state store from process env and accepts no state-dir
        // override; hold the env lock for the whole body.
        let _env_guard = crate::test_env::lock_unless_owned();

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
            tmux_write_opt_in: BTreeSet::new(),
            rex: rex_map,
            remote_read_allowlist: BTreeMap::new(),
            default_run_backend: None,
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
        assert_eq!(
            on_ulid_ls.payload["code"],
            json!("edge_credential_unsupported")
        );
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
        assert_eq!(
            inline_short.payload["code"],
            json!("edge_credential_unsupported")
        );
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
        assert_eq!(
            on_tui_read.payload["code"],
            json!("edge_credential_unsupported")
        );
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
        assert_eq!(
            ls_device_slash.payload["code"],
            json!("edge_credential_unsupported")
        );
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

        // `hm` reads reach the router's label projection, which opens the
        // default state store from process env and accepts no state-dir
        // override; hold the env lock for the whole body.
        let _env_guard = crate::test_env::lock_unless_owned();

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
                tmux_write_opt_in: BTreeSet::new(),
                rex: rex_map,
                remote_read_allowlist: BTreeMap::new(),
                default_run_backend: None,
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
        //    tmux/rex endpoints without `--endpoint` or `terminal_ref`) -> `ambiguous_endpoint` (exit 2).
        for ambig_args in [
            vec!["ls", "shared"],
            vec!["get", "tmux:%1"],
            vec!["read", rex_sample.as_str()],
        ] {
            let resp = execute_with_context(&args(&ambig_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::USAGE,
                "expected exit 2 (ambiguous_endpoint) for {ambig_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!("ambiguous_endpoint"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }

        // 3. Unregistered endpoint fails closed without touching Core or TUI.
        let unreg_ls = execute_with_context(&args(&["ls", "nonexistent_ep"]), false, &ctx);
        assert_eq!(unreg_ls.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(unreg_ls.payload["code"], json!("endpoint_not_registered"));
        assert_eq!(unreg_ls.payload["fallback_allowed"], json!(false));

        // 4. Write verbs remain refused (exit 3, zero local RPCs) on TUI/tmux/unconfigured cross-device.
        for (write_args, expected_code) in [
            (vec!["send", "tui:w1:p1", "hi"], "unsupported"),
            (vec!["keys", "tmux:%1", "Enter"], "unsupported"),
            (
                vec!["--on", "peer-box", "send", "core:t7", "hi"],
                "edge_credential_unsupported",
            ),
        ] {
            let resp = execute_with_context(&args(&write_args), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(resp.payload["code"], json!(expected_code));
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
    #[test]
    fn hm_core_write_and_exec_main_path_with_fake_core_socket() {
        use fake_core::{
            EnvVarGuard, FakeCoreServer, FakeCoreState, FakeCoreWriteExt,
            full_write_and_exec_methods, sample_layout_doc, temp_socket_dir,
        };

        let _env_guard = crate::test_env::lock();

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
        let server = FakeCoreServer::start_with_write(
            &sock_path,
            FakeCoreState {
                core_id: "core-h13-main".to_owned(),
                methods: full_write_and_exec_methods(),
                terminals: vec![user_term],
                hidden_finished: 0,
                screen_by_addr: Vec::new(),
            },
            FakeCoreWriteExt {
                layout_doc: sample_layout_doc("space-main", &["t1"]),
                next_seq: 1,
                ..FakeCoreWriteExt::default()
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
            let st = server.write.lock().unwrap();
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
        use fake_core::{
            EnvVarGuard, FakeCoreServer, FakeCoreState, FakeCoreWriteExt,
            full_write_and_exec_methods, sample_layout_doc, temp_socket_dir,
        };

        let _env_guard = crate::test_env::lock();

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
        let server = FakeCoreServer::start_with_write(
            &sock_path,
            FakeCoreState {
                core_id: "core-h13-refuse".to_owned(),
                methods: full_write_and_exec_methods(),
                terminals: vec![unowned_term],
                hidden_finished: 0,
                screen_by_addr: Vec::new(),
            },
            FakeCoreWriteExt {
                layout_doc: sample_layout_doc("space-main", &["t1"]),
                next_seq: 1,
                ..FakeCoreWriteExt::default()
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
        server.write.lock().unwrap().drop_on_method = Some("terminal.run".to_owned());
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
        server.write.lock().unwrap().drop_on_method = None;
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

        server.write.lock().unwrap().drop_on_method = Some("terminal.send".to_owned());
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
        server.write.lock().unwrap().drop_on_method = None;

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
        for (cross_args, expected_code) in [
            (
                vec![
                    "--on",
                    "dev_other",
                    "run",
                    "--cwd",
                    "/tmp",
                    "--",
                    "/bin/echo",
                    "x",
                ],
                "edge_credential_unsupported",
            ),
            (
                vec!["--on", "dev_other", "send", &owned_target, "x"],
                "edge_credential_unsupported",
            ),
            (
                vec!["--on", "dev_other", "keys", &owned_target, "a"],
                "edge_credential_unsupported",
            ),
            (
                vec!["--on", "dev_other", "exec", "--", "/bin/echo", "x"],
                "unsupported",
            ),
            (
                vec!["run", "--endpoint", "tui", "--", "/bin/echo", "x"],
                "unsupported",
            ),
            (vec!["send", "tui:w1:p1", "x"], "unsupported"),
            (vec!["keys", "tmux:%1", "a"], "unsupported"),
        ] {
            let resp = execute_with_context(&args(&cross_args), false, &ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "expected exit 3 ({expected_code}) for {cross_args:?}, got {}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!(expected_code));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
        }
        assert_eq!(
            server.business_rpc_count(),
            rpcs_before_cap,
            "Core capability, cross-device, and non-Core refusals must send zero business RPCs"
        );

        // 6. Readonly mode (`HERDR_MCP_READONLY=1`) refuses ALL FOUR verbs with zero business RPCs.
        server.state.lock().unwrap().methods = full_write_and_exec_methods();
        let _ro_on = crate::test_env::readonly(true);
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

    // -----------------------------------------------------------------------
    // H1-5: Cross-device read-only tests with fake direct (tailnet) & Edge HTTP routes
    // -----------------------------------------------------------------------

    #[cfg_attr(not(unix), allow(dead_code))]
    struct FakeTailnetStatus {
        status: crate::tailnet_localapi::TailnetStatus,
    }

    impl crate::mcp_stdio_shim::TailnetStatusProvider for FakeTailnetStatus {
        fn local_status(
            &self,
        ) -> Result<crate::tailnet_localapi::TailnetStatus, crate::tailnet_localapi::LocalApiError>
        {
            Ok(self.status.clone())
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    struct FakeHttpRouteServer {
        origin: String,
        addr: String,
        mcp_calls: Arc<std::sync::atomic::AtomicUsize>,
        devices_calls: Arc<std::sync::atomic::AtomicUsize>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    impl FakeHttpRouteServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str, &str, &str) -> (u16, Value) + Send + Sync + 'static,
        {
            Self::start_with_headers(move |method, path, _headers, body| {
                handler(method, path, body)
            })
        }

        fn start_with_headers<F>(handler: F) -> Self
        where
            F: Fn(&str, &str, &[(String, String)], &str) -> (u16, Value) + Send + Sync + 'static,
        {
            use std::io::{BufRead, BufReader, Read, Write};
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake HTTP route");
            listener.set_nonblocking(true).expect("set_nonblocking");
            let addr = listener.local_addr().expect("local_addr").to_string();
            let origin = format!("http://{addr}");
            let mcp_calls = Arc::new(AtomicUsize::new(0));
            let devices_calls = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let mcp_calls_bg = Arc::clone(&mcp_calls);
            let devices_calls_bg = Arc::clone(&devices_calls);
            let stop_bg = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                continue;
                            }
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("");
                            let mut content_len = 0usize;
                            let mut req_headers: Vec<(String, String)> = Vec::new();
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                    break;
                                }
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = trimmed.split_once(':') {
                                    let key = k.trim().to_ascii_lowercase();
                                    let val = v.trim().to_owned();
                                    if key == "content-length" {
                                        content_len = val.parse().unwrap_or(0);
                                    }
                                    req_headers.push((key, val));
                                }
                            }
                            let mut body_bytes = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body_bytes);
                            }
                            let body = String::from_utf8_lossy(&body_bytes).into_owned();
                            if path == "/devices" {
                                devices_calls_bg.fetch_add(1, Ordering::Relaxed);
                            } else if path == "/mcp" {
                                mcp_calls_bg.fetch_add(1, Ordering::Relaxed);
                            }
                            let (status, payload) = handler(method, path, &req_headers, &body);
                            let status_text = match status {
                                200 => "OK",
                                400 => "Bad Request",
                                401 => "Unauthorized",
                                403 => "Forbidden",
                                404 => "Not Found",
                                _ => "Error",
                            };
                            let resp_body = serde_json::to_string(&payload).unwrap();
                            let resp = format!(
                                "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                origin,
                addr,
                mcp_calls,
                devices_calls,
                stop,
                handle: Some(handle),
            }
        }

        fn mcp_call_count(&self) -> usize {
            self.mcp_calls.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn devices_call_count(&self) -> usize {
            self.devices_calls
                .load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl Drop for FakeHttpRouteServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = std::net::TcpStream::connect(&self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn assert_schema_caps(label: &str, caps: &Value, expected: &[(&[&str], &str)]) {
        for (verbs, want) in expected {
            for verb in *verbs {
                assert_eq!(
                    caps[*verb],
                    json!(*want),
                    "{label}: capability {verb} mismatch in {caps}"
                );
            }
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn fake_remote_tool_mcp_response(body: &str, remote_dev: &str) -> (u16, Value) {
        let req: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let rpc_method = req.get("method").and_then(Value::as_str).unwrap_or("");
        if rpc_method == "server/discover" {
            return (
                200,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "_meta": {
                            "herdr_capabilities": ["runtime_identity_fence.v1"],
                            "herdr_device_id": remote_dev,
                            "herdr_contract_epoch": 6,
                            "herdr_contract_hash": "hash-h15",
                            "herdr_instance": "default",
                            "herdr_runtime_generation": "rust-remote-gen-1"
                        }
                    }
                }),
            );
        }
        let tool_name = req
            .pointer("/params/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = req
            .pointer("/params/arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            arguments.get("device").and_then(Value::as_str),
            Some(remote_dev),
            "remote MCP call must explicitly pin target device_id"
        );

        let tool_payload = match tool_name {
            "herdr_methods" => json!({
                "ok": true,
                "runtime": "herdr-core",
                "herdr_core": {
                    "core_id": "core-remote-1",
                    "target_ref": "unix:900:1:2:core-remote-1"
                },
                "methods": [
                    {"method": "server.status", "source": "herdr_core_hello", "route": "herdr_core", "forwardable": true},
                    {"method": "terminal.list", "source": "herdr_core_hello", "route": "herdr_core", "forwardable": true},
                    {"method": "terminal.get", "source": "herdr_core_hello", "route": "herdr_core", "forwardable": true},
                    {"method": "terminal.read", "source": "herdr_core_hello", "route": "herdr_core", "forwardable": true}
                ]
            }),
            "herdr_call" => {
                let inner = arguments
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match inner {
                    CORE_TERMINALS_LIST_METHOD => json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "core": {
                            "core_id": "core-remote-1",
                            "core_name": "herdr-core",
                            "version": "0.1.23",
                            "protocol_generation": 1,
                            "target_ref": "unix:900:1:2:core-remote-1",
                            "socket_path": "/tmp/secret-remote-core.sock"
                        },
                        "terminals": [
                            {
                                "address": "t7",
                                "state": "live",
                                "cwd": "/remote/repo",
                                "title": "user-shell-no-receipt",
                                "created_ms": 1700000000123_u64,
                                "text": "MUST_BE_STRIPPED_FROM_LS"
                            }
                        ],
                        "returned_count": 1,
                        "total_count": 1,
                        "limit": 100,
                        "truncated": false,
                        "hidden_finished": 0
                    }),
                    CORE_TERMINALS_GET_METHOD => json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "core": {
                            "core_id": "core-remote-1",
                            "core_name": "herdr-core",
                            "version": "0.1.23",
                            "protocol_generation": 1,
                            "target_ref": "unix:900:1:2:core-remote-1",
                            "socket_path": "/tmp/secret-remote-core.sock"
                        },
                        "terminal": {
                            "terminal": {
                                "address": "t7",
                                "state": "live",
                                "cwd": "/remote/repo",
                                "title": "user-shell-no-receipt",
                                "created_ms": 1700000000123_u64
                            }
                        }
                    }),
                    CORE_TERMINALS_READ_METHOD => json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "core": {
                            "core_id": "core-remote-1",
                            "core_name": "herdr-core",
                            "version": "0.1.23",
                            "protocol_generation": 1,
                            "target_ref": "unix:900:1:2:core-remote-1",
                            "socket_path": "/tmp/secret-remote-core.sock"
                        },
                        "terminal": "t7",
                        "text": "remote-output-line-1\nremote-output-line-2\n",
                        "returned_bytes": 42,
                        "truncated": false,
                        "complete": true
                    }),
                    CORE_STATUS_METHOD => json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "core": {
                            "core_id": "core-remote-1",
                            "core_name": "herdr-core",
                            "version": "0.1.23",
                            "protocol_generation": 1,
                            "target_ref": "unix:900:1:2:core-remote-1",
                            "socket_path": "/tmp/secret-remote-core.sock"
                        },
                        "live_terminals": 3,
                        "finished_terminals": 1
                    }),
                    other => json!({
                        "ok": false,
                        "code": "unsupported",
                        "message": format!("unexpected method {other}")
                    }),
                }
            }
            other => json!({
                "ok": false,
                "code": "unsupported",
                "message": format!("unexpected tool {other}")
            }),
        };

        let text = serde_json::to_string(&tool_payload).unwrap();
        (
            200,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{"type": "text", "text": text}]
                }
            }),
        )
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_readonly_main_path_direct_and_edge_contract() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const REMOTE_DEV: &str = "dev_01J9Z000000000000000000002";
        const DEVICE_SECRET: &str = "sec_never_leak_this_device_credential";
        const DIRECT_TOKEN: &str = "dt1.never_leak_this_direct_token_value";

        let root = fake_core::temp_socket_dir("h15-main");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-must-not-be-touched".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                ],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let fake_peer = FakeHttpRouteServer::start(move |_method, path, body| {
            assert_eq!(path, "/mcp");
            fake_remote_tool_mcp_response(body, REMOTE_DEV)
        });
        let peer_addr = fake_peer.addr.clone();
        let methods_override: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let methods_override_bg = Arc::clone(&methods_override);
        let fake_edge =
            FakeHttpRouteServer::start(move |method, path, body| match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [
                            {
                                "device_id": LOCAL_DEV,
                                "name": "local-workstation",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok",
                                "runtime_version": "1.5.0",
                                "runtime_generation": "rust-local-gen-1"
                            },
                            {
                                "device_id": REMOTE_DEV,
                                "name": "peer-laptop",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok",
                                "runtime_version": "1.5.0",
                                "runtime_generation": "rust-remote-gen-1",
                                "last_seen_at_ms": 1700000000999_u64
                            }
                        ]
                    }),
                ),
                ("POST", "/devices/direct-tokens/issue") => (
                    200,
                    json!({
                        "ok": true,
                        "token": DIRECT_TOKEN,
                        "target_device_id": REMOTE_DEV,
                        "iat_ms": 1_700_000_000_000_u64,
                        "exp_ms": 9_999_999_999_999_u64,
                        "target_tailnet_endpoint": {
                            "ip": "100.64.0.42",
                            "port": 44242
                        }
                    }),
                ),
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
                    if req.pointer("/params/name").and_then(Value::as_str) == Some("herdr_methods")
                        && let Some(custom) = methods_override_bg.lock().unwrap().clone()
                    {
                        let text = serde_json::to_string(&custom).unwrap();
                        (
                            200,
                            json!({
                                "jsonrpc": "2.0",
                                "id": req.get("id").cloned().unwrap_or(Value::Null),
                                "result": {"content": [{"type": "text", "text": text}]}
                            }),
                        )
                    } else {
                        fake_remote_tool_mcp_response(body, REMOTE_DEV)
                    }
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            });

        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            DEVICE_SECRET.to_owned(),
            6,
            "hash-h15".to_owned(),
        );

        let mut rewrites = std::collections::HashMap::new();
        rewrites.insert("100.64.0.42:44242".to_owned(), peer_addr);
        let direct_router = CrossDeviceTailnetRouter::new_for_test(
            Box::new(FakeTailnetStatus {
                status: crate::tailnet_localapi::TailnetStatus {
                    backend_state: "Running".to_owned(),
                    tailscale_ipv4s: vec!["100.64.0.10".parse().unwrap()],
                    self_node_stable_id: "node-local-1".to_owned(),
                    self_user_id: "user-1".to_owned(),
                },
            }),
            rewrites,
        );
        let direct_ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg.clone(), direct_router);
        let edge_ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        let cases: &[(&[&str], &str)] = &[
            (&["--on", "peer-laptop", "ls"], "ls"),
            (&["ls", "peer-laptop/"], "ls"),
            (&["get", "peer-laptop/t7"], "get"),
            (&["--on", "peer-laptop", "read", "t7"], "read"),
            (&["--on", "peer-laptop", "schema"], "schema"),
            (&["--on", "peer-laptop", "status"], "status"),
        ];

        for (argv, expected_cmd) in cases {
            let direct_resp = execute_with_context(&args(argv), false, &direct_ctx);
            let edge_resp = execute_with_context(&args(argv), false, &edge_ctx);

            assert_eq!(
                direct_resp.exit_code,
                exit_code::OK,
                "direct {argv:?} failed: {}",
                direct_resp.payload
            );
            assert_eq!(
                edge_resp.exit_code,
                exit_code::OK,
                "edge {argv:?} failed: {}",
                edge_resp.payload
            );
            assert_eq!(direct_resp.payload["command"], json!(expected_cmd));
            assert_eq!(edge_resp.payload["command"], json!(expected_cmd));
            assert_eq!(direct_resp.payload["fallback_allowed"], json!(false));
            assert_eq!(edge_resp.payload["fallback_allowed"], json!(false));

            // Auditable target & source device identity on both direct and Edge.
            for (resp, expected_transport) in
                [(&direct_resp, "tailnet_direct"), (&edge_resp, "edge")]
            {
                assert_eq!(
                    resp.payload["data"]["target_device"]["device_id"],
                    json!(REMOTE_DEV)
                );
                assert_eq!(
                    resp.payload["data"]["target_device"]["name"],
                    json!("peer-laptop")
                );
                assert_eq!(
                    resp.payload["data"]["source_device"]["device_id"],
                    json!(LOCAL_DEV)
                );
                assert_eq!(
                    resp.payload["data"]["route"]["transport"],
                    json!(expected_transport)
                );
                assert_eq!(
                    resp.payload["data"]["route"]["local_fallback_allowed"],
                    json!(false)
                );
                // Secret & raw socket redaction.
                assert!(!resp.stdout.contains(DEVICE_SECRET));
                assert!(!resp.stdout.contains(DIRECT_TOKEN));
                assert!(!resp.stdout.contains("/tmp/secret-remote-core.sock"));
            }

            // Direct and Edge share one contract: identical top-level keys and core business fields.
            let direct_keys: BTreeSet<&String> =
                direct_resp.payload.as_object().unwrap().keys().collect();
            let edge_keys: BTreeSet<&String> =
                edge_resp.payload.as_object().unwrap().keys().collect();
            assert_eq!(direct_keys, edge_keys);
            assert_eq!(direct_resp.payload["target"], edge_resp.payload["target"]);
            assert_eq!(direct_resp.payload["runtime"], edge_resp.payload["runtime"]);
            assert_eq!(
                direct_resp.payload["endpoint_identity"],
                edge_resp.payload["endpoint_identity"]
            );
            assert_eq!(
                direct_resp.payload["object_generation"],
                edge_resp.payload["object_generation"]
            );
        }

        // Verify metadata-only ls stripped forbidden body fields and text output exposes device identity.
        let ls_direct =
            execute_with_context(&args(&["--on", "peer-laptop", "ls"]), false, &direct_ctx);
        assert_eq!(ls_direct.payload["data"]["metadata_only"], json!(true));
        assert!(
            ls_direct.payload["data"]["terminals"][0]
                .get("text")
                .is_none()
        );
        assert!(!ls_direct.stdout.contains("MUST_BE_STRIPPED_FROM_LS"));

        let read_text = execute_with_context(&args(&["read", "peer-laptop/t7"]), true, &direct_ctx);
        assert_eq!(read_text.exit_code, exit_code::OK);
        assert!(read_text.stdout.contains(REMOTE_DEV));
        assert!(read_text.stdout.contains("peer-laptop"));
        assert!(read_text.stdout.contains("route=tailnet_direct"));
        assert!(read_text.stdout.contains("remote-output-line-1"));

        // Remote schema capability projection stays read-only regardless of open local config,
        // and treats filtered or incomplete payloads as "unknown" for direct read verbs.
        let edge_mcp_before_schema = fake_edge.mcp_call_count();
        let core_meta = json!({
            "core_id": "core-remote-1",
            "target_ref": "unix:900:1:2:core-remote-1"
        });
        let hello_entry = |m: &str| json!({"method": m, "source": "herdr_core_hello", "route": "herdr_core", "forwardable": true});
        let remote_writes: &[&str] = &["run", "send", "keys", "kill", "rm", "put", "label", "exec"];
        let remote_nondir: &[&str] = &["search", "wait", "events"];
        let remote_legacy: &[&str] = &["send_keys", "send_text", "dispatch_agent"];

        let remote_methods: Vec<Value> = [
            "server.status",
            "terminal.list",
            "terminal.get",
            "terminal.run",
            "terminal.send",
        ]
        .into_iter()
        .map(hello_entry)
        .collect();
        *methods_override.lock().unwrap() = Some(json!({
            "ok": true,
            "runtime": "herdr-core",
            "herdr_core": core_meta,
            "methods": remote_methods,
        }));
        let remote_unfiltered =
            execute_with_context(&args(&["--on", "peer-laptop", "schema"]), false, &edge_ctx);
        assert_eq!(remote_unfiltered.exit_code, exit_code::OK);
        assert_schema_caps(
            "remote.unfiltered",
            &remote_unfiltered.payload["data"]["terminal_capabilities"],
            &[
                (&["list", "get"], "supported"),
                (&["read"], "unsupported"),
                (remote_writes, "unavailable"),
                (remote_nondir, "supported"),
                (remote_legacy, "unsupported"),
            ],
        );
        assert_eq!(
            remote_unfiltered.payload["data"]["runtime_capabilities"]["terminal_get"],
            json!(true)
        );
        assert_eq!(
            remote_unfiltered.payload["data"]["runtime_capabilities"]["terminal_send"],
            json!(true)
        );

        let remote_filtered = execute_with_context(
            &args(&["--on", "peer-laptop", "schema", "terminal"]),
            false,
            &edge_ctx,
        );
        assert_eq!(remote_filtered.exit_code, exit_code::OK);
        assert_schema_caps(
            "remote.filtered",
            &remote_filtered.payload["data"]["terminal_capabilities"],
            &[
                (&["list", "get", "read"], "unknown"),
                (remote_writes, "unavailable"),
                (remote_nondir, "supported"),
                (remote_legacy, "unsupported"),
            ],
        );
        assert!(
            remote_filtered.payload["data"]
                .get("runtime_capabilities")
                .is_none()
        );

        for (lbl, incomplete_payload) in [
            (
                "remote.missing_methods",
                json!({"ok": true, "runtime": "herdr-core", "herdr_core": core_meta}),
            ),
            (
                "remote.empty_methods",
                json!({"ok": true, "runtime": "herdr-core", "herdr_core": core_meta, "methods": []}),
            ),
            (
                "remote.truncated",
                json!({"ok": true, "runtime": "herdr-core", "truncated": true, "herdr_core": core_meta, "methods": [hello_entry("terminal.list")]}),
            ),
        ] {
            *methods_override.lock().unwrap() = Some(incomplete_payload);
            let remote_inc =
                execute_with_context(&args(&["--on", "peer-laptop", "schema"]), false, &edge_ctx);
            assert_eq!(remote_inc.exit_code, exit_code::OK, "{lbl}");
            assert_schema_caps(
                lbl,
                &remote_inc.payload["data"]["terminal_capabilities"],
                &[
                    (&["list", "get", "read"], "unknown"),
                    (remote_writes, "unavailable"),
                    (remote_nondir, "supported"),
                    (remote_legacy, "unsupported"),
                ],
            );
        }
        *methods_override.lock().unwrap() = None;
        assert_eq!(
            fake_edge.mcp_call_count(),
            edge_mcp_before_schema + 5,
            "remote hm schema must issue one herdr_methods request per call"
        );

        // Both direct peer AND Edge /mcp were exercised, while local Core saw ZERO RPCs.
        assert!(fake_peer.mcp_call_count() >= 6);
        assert!(fake_edge.mcp_call_count() >= 6);
        assert_eq!(
            local_server.business_rpc_count(),
            0,
            "cross-device reads must never touch the local Core socket"
        );

        drop(fake_edge);
        drop(fake_peer);
        drop(local_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_readonly_failure_path_offline_unknown_and_writes_stay_unsupported() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const ONLINE_DEV: &str = "dev_01J9Z000000000000000000002";
        const OFFLINE_DEV: &str = "dev_01J9Z000000000000000000003";
        const REVOKED_DEV: &str = "dev_01J9Z000000000000000000004";
        const DUP_A: &str = "dev_01J9Z000000000000000000005";
        const DUP_B: &str = "dev_01J9Z000000000000000000006";

        let root = fake_core::temp_socket_dir("h15-fail");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-live".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                ],
                terminals: vec![json!({
                    "address": "t7",
                    "state": "live",
                    "cwd": "/local/repo",
                    "title": "local-shell-must-never-be-read",
                    "created_ms": 1700000000001_u64
                })],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "LOCAL_SECRET_OUTPUT\n".to_owned())],
            },
        );

        let fake_edge =
            FakeHttpRouteServer::start(move |method, path, _body| match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [
                            {
                                "device_id": ONLINE_DEV,
                                "name": "peer-laptop",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            },
                            {
                                "device_id": OFFLINE_DEV,
                                "name": "offline-box",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "offline",
                                "health": "unknown"
                            },
                            {
                                "device_id": REVOKED_DEV,
                                "name": "revoked-box",
                                "authorization": "revoked",
                                "scheduling": "enabled",
                                "connection": "offline",
                                "health": "unknown"
                            },
                            {
                                "device_id": DUP_A,
                                "name": "dup-box",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            },
                            {
                                "device_id": DUP_B,
                                "name": "dup-box",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            }
                        ]
                    }),
                ),
                _ => (500, json!({"ok": false, "code": "unexpected_call"})),
            });

        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            "sec_test_only".to_owned(),
            6,
            "hash-h15".to_owned(),
        );
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        // 1. Offline device refused across all five verbs; identity auditable; zero local/MCP calls.
        for offline_args in [
            &["--on", "offline-box", "ls"][..],
            &["get", "offline-box/t7"][..],
            &["--on", "offline-box", "read", "t7"][..],
            &["--on", "offline-box", "schema"][..],
            &["--on", "offline-box", "status"][..],
        ] {
            let resp = execute_with_context(&args(offline_args), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::FAILED, "args={offline_args:?}");
            assert_eq!(resp.payload["ok"], json!(false));
            assert_eq!(resp.payload["code"], json!("device_offline"));
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
            assert_eq!(
                resp.payload["data"]["target_device"]["device_id"],
                json!(OFFLINE_DEV)
            );
            assert_eq!(
                resp.payload["data"]["target_device"]["connection"],
                json!("offline")
            );
        }
        let offline_text = execute_with_context(&args(&["read", "offline-box/t7"]), true, &ctx);
        assert_eq!(offline_text.exit_code, exit_code::FAILED);
        assert!(offline_text.stderr.contains(OFFLINE_DEV));
        assert!(offline_text.stderr.contains("offline-box"));

        // 2. Unknown, revoked, and ambiguous devices fail closed without local fallback.
        let unknown = execute_with_context(&args(&["get", "nonexistent/t7"]), false, &ctx);
        assert_eq!(unknown.exit_code, exit_code::FAILED);
        assert_eq!(unknown.payload["code"], json!("device_not_found"));
        assert_eq!(unknown.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(unknown.payload["fallback_allowed"], json!(false));

        let revoked = execute_with_context(&args(&["--on", "revoked-box", "status"]), false, &ctx);
        assert_eq!(revoked.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(revoked.payload["code"], json!("device_revoked"));
        assert_eq!(revoked.payload["fallback_allowed"], json!(false));

        let ambiguous = execute_with_context(&args(&["--on", "dup-box", "ls"]), false, &ctx);
        assert_eq!(ambiguous.exit_code, exit_code::FAILED);
        assert_eq!(ambiguous.payload["code"], json!("device_ambiguous"));
        assert_eq!(
            ambiguous.payload["data"]["candidate_devices"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let devices_calls_before_writes = fake_edge.devices_call_count();

        // 3. `exec` with `--on` stays `unsupported` (exit 3) and makes zero remote or local calls.
        let exec_resp = execute_with_context(
            &args(&["--on", "peer-laptop", "exec", "--", "/bin/echo", "hi"]),
            false,
            &ctx,
        );
        assert_eq!(exec_resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(exec_resp.payload["code"], json!("unsupported"));
        assert_eq!(exec_resp.payload["fallback_allowed"], json!(false));

        assert_eq!(
            fake_edge.devices_call_count(),
            devices_calls_before_writes,
            "exec with --on must not even query device inventory"
        );
        assert_eq!(
            fake_edge.mcp_call_count(),
            0,
            "offline/unknown/revoked/ambiguous/write refusals must send zero /mcp calls"
        );
        assert_eq!(
            local_server.business_rpc_count(),
            0,
            "refused cross-device calls must perform zero local Core calls"
        );

        drop(fake_edge);
        drop(local_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------
    // H1-5b-2: Cross-device Edge read with source credential + refusal mapping
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_edge_read_main_path_source_cred_and_target_selector() {
        const SOURCE_DEV: &str = "dev_01J9Z000000000000000000101";
        const TARGET_DEV: &str = "dev_01J9Z000000000000000000102";
        const SOURCE_SECRET: &str = "sec_source_device_only_never_leak";

        let root = fake_core::temp_socket_dir("h15b2-main");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-must-not-be-touched".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                ],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let fake_edge =
            FakeHttpRouteServer::start_with_headers(move |method, path, headers, body| {
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str());
                let ws_hdr = headers
                    .iter()
                    .find(|(k, _)| k == "x-herdr-workstation")
                    .map(|(_, v)| v.as_str());
                assert_eq!(
                    auth,
                    Some(format!("Bearer {SOURCE_SECRET}").as_str()),
                    "Edge {method} {path} must authenticate with the SOURCE device credential"
                );
                assert_eq!(
                    ws_hdr,
                    Some(SOURCE_DEV),
                    "Edge {method} {path} must identify the SOURCE device in x-herdr-workstation"
                );
                match (method, path) {
                    ("GET", "/devices") => (
                        200,
                        json!({
                            "ok": true,
                            "devices": [
                                {
                                    "device_id": SOURCE_DEV,
                                    "name": "source-mac",
                                    "authorization": "active",
                                    "scheduling": "enabled",
                                    "connection": "online",
                                    "health": "ok"
                                },
                                {
                                    "device_id": TARGET_DEV,
                                    "name": "target-linux",
                                    "authorization": "active",
                                    "scheduling": "enabled",
                                    "connection": "online",
                                    "health": "ok",
                                    "runtime_version": "1.6.0",
                                    "runtime_generation": "rust-target-gen-1"
                                }
                            ]
                        }),
                    ),
                    ("POST", "/mcp") => {
                        let req: Value = serde_json::from_str(body).expect("valid JSON-RPC body");
                        let selector = req
                            .pointer("/params/arguments/device")
                            .and_then(Value::as_str);
                        assert_eq!(
                            selector,
                            Some(TARGET_DEV),
                            "Edge cross-device /mcp call must carry target device selector"
                        );
                        fake_remote_tool_mcp_response(body, TARGET_DEV)
                    }
                    _ => (404, json!({"ok": false, "code": "not_found"})),
                }
            });

        let cfg = CrossDeviceClientConfig::for_test(
            SOURCE_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            SOURCE_SECRET.to_owned(),
            6,
            "hash-h15b2".to_owned(),
        );
        let edge_ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        for (argv, expected_cmd) in [
            (&["--on", TARGET_DEV, "ls"][..], "ls"),
            (&["--on", "target-linux", "get", "t7"][..], "get"),
            (&["--on", "target-linux", "read", "t7"][..], "read"),
            (&["--on", TARGET_DEV, "schema"][..], "schema"),
            (&["--on", "target-linux", "status"][..], "status"),
        ] {
            let resp = execute_with_context(&args(argv), false, &edge_ctx);
            assert_eq!(
                resp.exit_code,
                exit_code::OK,
                "Edge cross-device read {argv:?} failed: {}",
                resp.payload
            );
            assert_eq!(resp.payload["ok"], json!(true));
            assert_eq!(resp.payload["command"], json!(expected_cmd));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
            assert_eq!(
                resp.payload["data"]["target_device"]["device_id"],
                json!(TARGET_DEV)
            );
            assert_eq!(
                resp.payload["data"]["source_device"]["device_id"],
                json!(SOURCE_DEV)
            );
            assert_eq!(resp.payload["data"]["route"]["transport"], json!("edge"));
            assert_eq!(
                resp.payload["data"]["route"]["local_fallback_allowed"],
                json!(false)
            );
            assert!(!resp.stdout.contains(SOURCE_SECRET));
            assert!(!resp.stderr.contains(SOURCE_SECRET));
        }

        let read_resp = execute_with_context(
            &args(&["--on", "target-linux", "read", "t7"]),
            false,
            &edge_ctx,
        );
        assert!(
            read_resp.payload["data"]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("remote-output-line-1")
        );
        assert_eq!(fake_edge.mcp_call_count(), 6);
        assert_eq!(
            local_server.business_rpc_count(),
            0,
            "cross-device Edge read must never touch local Core"
        );

        drop(fake_edge);
        drop(local_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_edge_read_failure_path_grant_scope_not_routable_and_unknown_delivery() {
        use std::sync::Mutex;

        const SOURCE_DEV: &str = "dev_01J9Z000000000000000000201";
        const TARGET_DEV: &str = "dev_01J9Z000000000000000000202";
        const SOURCE_SECRET: &str = "sec_source_device_failure_test";

        #[derive(Clone, Copy)]
        enum EdgeMode {
            GrantDisabled,
            ScopeViolation,
            TargetPausedNoMsg,
            TargetNotRoutableNoMsg,
            TargetRevokedNoMsg,
            UnknownDelivery500,
        }

        let mode = Arc::new(Mutex::new(EdgeMode::GrantDisabled));
        let mode_bg = Arc::clone(&mode);

        let root = fake_core::temp_socket_dir("h15b2-fail");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-live".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                ],
                terminals: vec![json!({
                    "address": "t7",
                    "state": "live",
                    "cwd": "/local/repo",
                    "title": "local-must-never-be-read",
                    "created_ms": 1700000000001_u64
                })],
                hidden_finished: 0,
                screen_by_addr: vec![("t7".to_owned(), "LOCAL_ONLY_OUTPUT\n".to_owned())],
            },
        );

        let fake_edge = FakeHttpRouteServer::start(move |method, path, body| {
            match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [
                            {
                                "device_id": SOURCE_DEV,
                                "name": "source-mac",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            },
                            {
                                "device_id": TARGET_DEV,
                                "name": "target-linux",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            }
                        ]
                    }),
                ),
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let current = *mode_bg.lock().unwrap();
                    if matches!(current, EdgeMode::UnknownDelivery500) {
                        return (
                            500,
                            json!({"ok": false, "code": "internal_error", "message": "edge gateway error"}),
                        );
                    }
                    let refusal = match current {
                        EdgeMode::GrantDisabled => json!({
                            "ok": false,
                            "code": "cross_device_grant_disabled",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "failure_layer": "edge_routing"
                        }),
                        EdgeMode::ScopeViolation => json!({
                            "ok": false,
                            "code": "automation_device_scope_violation",
                            "message": "This automation principal is bound to one device and cannot route to another enrolled device.",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "failure_layer": "edge_routing",
                            "bound_device_id": SOURCE_DEV
                        }),
                        EdgeMode::TargetPausedNoMsg => json!({
                            "ok": false,
                            "code": "device_paused",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "failure_layer": "edge_routing",
                            "selected_device": {"device_id": TARGET_DEV, "name": "target-linux"}
                        }),
                        EdgeMode::TargetNotRoutableNoMsg => json!({
                            "ok": false,
                            "code": "device_not_routable",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "failure_layer": "edge_routing"
                        }),
                        EdgeMode::TargetRevokedNoMsg => json!({
                            "ok": false,
                            "code": "device_revoked",
                            "retryable": false,
                            "delivery_state": "not_delivered",
                            "failure_layer": "edge_routing"
                        }),
                        EdgeMode::UnknownDelivery500 => unreachable!(),
                    };
                    let text = serde_json::to_string(&refusal).unwrap();
                    (
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": text}],
                                "isError": true
                            }
                        }),
                    )
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            }
        });

        let cfg = CrossDeviceClientConfig::for_test(
            SOURCE_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            SOURCE_SECRET.to_owned(),
            6,
            "hash-h15b2".to_owned(),
        );
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        // 1. cross_device_grant_disabled -> exit 3, not_delivered, clear message & next_step, route=edge.
        *mode.lock().unwrap() = EdgeMode::GrantDisabled;
        let disabled = execute_with_context(&args(&["--on", "target-linux", "ls"]), false, &ctx);
        assert_eq!(disabled.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(disabled.payload["ok"], json!(false));
        assert_eq!(
            disabled.payload["code"],
            json!("cross_device_grant_disabled")
        );
        assert_eq!(disabled.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(disabled.payload["retryable"], json!(false));
        assert_eq!(disabled.payload["fallback_allowed"], json!(false));
        assert_eq!(
            disabled.payload["data"]["route"]["transport"],
            json!("edge")
        );
        assert_eq!(
            disabled.payload["data"]["target_device"]["device_id"],
            json!(TARGET_DEV)
        );
        assert_eq!(
            disabled.payload["data"]["source_device"]["device_id"],
            json!(SOURCE_DEV)
        );
        assert!(
            disabled.payload["message"]
                .as_str()
                .unwrap_or_default()
                .contains("CROSS_DEVICE_GRANT_ENABLED")
        );
        assert!(
            disabled.payload["next_step"]
                .as_str()
                .unwrap_or_default()
                .contains("CROSS_DEVICE_GRANT_ENABLED")
        );

        let disabled_text =
            execute_with_context(&args(&["--on", "target-linux", "status"]), true, &ctx);
        assert_eq!(
            disabled_text.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert!(disabled_text.stderr.contains("cross_device_grant_disabled"));
        assert!(
            disabled_text
                .stderr
                .contains("delivery_state: not_delivered")
        );
        assert!(disabled_text.stderr.contains("route=edge"));

        // 2. automation_device_scope_violation -> exit 3, not_delivered, no fallback.
        *mode.lock().unwrap() = EdgeMode::ScopeViolation;
        let scope =
            execute_with_context(&args(&["--on", "target-linux", "read", "t7"]), false, &ctx);
        assert_eq!(scope.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(scope.payload["ok"], json!(false));
        assert_eq!(
            scope.payload["code"],
            json!("automation_device_scope_violation")
        );
        assert_eq!(scope.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(scope.payload["retryable"], json!(false));
        assert_eq!(scope.payload["fallback_allowed"], json!(false));
        assert_eq!(scope.payload["data"]["route"]["transport"], json!("edge"));
        assert!(
            scope.payload["next_step"]
                .as_str()
                .unwrap_or_default()
                .contains("CROSS_DEVICE_GRANT_ENABLED")
        );

        // 3. Target not routable on Edge /mcp (paused / not_routable / revoked without message).
        *mode.lock().unwrap() = EdgeMode::TargetPausedNoMsg;
        let paused =
            execute_with_context(&args(&["--on", "target-linux", "get", "t7"]), false, &ctx);
        assert_eq!(paused.exit_code, exit_code::FAILED);
        assert_eq!(paused.payload["code"], json!("device_paused"));
        assert_eq!(paused.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(paused.payload["fallback_allowed"], json!(false));
        assert!(
            paused.payload["message"]
                .as_str()
                .unwrap_or_default()
                .contains("paused")
        );

        *mode.lock().unwrap() = EdgeMode::TargetNotRoutableNoMsg;
        let not_routable =
            execute_with_context(&args(&["--on", "target-linux", "schema"]), false, &ctx);
        assert_eq!(not_routable.exit_code, exit_code::FAILED);
        assert_eq!(not_routable.payload["code"], json!("device_not_routable"));
        assert_eq!(
            not_routable.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(not_routable.payload["fallback_allowed"], json!(false));
        assert!(
            not_routable.payload["message"]
                .as_str()
                .unwrap_or_default()
                .contains("not routable")
        );

        *mode.lock().unwrap() = EdgeMode::TargetRevokedNoMsg;
        let revoked = execute_with_context(&args(&["--on", "target-linux", "ls"]), false, &ctx);
        assert_eq!(revoked.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(revoked.payload["code"], json!("device_revoked"));
        assert_eq!(revoked.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(revoked.payload["fallback_allowed"], json!(false));
        assert!(
            revoked.payload["message"]
                .as_str()
                .unwrap_or_default()
                .contains("revoked")
        );

        // 4. Unknown delivery on Edge /mcp -> exit 4, delivery_state=unknown, zero retry.
        *mode.lock().unwrap() = EdgeMode::UnknownDelivery500;
        let mcp_before_unknown = fake_edge.mcp_call_count();
        let unknown =
            execute_with_context(&args(&["--on", "target-linux", "read", "t7"]), false, &ctx);
        assert_eq!(unknown.exit_code, exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT);
        assert_eq!(unknown.payload["ok"], json!(false));
        assert_eq!(unknown.payload["code"], json!("delivery_unknown"));
        assert_eq!(unknown.payload["delivery_state"], json!("unknown"));
        assert_eq!(unknown.payload["retryable"], json!(false));
        assert_eq!(unknown.payload["fallback_allowed"], json!(false));
        assert_eq!(
            fake_edge.mcp_call_count(),
            mcp_before_unknown + 1,
            "unknown delivery must never auto-retry"
        );

        // 5. `hm exec --on` has no Edge route and stays `unsupported` (exit 3) with zero Edge calls.
        //    Remote run/send/keys writes are routed through Edge and are covered by the H1-6
        //    `hm_cross_device_edge_write_*` tests instead.
        let devices_before_writes = fake_edge.devices_call_count();
        let mcp_before_writes = fake_edge.mcp_call_count();
        let exec_resp = execute_with_context(
            &args(&["--on", "target-linux", "exec", "--", "/bin/echo", "hi"]),
            false,
            &ctx,
        );
        assert_eq!(exec_resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(exec_resp.payload["code"], json!("unsupported"));
        assert_eq!(exec_resp.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(exec_resp.payload["fallback_allowed"], json!(false));
        assert_eq!(fake_edge.devices_call_count(), devices_before_writes);
        assert_eq!(fake_edge.mcp_call_count(), mcp_before_writes);
        assert_eq!(
            local_server.business_rpc_count(),
            0,
            "refused or failed cross-device Edge reads/writes must never fall back to local Core"
        );

        drop(fake_edge);
        drop(local_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn setup_h14_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, String) {
        let root = std::env::temp_dir().join(format!("hm-h14-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (work_dir, state_dir) = (root.join("workspace"), root.join("state"));
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&work_dir)
            .status()
            .unwrap()
            .success();
        assert!(git_ok);
        let canon = std::fs::canonicalize(&work_dir).unwrap();
        let work_str = canon.to_string_lossy().into_owned();
        (root, canon, state_dir, work_str)
    }

    #[cfg(unix)]
    fn h14_core_state(core_id: &str, work_str: &str) -> fake_core::FakeCoreState {
        fake_core::FakeCoreState {
            core_id: core_id.to_owned(),
            methods: [
                "server.status",
                "terminal.list",
                "terminal.get",
                "terminal.read",
            ]
            .map(str::to_owned)
            .into(),
            terminals: vec![json!({
                "address": "t1", "state": "live", "created_ms": 1_700_000_000_000u64,
                "cwd": work_str, "foreground": { "pid": std::process::id(), "cwd": work_str },
                "status": { "state": "idle" },
            })],
            hidden_finished: 0,
            screen_by_addr: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn h14_mcp_reply(id: Value, body: Value, is_err: bool) -> (u16, Value) {
        (
            200,
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "content": [{ "type": "text", "text": body.to_string() }], "isError": is_err }
            }),
        )
    }

    #[cfg(unix)]
    fn h14_perm(
        root: &Path,
        state: crate::macos_permissions::PermissionState,
        probe: &'static str,
        hint: &str,
    ) -> crate::macos_permissions::PermissionReport {
        crate::macos_permissions::PermissionReport {
            state,
            broker_installed: true,
            broker_path: root.join("broker"),
            broker_update_available: false,
            probe,
            hint: hint.to_owned(),
        }
    }

    #[cfg(unix)]
    fn h14_cmd(cmdline: &str, tty: bool, ctx: &HmLocalCoreContext) -> HmResponse {
        let argv: Vec<String> = cmdline.split_whitespace().map(str::to_owned).collect();
        execute_with_context(&argv, tty, ctx)
    }

    #[cfg(unix)]
    #[test]
    fn hm_h14_daily_verbs_main_path() {
        use crate::macos_permissions::PermissionState;
        use crate::runtime_adapter::RuntimeProcessAdmissionObservation;
        use fake_core::{EnvVarGuard, FakeCoreServer};

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_WRITE_ROOTS"),
            EnvVarGuard::remove("HERDR_MCP_TCC_BROKER"),
        );
        let (root, work, state_dir, work_str) = setup_h14_fixture("main");
        let file = work.join("notes.txt");
        let fstr = file.to_string_lossy().into_owned();
        let sock_path = root.join("core-h14-main.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let sock_str = sock_path.to_string_lossy().into_owned();
        let server =
            FakeCoreServer::start(&sock_path, h14_core_state("core_h14_main_01", &work_str));

        // Fake Edge /devices server with extra secret fields that MUST be stripped.
        let fake_edge = FakeHttpRouteServer::start(|method, path, _| {
            if method == "GET" && path == "/devices" {
                return (
                    200,
                    json!({ "ok": true, "devices": [
                        { "device_id": "dev_01J00000000000000000000001", "name": "local-mac", "authorization": "authorized", "scheduling": "enabled", "connection": "online", "health": "healthy", "runtime_version": "1.4.1", "runtime_generation": "rust-gen-local", "last_seen_at_ms": 1_700_000_000_000u64, "device_secret": "must-never-leak-secret", "ssh_target": "user@private-host" },
                        { "device_id": "dev_01J00000000000000000000002", "name": "peer-box", "authorization": "authorized", "scheduling": "enabled", "connection": "online", "health": "healthy", "runtime_version": "1.4.1", "runtime_generation": "rust-gen-peer", "last_seen_at_ms": 1_700_000_000_500u64, "auth_token": "must-never-leak-token" }
                    ]}),
                );
            }
            (404, json!({"ok": false, "code": "not_found"}))
        });
        let fake_mcp = FakeHttpRouteServer::start(|_, path, body| {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            if path == "/mcp" && req["method"] == "tools/call" {
                let p: Value = req
                    .pointer("/params/arguments/params")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                let payload = json!({
                    "ok": true, "task_id": "task_h14_01", "status": "dispatched",
                    "replayed": false, "wait_received": p["wait"],
                });
                return h14_mcp_reply(req["id"].clone(), payload, false);
            }
            (404, json!({"ok": false, "code": "not_found"}))
        });

        let stopped = crate::tailnet_localapi::TailnetStatus {
            backend_state: "Stopped".into(),
            self_node_stable_id: String::new(),
            self_user_id: String::new(),
            tailscale_ipv4s: Vec::new(),
        };
        let xdev_cfg = CrossDeviceClientConfig::for_test(
            "dev_01J00000000000000000000001".into(),
            "default".into(),
            fake_edge.origin.clone(),
            "secret-test-h14".into(),
            6,
            "hash-h14".into(),
        );
        let xdev_router = CrossDeviceTailnetRouter::new_for_test(
            Box::new(FakeTailnetStatus { status: stopped }),
            std::collections::HashMap::new(),
        );
        let base = HmLocalCoreContext::for_core_socket_with_state_dir(sock_path.clone(), state_dir)
            .with_permissions(Ok(h14_perm(
                &root,
                PermissionState::Granted,
                "broker_probe_ok",
                "granted",
            )))
            .with_doctor_admission(RuntimeProcessAdmissionObservation {
                admitted_backend: Some("herdr-core".into()),
                admitted_socket: Some(sock_str.clone()),
                health_reported_drift: false,
                drift_message: None,
            })
            .with_cross_device(xdev_cfg, xdev_router);

        // 1. `hm file write` (stdin + durable idempotent replay).
        let wctx = base.clone().with_stdin("line1 alpha\nline2\n");
        let wcmd = format!("file write {fstr} --idempotency-key h14-write-main-1");
        let r = h14_cmd(&wcmd, false, &wctx);
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(r.payload["delivery_state"], "delivered");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "line1 alpha\nline2\n"
        );
        let rep = h14_cmd(&wcmd, true, &wctx);
        assert_eq!(rep.exit_code, exit_code::OK, "{}", rep.stderr);
        assert_eq!(rep.payload["data"]["replayed"], true);
        assert!(rep.stdout.contains("replayed=true"));

        // 2. `hm file read` (JSON + text).
        let rcmd = format!("file read {fstr}");
        let r = h14_cmd(&rcmd, false, &base);
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(r.payload["data"]["content"], "line1 alpha\nline2\n");
        assert!(h14_cmd(&rcmd, true, &base).stdout.contains("line1 alpha"));

        // 3. `hm file edit` (exact replace + durable replay).
        let ecmd = format!(
            "file edit {fstr} --old alpha --new beta --confirm-dirty --idempotency-key h14-edit-main-1"
        );
        let r = h14_cmd(&ecmd, false, &base);
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(r.payload["data"]["replaced"], 1);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "line1 beta\nline2\n"
        );
        let rep = h14_cmd(&ecmd, false, &base);
        assert_eq!(rep.exit_code, exit_code::OK, "{}", rep.payload);
        assert_eq!(rep.payload["data"]["replayed"], true);

        // 4. `hm agent dispatch` (TUI backend + 20s wait clamp).
        let tui_ctx = HmLocalCoreContext::for_unified(
            TerminalsConfig::default(),
            CoreEndpointConfig::Disabled,
            TuiEndpointConfig::Disabled,
            None,
        )
        .with_local_mcp(format!("{}/mcp", fake_mcp.origin), "tok-h14".into());
        let r = h14_cmd(
            "agent dispatch tui:w1:p1 check --parent tui:w1:p0 --idempotency-key h14-dispatch-1 --wait --timeout-ms 45000",
            false,
            &tui_ctx,
        );
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(r.payload["data"]["task_id"], "task_h14_01");
        assert_eq!(r.payload["data"]["wait_received"]["timeout_ms"], 20_000);
        assert_eq!(fake_mcp.mcp_call_count(), 1);

        // 5. `hm status` exposes TCC/link and keeps ready=false when link is unknown.
        let r = h14_cmd("status", false, &base);
        let d = &r.payload["data"];
        assert_eq!(r.exit_code, exit_code::OK);
        assert_eq!(
            (
                &d["tcc_status"],
                &d["tcc_verified"],
                &d["link_health"],
                &d["ready"]
            ),
            (
                &json!("granted"),
                &json!(true),
                &json!("unknown"),
                &json!(false)
            )
        );
        assert!(!r.stdout.contains(&sock_str));

        // 6. `hm doctor` separates broker_file_access, core_command_path, and core_identity_drift.
        let r = h14_cmd("doctor", false, &base);
        let d = &r.payload["data"];
        assert_eq!(r.exit_code, exit_code::RUNTIME_UNAVAILABLE, "{}", r.payload);
        assert_eq!(d["broker_file_access"]["status"], "granted");
        assert_eq!(d["broker_file_access"]["verified"], true);
        assert_eq!(
            d["core_command_path"]["protected_roots"],
            "refused_unverified"
        );
        assert_eq!(d["core_command_path"]["protected_roots_allowed"], false);
        assert_eq!(d["core_identity_drift"]["state"], "matched");
        assert!(!r.stdout.contains(&sock_str));
        let txt = h14_cmd("doctor", true, &base).stdout;
        assert!(
            txt.contains("Ready:   no")
                && txt.contains("TCC:     granted (protected_roots=refused_unverified)")
                && txt.contains("drift=matched"),
            "{txt}"
        );

        // 7. `hm device ls` strips secrets and projects enrolled inventory.
        let r = h14_cmd("device ls", false, &base);
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(r.payload["data"]["count"], 2);
        assert_eq!(r.payload["data"]["devices"][0]["is_current_device"], true);
        for secret in [
            "must-never-leak-secret",
            "must-never-leak-token",
            "user@private-host",
        ] {
            assert!(!r.stdout.contains(secret));
        }
        let txt = h14_cmd("device ls", true, &base).stdout;
        assert!(txt.contains("local-mac (current)") && txt.contains("peer-box"));

        // 8. `hm permissions verify` exits 0 when granted and keeps Core protected roots refused.
        let r = h14_cmd("permissions verify", false, &base);
        let d = &r.payload["data"];
        assert_eq!(r.exit_code, exit_code::OK, "{}", r.payload);
        assert_eq!(
            (&d["tcc_status"], &d["verified"], &d["ready"]),
            (&json!("granted"), &json!(true), &json!(true))
        );
        assert_eq!(
            d["core_command_path"]["protected_roots"],
            "refused_unverified"
        );

        drop((fake_mcp, fake_edge, server));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_h14_daily_verbs_key_refusals() {
        use crate::macos_permissions::PermissionState;
        use crate::runtime_adapter::RuntimeProcessAdmissionObservation;
        use fake_core::{EnvVarGuard, FakeCoreServer};

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_WRITE_ROOTS"),
            EnvVarGuard::remove("HERDR_MCP_TCC_BROKER"),
        );
        let (root, work, state_dir, work_str) = setup_h14_fixture("refuse");
        let (plain_file, env_file) = (work.join("data.txt"), work.join(".env"));
        let pstr = plain_file.to_string_lossy().into_owned();
        let estr = env_file.to_string_lossy().into_owned();
        std::fs::write(&plain_file, "original-value\n").unwrap();
        std::fs::write(&env_file, "API_SECRET=super-secret-value\n").unwrap();

        let sock_path = root.join("core-h14-refuse.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let server =
            FakeCoreServer::start(&sock_path, h14_core_state("core_h14_refuse_01", &work_str));

        // Acquire a real root mutation lease (`lane_key = "*"`) held by another agent.
        let mut store = StateStore::open_in_dir(&state_dir, "state").unwrap();
        let acquired = store
            .acquire_mutation_lease(crate::state_store::MutationLeaseAcquireInput {
                project_root: &work_str,
                lane_key: Some("*"),
                intent: Some("write"),
                holder_id: "other-holder",
                lease_token: None,
                ttl_seconds: Some(300),
                workspace_id: None,
                pane_id: None,
                branch: None,
                now_ms: daily::hm_unix_now_ms(),
            })
            .unwrap();
        assert!(matches!(
            acquired,
            crate::state_store::MutationLeaseAcquireOutcome::Acquired { .. }
        ));
        drop(store);

        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            sock_path.clone(),
            state_dir.clone(),
        )
        .with_permissions(Ok(h14_perm(
            &root,
            PermissionState::Unknown,
            "unknown_probe",
            "unknown state",
        )))
        .with_doctor_admission(RuntimeProcessAdmissionObservation {
            admitted_backend: Some("tui".into()),
            admitted_socket: None,
            health_reported_drift: false,
            drift_message: None,
        });
        let deny = |r: HmResponse, code: &str| {
            assert_eq!(
                r.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "{}",
                r.payload
            );
            assert_eq!(r.payload["code"], code);
        };

        // 1. Root lease refusal on `file write` and `file edit`.
        let wcmd = format!("file write {pstr} --overwrite");
        let ecmd = format!("file edit {pstr} --old original-value --new mutated");
        deny(
            h14_cmd(&wcmd, false, &ctx.clone().with_stdin("overwritten\n")),
            "single_writer_lease_conflict",
        );
        deny(h14_cmd(&ecmd, false, &ctx), "single_writer_lease_conflict");
        assert_eq!(
            std::fs::read_to_string(&plain_file).unwrap(),
            "original-value\n"
        );

        // Reset state dir to clear root lease, then test busy-agent refusal.
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        // 2. Busy-agent refusal on `file write` and `file edit`.
        server.state.lock().unwrap().terminals[0]["status"] = json!({ "state": "working" });
        deny(
            h14_cmd(&wcmd, false, &ctx.clone().with_stdin("busy\n")),
            "agent_working",
        );
        deny(h14_cmd(&ecmd, false, &ctx), "agent_working");
        assert_eq!(
            std::fs::read_to_string(&plain_file).unwrap(),
            "original-value\n"
        );
        server.state.lock().unwrap().terminals[0]["status"] = json!({ "state": "idle" });

        // 3. Secret-path refusal on `file read` and `file write`.
        let sr = h14_cmd(&format!("file read {estr}"), false, &ctx);
        assert!(!sr.stdout.contains("super-secret-value"));
        deny(sr, "secret_path_denied");
        deny(
            h14_cmd(
                &format!("file write {estr} --overwrite"),
                false,
                &ctx.clone().with_stdin("API_SECRET=x\n"),
            ),
            "secret_path_denied",
        );
        assert_eq!(
            std::fs::read_to_string(&env_file).unwrap(),
            "API_SECRET=super-secret-value\n"
        );

        // 4. Idempotent replay conflict: same key + different payload refused.
        let ccmd = format!(
            "file write {pstr} --overwrite --confirm-dirty --idempotency-key h14-conflict-key"
        );
        assert_eq!(
            h14_cmd(&ccmd, false, &ctx.clone().with_stdin("first-content\n")).exit_code,
            exit_code::OK
        );
        let conflict = h14_cmd(&ccmd, false, &ctx.clone().with_stdin("different-content\n"));
        assert_ne!(conflict.exit_code, exit_code::OK);
        assert_eq!(conflict.payload["ok"], false);
        assert_eq!(
            std::fs::read_to_string(&plain_file).unwrap(),
            "first-content\n"
        );

        // 5. TCC unknown ≠ ready across `permissions verify`, `doctor`, `status`, plus drift & `permissions setup`.
        let pv = h14_cmd("permissions verify", false, &ctx);
        assert_eq!(
            (
                &pv.payload["data"]["tcc_status"],
                &pv.payload["data"]["verified"],
                &pv.payload["data"]["ready"]
            ),
            (&json!("unknown"), &json!(false), &json!(false))
        );
        deny(pv, "tcc_unverified");
        let dr = h14_cmd("doctor", false, &ctx);
        let dd = &dr.payload["data"];
        assert_eq!(dr.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(
            (
                &dd["tcc_status"],
                &dd["tcc_verified"],
                &dd["core_identity_drift"]["drifted"],
                &dd["service_health"],
                &dd["ready"]
            ),
            (
                &json!("unknown"),
                &json!(false),
                &json!(true),
                &json!("fail"),
                &json!(false)
            )
        );
        let st = h14_cmd("status", false, &ctx);
        assert_eq!(
            (
                &st.payload["data"]["tcc_status"],
                &st.payload["data"]["tcc_verified"],
                &st.payload["data"]["ready"]
            ),
            (&json!("unknown"), &json!(false), &json!(false))
        );
        deny(h14_cmd("permissions setup", false, &ctx), "unsupported");

        // 6. Core local-method refusal on `hm agent dispatch` (ZERO business RPCs).
        let rpcs = server.business_rpc_count();
        let cr = h14_cmd(
            "agent dispatch core:t1 hello --parent core:t0 --idempotency-key h14-core-refuse-1",
            false,
            &ctx,
        );
        assert_eq!(
            cr.payload["data"]["required_capability"],
            "tui_backend_isolation"
        );
        assert_eq!(cr.payload["fallback_allowed"], false);
        deny(cr, "runtime_capability_unsupported");
        assert_eq!(server.business_rpc_count(), rpcs);

        // 7. Agent gate refusal on `hm agent dispatch` (TUI backend).
        let gate_mcp = FakeHttpRouteServer::start(|_, path, body| {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            if path == "/mcp" {
                let err = json!({ "ok": false, "code": "task_blocked_on_gate", "message": "task is blocked on an unresolved agent decision gate" });
                return h14_mcp_reply(req["id"].clone(), err, true);
            }
            (404, json!({"ok": false, "code": "not_found"}))
        });
        let tui_gate = HmLocalCoreContext::for_unified(
            TerminalsConfig::default(),
            CoreEndpointConfig::Disabled,
            TuiEndpointConfig::Disabled,
            None,
        )
        .with_local_mcp(format!("{}/mcp", gate_mcp.origin), "tok-gate".into());
        let gr = h14_cmd(
            "agent dispatch tui:w1:p1 continue --parent tui:w1:p0 --idempotency-key h14-gate-1",
            false,
            &tui_gate,
        );
        assert_eq!(gr.payload["fallback_allowed"], false);
        deny(gr, "task_blocked_on_gate");

        // 8. Cross-device file and agent writes stay `unsupported` (exit 3) with zero local mutations.
        let rpcs_xdev = server.business_rpc_count();
        for xcmd in [
            format!("--on dev_peer file read {pstr}"),
            format!("--on dev_peer file write {pstr} --overwrite"),
            format!("--on dev_peer file edit {pstr} --old first --new second"),
            "--on dev_peer agent dispatch tui:w1:p1 hi --parent tui:w1:p0 --idempotency-key xdev-1"
                .into(),
            "agent dispatch dev_peer/tui:w1:p1 hi --parent tui:w1:p0 --idempotency-key xdev-2"
                .into(),
        ] {
            let r = h14_cmd(&xcmd, false, &ctx);
            assert_eq!(r.payload["fallback_allowed"], false);
            deny(r, "unsupported");
        }
        assert_eq!(server.business_rpc_count(), rpcs_xdev);
        assert_eq!(
            std::fs::read_to_string(&plain_file).unwrap(),
            "first-content\n"
        );

        drop((gate_mcp, server));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_edge_write_main_path_run_send_keys_delivered() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const REMOTE_DEV: &str = "dev_01J9Z000000000000000000002";
        const DEVICE_SECRET: &str = "sec_h16_never_leak_credential";

        let root = fake_core::temp_socket_dir("h16-main");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-untouched".to_owned(),
                methods: vec![
                    "terminal.run".to_owned(),
                    "terminal.send".to_owned(),
                    "terminal.keys".to_owned(),
                ],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let fake_edge = FakeHttpRouteServer::start_with_headers(move |method, path, hdrs, body| {
            let auth = hdrs
                .iter()
                .find(|(k, _)| k == "authorization")
                .map(|(_, v)| v.as_str());
            let ws = hdrs
                .iter()
                .find(|(k, _)| k == "x-herdr-workstation")
                .map(|(_, v)| v.as_str());
            assert_eq!(auth, Some("Bearer sec_h16_never_leak_credential"));
            assert_eq!(ws, Some(LOCAL_DEV));

            match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [{
                            "device_id": REMOTE_DEV,
                            "name": "peer-laptop",
                            "authorization": "active",
                            "scheduling": "enabled",
                            "connection": "online",
                            "health": "ok"
                        }]
                    }),
                ),
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).unwrap();
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    assert_eq!(req["params"]["name"], json!("herdr_call"));
                    let args = req["params"]["arguments"].as_object().unwrap();
                    assert_eq!(args["device"], json!(REMOTE_DEV));
                    let rpc_method = args["method"].as_str().unwrap();
                    let inner = args["params"].as_object().unwrap();
                    let tool_payload = match rpc_method {
                        "herdr_mcp.terminal.run" => {
                            assert_eq!(inner["backend_instance"], json!("core"));
                            assert_eq!(inner["argv"], json!(["/bin/echo", "hi"]));
                            assert_eq!(inner["cwd"], json!("/tmp"));
                            json!({
                                "ok": true,
                                "runtime": "herdr-core",
                                "target": "core:t9",
                                "delivery_state": "delivered",
                                "endpoint_identity": "remote-core-1"
                            })
                        }
                        "herdr_mcp.terminal.send" => {
                            assert_eq!(inner["target"], json!("core:t9"));
                            assert_eq!(inner["text"], json!("echo ok"));
                            assert_eq!(inner["if"], json!("idle"));
                            json!({
                                "ok": true,
                                "runtime": "herdr-core",
                                "target": "core:t9",
                                "delivery_state": "delivered"
                            })
                        }
                        "herdr_mcp.terminal.keys" => {
                            assert_eq!(inner["target"], json!("core:t9"));
                            assert_eq!(inner["keys"], json!(["Enter"]));
                            assert_eq!(inner["allow_submit"], json!(true));
                            json!({
                                "ok": true,
                                "runtime": "herdr-core",
                                "target": "core:t9",
                                "delivery_state": "delivered"
                            })
                        }
                        other => panic!("unexpected herdr_call method {other}"),
                    };
                    (
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": serde_json::to_string(&tool_payload).unwrap()}]
                            }
                        }),
                    )
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            }
        });

        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            DEVICE_SECRET.to_owned(),
            6,
            "hash-h16".to_owned(),
        );
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        for (argv, expected_cmd) in [
            (
                &[
                    "--on",
                    "peer-laptop",
                    "run",
                    "--cwd",
                    "/tmp",
                    "--",
                    "/bin/echo",
                    "hi",
                ][..],
                "run",
            ),
            (
                &["--on", "peer-laptop", "send", "core:t9", "echo ok"][..],
                "send",
            ),
            (
                &[
                    "--on",
                    "peer-laptop",
                    "keys",
                    "core:t9",
                    "Enter",
                    "--allow-submit",
                ][..],
                "keys",
            ),
        ] {
            let resp = execute_with_context(&args(argv), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::OK, "{argv:?}: {}", resp.payload);
            assert_eq!(resp.payload["ok"], json!(true));
            assert_eq!(resp.payload["command"], json!(expected_cmd));
            assert_eq!(resp.payload["delivery_state"], json!("delivered"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
            assert_eq!(resp.payload["data"]["route"]["transport"], json!("edge"));
            assert_eq!(
                resp.payload["data"]["target_device"]["device_id"],
                json!(REMOTE_DEV)
            );
            assert_eq!(
                resp.payload["data"]["source_device"]["device_id"],
                json!(LOCAL_DEV)
            );
            assert!(!resp.stdout.contains(DEVICE_SECRET));
            assert!(!resp.stderr.contains(DEVICE_SECRET));
        }

        assert_eq!(fake_edge.mcp_call_count(), 3);
        assert_eq!(local_server.business_rpc_count(), 0);
        drop((fake_edge, local_server));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_edge_write_failure_path_receipt_missing_and_unknown_delivery() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const REMOTE_DEV: &str = "dev_01J9Z000000000000000000002";

        let root = fake_core::temp_socket_dir("h16-fail");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-untouched".to_owned(),
                methods: vec!["terminal.send".to_owned()],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let fake_edge = FakeHttpRouteServer::start(move |method, path, body| {
            match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [{
                            "device_id": REMOTE_DEV,
                            "name": "peer-laptop",
                            "authorization": "active",
                            "scheduling": "enabled",
                            "connection": "online",
                            "health": "ok"
                        }]
                    }),
                ),
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).unwrap();
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let text = req["params"]["arguments"]["params"]["text"]
                        .as_str()
                        .unwrap_or("");
                    if text == "trigger-500" {
                        return (500, json!({"ok": false, "code": "edge_internal_error"}));
                    }
                    let refusal = if text == "trigger-disabled" {
                        json!({
                            "ok": false,
                            "code": "cross_device_grant_disabled",
                            "delivery_state": "not_delivered",
                            "retryable": false,
                            "message": "Cross-device grants are disabled on this Edge deployment."
                        })
                    } else {
                        json!({
                            "ok": false,
                            "code": "creation_receipt_missing",
                            "runtime": "herdr-core",
                            "delivery_state": "not_delivered",
                            "retryable": false,
                            "fallback_allowed": false,
                            "message": "refusing write: terminal has no durable creation receipt"
                        })
                    };
                    (
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": true,
                                "content": [{"type": "text", "text": serde_json::to_string(&refusal).unwrap()}]
                            }
                        }),
                    )
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            }
        });

        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            "sec_h16_fail_test".to_owned(),
            6,
            "hash-h16".to_owned(),
        );
        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test());

        // 0. `hm run --on` without `--cwd` fails locally with a clear usage error before any network call.
        let missing_cwd = execute_with_context(
            &args(&["--on", "peer-laptop", "run", "--", "/bin/echo", "hi"]),
            false,
            &ctx,
        );
        assert_eq!(missing_cwd.exit_code, exit_code::USAGE);
        assert_eq!(missing_cwd.payload["ok"], json!(false));
        assert_eq!(missing_cwd.payload["code"], json!("invalid_argument"));
        assert_eq!(
            missing_cwd.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(missing_cwd.payload["fallback_allowed"], json!(false));
        assert_eq!(fake_edge.devices_call_count(), 0);
        assert_eq!(fake_edge.mcp_call_count(), 0);

        // 1. Target receipt refusal surfaces clearly as not_delivered (exit 3), zero local fallback.
        let receipt_resp = execute_with_context(
            &args(&["--on", "peer-laptop", "send", "core:t7", "hello"]),
            false,
            &ctx,
        );
        assert_eq!(receipt_resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(receipt_resp.payload["ok"], json!(false));
        assert_eq!(
            receipt_resp.payload["code"],
            json!("creation_receipt_missing")
        );
        assert_eq!(
            receipt_resp.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(receipt_resp.payload["fallback_allowed"], json!(false));
        assert_eq!(fake_edge.mcp_call_count(), 1);

        // 2. Edge kill switch refusal maps cleanly as not_delivered (exit 3).
        let disabled_resp = execute_with_context(
            &args(&["--on", "peer-laptop", "send", "core:t7", "trigger-disabled"]),
            false,
            &ctx,
        );
        assert_eq!(
            disabled_resp.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            disabled_resp.payload["code"],
            json!("cross_device_grant_disabled")
        );
        assert_eq!(
            disabled_resp.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(disabled_resp.payload["fallback_allowed"], json!(false));
        assert_eq!(fake_edge.mcp_call_count(), 2);

        // 3. Unknown delivery (HTTP 500) -> exit 4, delivery_state=unknown, zero retry, zero local fallback.
        let unknown_resp = execute_with_context(
            &args(&["--on", "peer-laptop", "send", "core:t7", "trigger-500"]),
            false,
            &ctx,
        );
        assert_eq!(
            unknown_resp.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT
        );
        assert_eq!(unknown_resp.payload["ok"], json!(false));
        assert_eq!(unknown_resp.payload["delivery_state"], json!("unknown"));
        assert_eq!(unknown_resp.payload["retryable"], json!(false));
        assert_eq!(unknown_resp.payload["fallback_allowed"], json!(false));
        assert_eq!(
            fake_edge.mcp_call_count(),
            3,
            "unknown write delivery must never auto-retry"
        );
        assert_eq!(local_server.business_rpc_count(), 0);

        drop((fake_edge, local_server));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_h17_wait_events_put_kill_main_path() {
        let _env_guard = crate::test_env::lock();
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000701";
        const PEER_DEV: &str = "dev_01J9Z000000000000000000702";
        let _ro = fake_core::EnvVarGuard::remove("HERDR_MCP_READONLY");

        let root = fake_core::temp_socket_dir("h17-main");
        let state_dir = root.join("state");
        let repo_dir = root.join("repo");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        let repo_canon = std::fs::canonicalize(&repo_dir).unwrap();
        let _write_roots =
            fake_core::EnvVarGuard::set("HERDR_MCP_WRITE_ROOTS", repo_canon.to_str().unwrap());
        let allowed_file = repo_canon.join("note.txt");
        std::fs::write(&allowed_file, "hello-put-payload").unwrap();

        let sock_path = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let core_server = fake_core::FakeCoreServer::start_with_write(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "core-h17-main".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.put".to_owned(),
                    "terminal.kill".to_owned(),
                ],
                terminals: vec![json!({
                    "address": "t1",
                    "state": "live",
                    "cwd": repo_canon.to_string_lossy(),
                    "title": "main",
                    "created_ms": 1_796_700_000_001u64,
                    "reported": true,
                    "keep": false,
                    "turn": 1,
                    "status": { "state": "idle" },
                    "foreground": {
                        "pid": std::process::id(),
                        "name": "sh",
                        "cwd": repo_canon.to_string_lossy(),
                    }
                })],
                hidden_finished: 0,
                screen_by_addr: vec![("t1".to_owned(), "booting...\nREADY\n".to_owned())],
            },
            fake_core::FakeCoreWriteExt {
                next_seq: 1,
                ..Default::default()
            },
        );

        let fake_http =
            FakeHttpRouteServer::start(move |method, path, body| match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [
                            {
                                "device_id": LOCAL_DEV,
                                "name": "local-box",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            },
                            {
                                "device_id": PEER_DEV,
                                "name": "peer-box",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": "online",
                                "health": "ok"
                            }
                        ]
                    }),
                ),
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).expect("jsonrpc");
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let tool = req.pointer("/params/name").and_then(Value::as_str);
                    let result_json = match tool {
                        Some("herdr_since") => {
                            let cursor = req
                                .pointer("/params/arguments/cursor")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let all_events = vec![
                                json!({"cursor": 11, "type": "pane.update", "workspace_id": "w1"}),
                                json!({"cursor": 12, "type": "agent.idle", "workspace_id": "w1"}),
                                json!({"cursor": 13, "type": "pane.update", "workspace_id": "w1"}),
                            ];
                            let events: Vec<Value> = all_events
                                .into_iter()
                                .filter(|e| e["cursor"].as_u64().unwrap_or(0) > cursor)
                                .collect();
                            json!({
                                "ok": true,
                                "boot_id": "boot-h17",
                                "cursor": 13,
                                "cursor_reset": false,
                                "event_count": events.len(),
                                "events": events,
                                "agents": [],
                                "workspaces": [],
                            })
                        }
                        Some("herdr_call") => {
                            let m = req
                                .pointer("/params/arguments/method")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            assert_eq!(
                                m, TERMINAL_READ_METHOD,
                                "cross-device wait must use read-classified terminal.read"
                            );
                            json!({
                                "ok": true,
                                "runtime": "core",
                                "endpoint_identity": "core-peer",
                                "object_generation": "core-peer:t7:1796700000009",
                                "text": "peer line\nREMOTE_OK\n",
                                "complete": true,
                            })
                        }
                        _ => json!({"ok": false, "code": "unknown_tool"}),
                    };
                    (
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": result_json.to_string() }],
                                "isError": false,
                            }
                        }),
                    )
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            });

        let xdev_cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_http.origin.clone(),
            "sec_h17_test_token".to_owned(),
            6,
            "hash-h17".to_owned(),
        );
        let core_ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            sock_path.clone(),
            state_dir.clone(),
        )
        .with_cross_device(
            xdev_cfg.clone(),
            CrossDeviceTailnetRouter::new_unavailable_for_test(),
        );

        // 1. `hm wait` local match + 20s clamp, virtual-time clamp->checkpoint (past 15s),
        //    and late match (>15s, <20s) without sleeping 20 real seconds.
        let wait_hit = execute_with_context(
            &args(&["wait", "core:t1", "--for", "READY", "--timeout-ms", "60000"]),
            false,
            &core_ctx,
        );
        assert_eq!(wait_hit.exit_code, exit_code::OK, "{}", wait_hit.payload);
        assert_eq!(wait_hit.payload["ok"], json!(true));
        assert_eq!(
            wait_hit.payload["data"]["wait"]["outcome"],
            json!("matched")
        );
        assert_eq!(wait_hit.payload["data"]["wait"]["clamped"], json!(true));
        assert_eq!(
            wait_hit.payload["data"]["wait"]["effective_timeout_ms"],
            json!(20_000)
        );

        let mut vclock_ctx = core_ctx.clone();
        vclock_ctx.daily.wait_virtual_step_ms = Some(4_000);
        let wait_ckpt = execute_with_context(
            &args(&[
                "wait",
                "core:t1",
                "--for",
                "NEVER_SEEN",
                "--timeout-ms",
                "60000",
            ]),
            false,
            &vclock_ctx,
        );
        assert_eq!(wait_ckpt.exit_code, exit_code::OK, "{}", wait_ckpt.payload);
        assert_eq!(wait_ckpt.payload["ok"], json!(true));
        assert_eq!(
            wait_ckpt.payload["data"]["wait"]["outcome"],
            json!("checkpoint")
        );
        assert_eq!(
            wait_ckpt.payload["data"]["wait"]["reason"],
            json!("timeout")
        );
        assert_eq!(wait_ckpt.payload["data"]["wait"]["matched"], json!(false));
        assert_eq!(wait_ckpt.payload["data"]["wait"]["clamped"], json!(true));
        assert_eq!(
            wait_ckpt.payload["data"]["wait"]["effective_timeout_ms"],
            json!(20_000)
        );
        assert_eq!(
            wait_ckpt.payload["data"]["wait"]["elapsed_ms"],
            json!(20_000)
        );

        {
            let mut w = core_server.write.lock().unwrap();
            for _ in 0..4 {
                w.read_replies.push_back("booting...\n".to_owned());
            }
            w.read_replies.push_back("booting...\nLATE_OK\n".to_owned());
        }
        let wait_late = execute_with_context(
            &args(&["wait", "core:t1", "--for", "LATE_OK"]),
            false,
            &vclock_ctx,
        );
        assert_eq!(wait_late.exit_code, exit_code::OK, "{}", wait_late.payload);
        assert_eq!(wait_late.payload["ok"], json!(true));
        assert_eq!(
            wait_late.payload["data"]["wait"]["outcome"],
            json!("matched")
        );
        assert_eq!(wait_late.payload["data"]["wait"]["matched"], json!(true));
        assert_eq!(
            wait_late.payload["data"]["wait"]["elapsed_ms"],
            json!(16_000)
        );

        let wait_remote = execute_with_context(
            &args(&[
                "--on",
                "peer-box",
                "wait",
                "core:t7",
                "--for",
                "REMOTE_OK",
                "--timeout-ms",
                "200",
            ]),
            false,
            &core_ctx,
        );
        assert_eq!(
            wait_remote.exit_code,
            exit_code::OK,
            "{}",
            wait_remote.payload
        );
        assert_eq!(
            wait_remote.payload["data"]["wait"]["outcome"],
            json!("matched")
        );
        assert_eq!(
            wait_remote.payload["data"]["target_device"]["device_id"],
            json!(PEER_DEV)
        );

        // 2. `hm events` local bounded page + next_cursor, plus cross-device read-classified route.
        let mut tui_ctx = HmLocalCoreContext::for_unified(
            TerminalsConfig::default(),
            CoreEndpointConfig::Disabled,
            TuiEndpointConfig::Configured(root.join("unused-tui.sock")),
            None,
        )
        .with_local_mcp(format!("{}/mcp", fake_http.origin), "tok-h17".into())
        .with_cross_device(
            xdev_cfg,
            CrossDeviceTailnetRouter::new_unavailable_for_test(),
        );
        tui_ctx.backend_selection = Some(RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        });
        let ev_page = execute_with_context(
            &args(&["events", "--since", "10", "--limit", "2"]),
            false,
            &tui_ctx,
        );
        assert_eq!(ev_page.exit_code, exit_code::OK, "{}", ev_page.payload);
        assert_eq!(ev_page.payload["data"]["event_count"], json!(2));
        assert_eq!(ev_page.payload["data"]["total_events"], json!(3));
        assert_eq!(ev_page.payload["data"]["truncated"], json!(true));
        assert_eq!(ev_page.payload["data"]["next_cursor"], json!(12));

        let ev_remote = execute_with_context(
            &args(&["--on", "peer-box", "events", "--since", "12"]),
            false,
            &tui_ctx,
        );
        assert_eq!(ev_remote.exit_code, exit_code::OK, "{}", ev_remote.payload);
        assert_eq!(ev_remote.payload["data"]["event_count"], json!(1));
        assert_eq!(ev_remote.payload["data"]["truncated"], json!(false));
        assert_eq!(ev_remote.payload["data"]["next_cursor"], json!(13));
        assert_eq!(
            ev_remote.payload["data"]["target_device"]["device_id"],
            json!(PEER_DEV)
        );

        // 3. `hm put` admits file inside validated root and sends base64 via Core `terminal.put`.
        let put_resp = execute_with_context(
            &args(&["put", "core:t1", allowed_file.to_str().unwrap()]),
            false,
            &core_ctx,
        );
        assert_eq!(put_resp.exit_code, exit_code::OK, "{}", put_resp.payload);
        assert_eq!(put_resp.payload["ok"], json!(true));
        assert_eq!(put_resp.payload["data"]["name"], json!("note.txt"));
        assert_eq!(
            put_resp.payload["data"]["bytes"],
            json!("hello-put-payload".len())
        );
        assert_eq!(
            put_resp.payload["data"]["path"],
            json!("/tmp/core-sidecar/t1/note.txt")
        );
        assert_eq!(core_server.write.lock().unwrap().recorded_puts.len(), 1);

        // 4. `hm kill` ends a terminal created by `hm run` with a durable B4 creation receipt.
        let run_resp = execute_with_context(
            &args(&[
                "run",
                "--cwd",
                repo_canon.to_str().unwrap(),
                "--",
                "sh",
                "-c",
                "true",
            ]),
            false,
            &core_ctx,
        );
        assert_eq!(run_resp.exit_code, exit_code::OK, "{}", run_resp.payload);
        let created_target = run_resp.payload["target"].as_str().unwrap().to_owned();
        let kill_resp = execute_with_context(
            &args(&["kill", &created_target, "--confirm"]),
            false,
            &core_ctx,
        );
        assert_eq!(kill_resp.exit_code, exit_code::OK, "{}", kill_resp.payload);
        assert_eq!(kill_resp.payload["ok"], json!(true));
        assert_eq!(kill_resp.payload["data"]["killed"], json!(true));
        assert_eq!(kill_resp.payload["data"]["receipt_reclaimed"], json!(true));
        assert!(
            kill_resp.payload["data"]["creation_receipt_op_id"]
                .as_str()
                .is_some()
        );
        assert_eq!(core_server.write.lock().unwrap().recorded_kills.len(), 1);

        // 5. `hm label` sets managed metadata on a fresh receipt-owned terminal.
        let label_run = execute_with_context(
            &args(&[
                "run",
                "--cwd",
                repo_canon.to_str().unwrap(),
                "--",
                "sh",
                "-c",
                "true",
            ]),
            false,
            &core_ctx,
        );
        assert_eq!(label_run.exit_code, exit_code::OK, "{}", label_run.payload);
        let label_target = label_run.payload["target"].as_str().unwrap().to_owned();
        let label_resp = execute_with_context(
            &args(&["label", &label_target, "release"]),
            false,
            &core_ctx,
        );
        assert_eq!(
            label_resp.exit_code,
            exit_code::OK,
            "{}",
            label_resp.payload
        );
        assert_eq!(label_resp.payload["data"]["label"], json!("release"));
        assert_eq!(label_resp.payload["runtime"], json!("core"));

        drop((fake_http, core_server));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_h17_wait_events_put_kill_key_refusals_and_surface_bounds() {
        let _env_guard = crate::test_env::lock();
        let _ro = fake_core::EnvVarGuard::remove("HERDR_MCP_READONLY");
        let root = fake_core::temp_socket_dir("h17-refuse");
        let state_dir = root.join("state");
        let repo_dir = root.join("repo");
        let outside_dir = root.join("outside");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let repo_canon = std::fs::canonicalize(&repo_dir).unwrap();
        let outside_file = std::fs::canonicalize(&outside_dir)
            .unwrap()
            .join("escape.txt");
        std::fs::write(&outside_file, "blocked").unwrap();
        let allowed_file = repo_canon.join("ok.txt");
        std::fs::write(&allowed_file, "ok").unwrap();

        let sock_path = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let core_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "core-h17-refuse".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.put".to_owned(),
                    "terminal.kill".to_owned(),
                ],
                terminals: vec![json!({
                    "address": "t1",
                    "state": "live",
                    "cwd": repo_canon.to_string_lossy(),
                    "title": "user-owned",
                    "created_ms": 1_796_700_000_005u64,
                    "reported": true,
                    "keep": false,
                    "turn": 1,
                    "status": { "state": "idle" },
                    "foreground": {
                        "pid": std::process::id(),
                        "name": "sh",
                        "cwd": repo_canon.to_string_lossy(),
                    }
                })],
                hidden_finished: 0,
                screen_by_addr: vec![("t1".to_owned(), "hello\n".to_owned())],
            },
        );
        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(sock_path.clone(), state_dir);

        // 1. `hm wait` refusal: missing target fails (exit 1), never masked as checkpoint.
        let wait_missing = execute_with_context(
            &args(&[
                "wait",
                "core:missing",
                "--for",
                "READY",
                "--timeout-ms",
                "50",
            ]),
            false,
            &ctx,
        );
        assert_eq!(wait_missing.exit_code, exit_code::FAILED);
        assert_eq!(wait_missing.payload["ok"], json!(false));

        // 2. `hm events` refusal: Core backend has no `herdr_since` route -> unsupported (exit 3)
        //    with an actionable next_step.
        let ev_core = execute_with_context(&args(&["events"]), false, &ctx);
        assert_eq!(ev_core.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(
            ev_core.payload["code"],
            json!("runtime_capability_unsupported")
        );
        assert_eq!(ev_core.payload["fallback_allowed"], json!(false));
        let ev_next = ev_core.payload["next_step"].as_str().unwrap_or("");
        assert!(
            ev_next.contains("herdr-core") && ev_next.contains("hm wait"),
            "unexpected events next_step: {ev_next}"
        );

        // 3. `hm put` refusal: outside allowed roots + cross-device -> refused with ZERO terminal.put RPCs.
        let put_outside = execute_with_context(
            &args(&["put", "core:t1", outside_file.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert_eq!(put_outside.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(put_outside.payload["code"], json!("outside_managed_roots"));
        assert_eq!(
            put_outside.payload["delivery_state"],
            json!("not_delivered")
        );

        let put_remote = execute_with_context(
            &args(&[
                "--on",
                "peer-box",
                "put",
                "core:t1",
                allowed_file.to_str().unwrap(),
            ]),
            false,
            &ctx,
        );
        assert_eq!(put_remote.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(put_remote.payload["code"], json!("unsupported"));
        assert_eq!(core_server.write.lock().unwrap().recorded_puts.len(), 0);

        // 4. `hm kill` refusals:
        //    - missing `--confirm` -> `confirmation_required`, `not_delivered`, ZERO RPCs;
        //    - unreceipted user terminal with `--confirm` -> `creation_receipt_missing`, ZERO terminal.kill RPCs;
        //    - cross-device -> `unsupported`.
        let rpcs_before_kill = core_server
            .business_rpcs
            .load(std::sync::atomic::Ordering::SeqCst);
        let kill_no_confirm = execute_with_context(&args(&["kill", "core:t1"]), false, &ctx);
        assert_eq!(
            kill_no_confirm.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            kill_no_confirm.payload["code"],
            json!("confirmation_required")
        );
        assert_eq!(
            kill_no_confirm.payload["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(
            core_server
                .business_rpcs
                .load(std::sync::atomic::Ordering::SeqCst),
            rpcs_before_kill,
            "kill without --confirm must emit zero RPCs"
        );

        let kill_user = execute_with_context(&args(&["kill", "core:t1", "--confirm"]), false, &ctx);
        assert_eq!(kill_user.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(kill_user.payload["code"], json!("creation_receipt_missing"));
        assert_eq!(kill_user.payload["delivery_state"], json!("not_delivered"));

        // Wired writes reach the same creation-receipt gate (`rm` requires --confirm; `label`/`interrupt` do not).
        for argv in [
            &["rm", "core:t1", "--confirm"][..],
            &["label", "core:t1", "release"][..],
            &["interrupt", "core:t1"][..],
        ] {
            let resp = execute_with_context(&args(argv), false, &ctx);
            assert_eq!(
                resp.payload["code"],
                json!("creation_receipt_missing"),
                "{argv:?}"
            );
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
        }

        let kill_remote = execute_with_context(
            &args(&["--on", "peer-box", "kill", "core:t1", "--confirm"]),
            false,
            &ctx,
        );
        assert_eq!(kill_remote.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(kill_remote.payload["code"], json!("unsupported"));
        assert_eq!(core_server.write.lock().unwrap().recorded_kills.len(), 0);

        // 5. Surface bounds: `keep` has no backend verb and is no longer advertised.
        let keep = execute_with_context(&args(&["keep", "core:t1"]), false, &ctx);
        assert_eq!(keep.exit_code, exit_code::USAGE);
        assert_eq!(keep.payload["code"], json!("unknown_command"));
        assert!(find_spec("keep").is_none());
        let help = execute(&args(&["--help"]), true);
        let forbidden = [
            (
                "server",
                "Run 'herdr-mcp service status' instead, or run 'hm --help' to see hm commands.",
            ),
            (
                "service",
                "Run 'herdr-mcp service status' instead, or run 'hm --help' to see hm commands.",
            ),
            (
                "update",
                "Run 'herdr-mcp update status' instead, or run 'hm --help' to see hm commands.",
            ),
            (
                "link",
                "Run 'herdr-mcp link status' instead, or run 'hm --help' to see hm commands.",
            ),
            (
                "worker",
                "Run 'herdr-mcp --help' instead, or run 'hm --help' to see hm commands.",
            ),
        ];
        for (forbidden, expected_next) in forbidden {
            assert!(
                find_spec(forbidden).is_none(),
                "{forbidden} must never be in hm COMMAND_CATALOG"
            );
            let r = execute(&args(&[forbidden]), false);
            assert_eq!(r.exit_code, exit_code::USAGE);
            assert_eq!(r.payload["code"], json!("unknown_command"));
            assert_eq!(r.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(r.payload["next_step"], json!(expected_next));
            assert!(
                !help.stdout.contains(&format!("  {forbidden} ")),
                "hm --help must not list {forbidden}"
            );
        }

        drop(core_server);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_wired_writes_none_mode_and_help_alignment() {
        use fake_core::EnvVarGuard;

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_READONLY"),
            EnvVarGuard::remove("COLUMNS"),
        );
        let state = std::env::temp_dir().join(format!("hm-wired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(&state).unwrap();
        let ctx = HmLocalCoreContext::for_none(Vec::new(), state.clone());

        // F3 gates: only lifecycle verbs (kill, rm) require --confirm.
        let rm_unconfirmed = execute_with_context(&args(&["rm", "core:t1"]), false, &ctx);
        assert_eq!(
            rm_unconfirmed.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            rm_unconfirmed.payload["code"],
            json!("confirmation_required")
        );

        let label_confirm_rejected = execute_with_context(
            &args(&["label", "core:t1", "release", "--confirm"]),
            false,
            &ctx,
        );
        assert_eq!(label_confirm_rejected.exit_code, exit_code::USAGE);
        assert_eq!(
            label_confirm_rejected.payload["code"],
            json!("invalid_argument")
        );

        let interrupt_tmux = execute_with_context(&args(&["interrupt", "tmux:%1"]), false, &ctx);
        assert_eq!(
            interrupt_tmux.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(interrupt_tmux.payload["code"], json!("unsupported"));
        assert_eq!(interrupt_tmux.payload["runtime"], json!("hm"));
        assert!(
            interrupt_tmux.payload["message"]
                .as_str()
                .unwrap_or_default()
                .contains("'tmux'")
        );

        // N1: label argument validation wins over none admission.
        let label_empty = execute_with_context(&args(&["label", "core:t1", ""]), false, &ctx);
        assert_eq!(label_empty.payload["code"], json!("invalid_argument"));

        // N2: readonly guard wins over none admission.
        let _ro = EnvVarGuard::set("HERDR_MCP_READONLY", "1");
        let ro_rm = execute_with_context(&args(&["rm", "core:t1", "--confirm"]), false, &ctx);
        assert_eq!(ro_rm.payload["code"], json!("readonly_mode"));
        drop(_ro);

        // N3: the local Core write verbs share the none admission rule.
        let send_none = execute_with_context(&args(&["send", "core:t1", "hello"]), false, &ctx);
        assert_eq!(
            send_none.payload["code"],
            json!("terminal_runtime_not_configured")
        );

        // F1 + F5 failure path: core/tui/unselected under none -> exit 5 + concrete next_step.
        for argv in [
            &["get", "core:t1"][..],
            &["read", "core:t1"][..],
            &["run", "--endpoint", "core", "--", "echo", "hi"][..],
            &["kill", "core:t1", "--confirm"][..],
            &["rm", "core:t1", "--confirm"][..],
            &["label", "core:t1", "release"][..],
            &["interrupt", "core:t1"][..],
        ] {
            let resp = execute_with_context(&args(argv), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::RUNTIME_UNAVAILABLE, "{argv:?}");
            assert_eq!(
                resp.payload["code"],
                json!("terminal_runtime_not_configured"),
                "{argv:?}"
            );
            assert_eq!(resp.payload["runtime"], json!("none"));
            assert_eq!(resp.payload["fallback_allowed"], json!(false));
            assert!(
                resp.payload["next_step"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("runtime.backend")
            );
        }

        // F1 main path: registered tmux endpoint remains reachable under backend none.
        let mut ctx_tmux = HmLocalCoreContext::for_none(Vec::new(), state.clone());
        ctx_tmux.terminals.tmux.insert(
            "work".to_owned(),
            state
                .join("missing-tmux.sock")
                .to_string_lossy()
                .into_owned(),
        );
        ctx_tmux.tmux_bin_override = Some(std::env::current_exe().unwrap());
        for argv in [
            &["get", "tmux:%1"][..],
            &["read", "tmux:%1"][..],
            &["label", "tmux:%1", "release"][..],
        ] {
            let resp = execute_with_context(&args(argv), false, &ctx_tmux);
            assert_eq!(resp.payload["runtime"], json!("tmux"), "{argv:?}");
            assert_ne!(
                resp.payload["code"],
                json!("terminal_runtime_not_configured"),
                "{argv:?}"
            );
            if matches!(argv[0], "get" | "read") {
                #[cfg(unix)]
                assert_eq!(resp.payload["code"], json!("socket_not_found"), "{argv:?}");
            }
        }

        // F2 help alignment & no COLUMNS truncation.
        let _cols = EnvVarGuard::set("COLUMNS", "60");
        let help = execute(&args(&["--help"]), true);
        assert!(!help.stdout.contains('…'));
        assert!(help.stdout.contains("--allow-interrupt"));
        // N5: fixed 32-col usage; long usages put the summary on the next line.
        const USAGE_COL: usize = 32;
        let summary_col = 2 + USAGE_COL + 1;
        let help_lines: Vec<&str> = help.stdout.lines().collect();
        for spec in COMMAND_CATALOG {
            let index = help_lines
                .iter()
                .position(|l| l.starts_with(&format!("  {}", spec.usage)))
                .unwrap_or_else(|| panic!("missing help row for {}", spec.name));
            let actual = if spec.usage.chars().count() <= USAGE_COL {
                help_lines[index]
                    .chars()
                    .skip(summary_col)
                    .collect::<String>()
            } else {
                help_lines[index + 1]
                    .chars()
                    .skip(summary_col)
                    .collect::<String>()
            };
            assert_eq!(
                actual,
                format!(
                    "{}{}",
                    spec.summary,
                    match spec.status {
                        CommandStatus::Implemented => "",
                        CommandStatus::Planned => " [planned]",
                    }
                ),
                "misaligned summary for {}",
                spec.name
            );
        }
        assert!(help.stdout.contains(
            "\n  attach <target> [--observe | --write] [--history <n>] [--allow-submit] [--allow-interrupt]\n"
        ));
        drop(_cols);

        // F7: dead verb_takes_target entry removed.
        assert!(!verb_takes_target("keep"));

        let _ = std::fs::remove_dir_all(&state);
    }

    #[cfg(unix)]
    #[test]
    fn hm_none_backend_authorized_file_and_exec_main_path() {
        use fake_core::EnvVarGuard;

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_READONLY"),
            EnvVarGuard::remove("HERDR_MCP_WRITE_ROOTS"),
            EnvVarGuard::remove("HERDR_MCP_TCC_BROKER"),
        );

        let root = std::env::temp_dir().join(format!("hm-none-main-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git_dir = root.join("repo");
        let plain_dir = root.join("plain");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&git_dir)
                .status()
                .unwrap()
                .success()
        );
        let git_canon = std::fs::canonicalize(&git_dir).unwrap();
        let plain_canon = std::fs::canonicalize(&plain_dir).unwrap();
        let plain_note = plain_canon.join("note.txt");
        std::fs::write(&plain_note, "plain-read-ok\n").unwrap();

        let git_str = git_canon.to_string_lossy().into_owned();
        let plain_str = plain_canon.to_string_lossy().into_owned();
        let ctx = HmLocalCoreContext::for_none(
            vec![git_str.clone(), plain_str.clone()],
            state_dir.clone(),
        );

        // 1. Authorized `hm file write` (stdin + durable idempotent replay) inside git root.
        let target_file = git_canon.join("created.txt");
        let target_str = target_file.to_string_lossy().into_owned();
        let wctx = ctx.clone().with_stdin("line1 alpha\nline2\n");
        let w_resp = execute_with_context(
            &args(&[
                "file",
                "write",
                &target_str,
                "--idempotency-key",
                "hm-none-write-1",
            ]),
            false,
            &wctx,
        );
        assert_eq!(w_resp.exit_code, exit_code::OK, "{}", w_resp.payload);
        assert_eq!(w_resp.payload["runtime"], json!("none"));
        assert_eq!(w_resp.payload["delivery_state"], json!("delivered"));
        assert_eq!(
            std::fs::read_to_string(&target_file).unwrap(),
            "line1 alpha\nline2\n"
        );
        let w_replay = execute_with_context(
            &args(&[
                "file",
                "write",
                &target_str,
                "--idempotency-key",
                "hm-none-write-1",
            ]),
            true,
            &wctx,
        );
        assert_eq!(w_replay.exit_code, exit_code::OK, "{}", w_replay.stderr);
        assert_eq!(w_replay.payload["data"]["replayed"], json!(true));
        assert!(w_replay.stdout.contains("replayed=true"));

        // 2. Authorized `hm file read` inside git root (JSON + text) and plain operational root.
        let r_git = execute_with_context(&args(&["file", "read", &target_str]), false, &ctx);
        assert_eq!(r_git.exit_code, exit_code::OK, "{}", r_git.payload);
        assert_eq!(r_git.payload["runtime"], json!("none"));
        assert_eq!(
            r_git.payload["data"]["content"],
            json!("line1 alpha\nline2\n")
        );
        let r_git_txt = execute_with_context(&args(&["file", "read", &target_str]), true, &ctx);
        assert!(r_git_txt.stdout.contains("line1 alpha"));

        let r_plain = execute_with_context(
            &args(&["file", "read", plain_note.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert_eq!(r_plain.exit_code, exit_code::OK, "{}", r_plain.payload);
        assert_eq!(r_plain.payload["runtime"], json!("none"));
        assert_eq!(r_plain.payload["data"]["content"], json!("plain-read-ok\n"));

        // 3. Authorized `hm file edit` inside git root (+ durable replay).
        let e_resp = execute_with_context(
            &args(&[
                "file",
                "edit",
                &target_str,
                "--old",
                "alpha",
                "--new",
                "beta",
                "--confirm-dirty",
                "--idempotency-key",
                "hm-none-edit-1",
            ]),
            false,
            &ctx,
        );
        assert_eq!(e_resp.exit_code, exit_code::OK, "{}", e_resp.payload);
        assert_eq!(e_resp.payload["runtime"], json!("none"));
        assert_eq!(e_resp.payload["data"]["replaced"], json!(1));
        assert_eq!(
            std::fs::read_to_string(&target_file).unwrap(),
            "line1 beta\nline2\n"
        );
        let e_replay = execute_with_context(
            &args(&[
                "file",
                "edit",
                &target_str,
                "--old",
                "alpha",
                "--new",
                "beta",
                "--confirm-dirty",
                "--idempotency-key",
                "hm-none-edit-1",
            ]),
            false,
            &ctx,
        );
        assert_eq!(e_replay.exit_code, exit_code::OK, "{}", e_replay.payload);
        assert_eq!(e_replay.payload["data"]["replayed"], json!(true));

        // 4. Authorized `hm exec` inside git root (with durable idempotent replay) and plain root.
        let exec_git = execute_with_context(
            &args(&[
                "exec",
                "--cwd",
                &git_str,
                "--intent",
                "read_only",
                "--idempotency-key",
                "hm-none-exec-1",
                "--",
                "/bin/sh",
                "-c",
                "printf 'hm-none-exec-ok'",
            ]),
            false,
            &ctx,
        );
        assert_eq!(exec_git.exit_code, exit_code::OK, "{}", exec_git.payload);
        assert_eq!(exec_git.payload["ok"], json!(true));
        assert_eq!(exec_git.payload["runtime"], json!("none"));
        assert_eq!(exec_git.payload["delivery_state"], json!("delivered"));
        assert_eq!(exec_git.payload["data"]["phase"], json!("completed"));
        assert_eq!(exec_git.payload["data"]["exit_code"], json!(0));
        assert_eq!(exec_git.payload["data"]["output"], json!("hm-none-exec-ok"));
        assert_eq!(exec_git.payload["data"]["idempotent_replay"], json!(false));

        let exec_replay = execute_with_context(
            &args(&[
                "exec",
                "--cwd",
                &git_str,
                "--intent",
                "read_only",
                "--idempotency-key",
                "hm-none-exec-1",
                "--",
                "/bin/sh",
                "-c",
                "printf 'hm-none-exec-ok'",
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
        assert!(exec_replay.stdout.contains("hm-none-exec-ok"));

        let exec_plain = execute_with_context(
            &args(&[
                "exec",
                "--cwd",
                &plain_str,
                "--",
                "/bin/sh",
                "-c",
                "printf 'hm-none-plain-ok'",
            ]),
            false,
            &ctx,
        );
        assert_eq!(
            exec_plain.exit_code,
            exit_code::OK,
            "{}",
            exec_plain.payload
        );
        assert_eq!(exec_plain.payload["runtime"], json!("none"));
        assert_eq!(
            exec_plain.payload["data"]["output"],
            json!("hm-none-plain-ok")
        );

        // 5. Single configured root auto-selects without `--cwd`.
        let single_ctx = HmLocalCoreContext::for_none(vec![git_str], state_dir);
        let exec_single = execute_with_context(
            &args(&["exec", "--", "/bin/sh", "-c", "printf 'single-ok'"]),
            false,
            &single_ctx,
        );
        assert_eq!(
            exec_single.exit_code,
            exit_code::OK,
            "{}",
            exec_single.payload
        );
        assert_eq!(exec_single.payload["runtime"], json!("none"));
        assert_eq!(exec_single.payload["data"]["output"], json!("single-ok"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_none_backend_denied_roots_and_safety_refusals() {
        use fake_core::EnvVarGuard;

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_READONLY"),
            EnvVarGuard::remove("HERDR_MCP_WRITE_ROOTS"),
            EnvVarGuard::remove("HERDR_MCP_TCC_BROKER"),
        );

        let root = std::env::temp_dir().join(format!("hm-none-refuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git_dir = root.join("repo");
        let plain_dir = root.join("plain");
        let outside_dir = root.join("outside");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&git_dir)
                .status()
                .unwrap()
                .success()
        );
        let git_canon = std::fs::canonicalize(&git_dir).unwrap();
        let plain_canon = std::fs::canonicalize(&plain_dir).unwrap();
        let outside_canon = std::fs::canonicalize(&outside_dir).unwrap();

        let git_file = git_canon.join("data.txt");
        let env_file = git_canon.join(".env");
        let outside_file = outside_canon.join("outside.txt");
        std::fs::write(&git_file, "original\n").unwrap();
        std::fs::write(&env_file, "API_SECRET=never-leak\n").unwrap();
        std::fs::write(&outside_file, "outside-secret\n").unwrap();

        let git_str = git_canon.to_string_lossy().into_owned();
        let plain_str = plain_canon.to_string_lossy().into_owned();
        let outside_str = outside_canon.to_string_lossy().into_owned();

        // 1. Empty workspace_roots refuses file and exec (never falls back to cwd or HOME).
        let empty_ctx = HmLocalCoreContext::for_none(Vec::new(), state_dir.clone());
        let empty_read = execute_with_context(
            &args(&["file", "read", outside_file.to_str().unwrap()]),
            false,
            &empty_ctx,
        );
        assert_eq!(
            empty_read.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED,
            "{}",
            empty_read.payload
        );
        assert_eq!(empty_read.payload["code"], json!("outside_managed_roots"));
        assert_eq!(empty_read.payload["delivery_state"], json!("not_delivered"));

        let empty_exec_no_cwd = execute_with_context(
            &args(&["exec", "--", "/bin/echo", "never"]),
            false,
            &empty_ctx,
        );
        assert_eq!(empty_exec_no_cwd.exit_code, exit_code::FAILED);
        assert_eq!(
            empty_exec_no_cwd.payload["code"],
            json!("project_root_required")
        );
        assert_eq!(
            empty_exec_no_cwd.payload["delivery_state"],
            json!("not_delivered")
        );

        let empty_exec_outside = execute_with_context(
            &args(&["exec", "--cwd", &outside_str, "--", "/bin/echo", "never"]),
            false,
            &empty_ctx,
        );
        assert_eq!(
            empty_exec_outside.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            empty_exec_outside.payload["code"],
            json!("outside_managed_roots")
        );

        // 2. Configured workspace_roots: outside root is refused for file read/write/edit and exec.
        let ctx = HmLocalCoreContext::for_none(vec![git_str.clone(), plain_str], state_dir.clone());
        let deny = |resp: &HmResponse, code: &str| {
            assert_eq!(
                resp.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "{}",
                resp.payload
            );
            assert_eq!(resp.payload["code"], json!(code), "{}", resp.payload);
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
        };

        deny(
            &execute_with_context(
                &args(&["file", "read", outside_file.to_str().unwrap()]),
                false,
                &ctx,
            ),
            "outside_managed_roots",
        );
        deny(
            &execute_with_context(
                &args(&[
                    "file",
                    "write",
                    outside_file.to_str().unwrap(),
                    "--overwrite",
                ]),
                false,
                &ctx.clone().with_stdin("pwned\n"),
            ),
            "outside_managed_roots",
        );
        deny(
            &execute_with_context(
                &args(&[
                    "file",
                    "edit",
                    outside_file.to_str().unwrap(),
                    "--old",
                    "outside",
                    "--new",
                    "pwned",
                ]),
                false,
                &ctx,
            ),
            "outside_managed_roots",
        );
        assert_eq!(
            std::fs::read_to_string(&outside_file).unwrap(),
            "outside-secret\n"
        );
        deny(
            &execute_with_context(
                &args(&["exec", "--cwd", &outside_str, "--", "/bin/echo", "nope"]),
                false,
                &ctx,
            ),
            "outside_managed_roots",
        );

        // 3. Operational (non-git) root refuses file write; secret path refuses file read.
        let plain_target = plain_canon.join("blocked.txt");
        deny(
            &execute_with_context(
                &args(&["file", "write", plain_target.to_str().unwrap()]),
                false,
                &ctx.clone().with_stdin("blocked\n"),
            ),
            "operational_root_mutation_unsupported",
        );
        assert!(!plain_target.exists());

        let secret_read = execute_with_context(
            &args(&["file", "read", env_file.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert!(!secret_read.stdout.contains("never-leak"));
        deny(&secret_read, "secret_path_denied");

        // 4. Root mutation lease (`lane_key = "*"`) blocks both `file write` and `exec`.
        let mut store = StateStore::open_in_dir(&state_dir, "state").unwrap();
        let acquired = store
            .acquire_mutation_lease(crate::state_store::MutationLeaseAcquireInput {
                project_root: &git_str,
                lane_key: Some("*"),
                intent: Some("write"),
                holder_id: "other-holder",
                lease_token: None,
                ttl_seconds: Some(300),
                workspace_id: None,
                pane_id: None,
                branch: None,
                now_ms: daily::hm_unix_now_ms(),
            })
            .unwrap();
        assert!(matches!(
            acquired,
            crate::state_store::MutationLeaseAcquireOutcome::Acquired { .. }
        ));
        drop(store);

        deny(
            &execute_with_context(
                &args(&["file", "write", git_file.to_str().unwrap(), "--overwrite"]),
                false,
                &ctx.clone().with_stdin("leased\n"),
            ),
            "single_writer_lease_conflict",
        );
        deny(
            &execute_with_context(
                &args(&["exec", "--cwd", &git_str, "--", "/bin/echo", "leased"]),
                false,
                &ctx,
            ),
            "single_writer_lease_conflict",
        );

        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        // 5. HERDR_MCP_READONLY=1 and HERDR_MCP_WRITE_ROOTS enforcement.
        {
            let _ro = crate::test_env::readonly(true);
            deny(
                &execute_with_context(
                    &args(&["file", "write", git_file.to_str().unwrap(), "--overwrite"]),
                    false,
                    &ctx.clone().with_stdin("ro\n"),
                ),
                "readonly_mode",
            );
            deny(
                &execute_with_context(
                    &args(&["exec", "--cwd", &git_str, "--", "/bin/echo", "ro"]),
                    false,
                    &ctx,
                ),
                "readonly_mode",
            );
        }
        {
            let _wl = crate::test_env::write_roots(vec![plain_canon.clone()]);
            deny(
                &execute_with_context(
                    &args(&["file", "write", git_file.to_str().unwrap(), "--overwrite"]),
                    false,
                    &ctx.clone().with_stdin("wl\n"),
                ),
                "root_not_whitelisted",
            );
            deny(
                &execute_with_context(
                    &args(&["exec", "--cwd", &git_str, "--", "/bin/echo", "wl"]),
                    false,
                    &ctx,
                ),
                "root_not_whitelisted",
            );
        }

        // 6. macOS TCC-protected root refusal pre-launch on `hm exec` and `hm file read`.
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var("HOME").expect("HOME set on macOS");
            let protected_cwd = format!("{home}/Documents/hm-none-protected-never-created");
            let protected_exec = execute_with_context(
                &args(&["exec", "--cwd", &protected_cwd, "--", "/bin/echo", "nope"]),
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
                protected_exec.payload["delivery_state"],
                json!("not_delivered")
            );
            let protected_read = execute_with_context(
                &args(&["file", "read", &format!("{protected_cwd}/note.txt")]),
                false,
                &ctx,
            );
            assert_eq!(
                protected_read.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "{}",
                protected_read.payload
            );
        }

        // 7. Invalid workspace_roots fails closed with RUNTIME_UNAVAILABLE (exit 5).
        let bad_ctx = HmLocalCoreContext::for_none(vec!["relative/bad".to_owned()], state_dir);
        let bad_read = execute_with_context(
            &args(&["file", "read", git_file.to_str().unwrap()]),
            false,
            &bad_ctx,
        );
        assert_eq!(bad_read.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(bad_read.payload["code"], json!("invalid_workspace_roots"));
        let bad_exec = execute_with_context(
            &args(&["exec", "--cwd", &git_str, "--", "/bin/echo", "bad"]),
            false,
            &bad_ctx,
        );
        assert_eq!(bad_exec.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(bad_exec.payload["code"], json!("invalid_workspace_roots"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn s6b_hm_none_exec_and_file_read_via_workspace_roots_and_outside_fifo_zero_read() {
        use fake_core::EnvVarGuard;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let _env_guard = crate::test_env::lock();
        let _guards = (
            EnvVarGuard::remove("HERDR_MCP_READONLY"),
            EnvVarGuard::remove("HERDR_MCP_WRITE_ROOTS"),
            EnvVarGuard::remove("HERDR_MCP_TCC_BROKER"),
        );

        let root = std::env::temp_dir().join(format!("hm-s6b-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo_dir = root.join("repo");
        let outside_dir = root.join("outside");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo_dir)
                .status()
                .unwrap()
                .success()
        );

        let repo_canon = std::fs::canonicalize(&repo_dir).unwrap();
        let outside_canon = std::fs::canonicalize(&outside_dir).unwrap();
        let allowed_file = repo_canon.join("allowed.txt");
        let new_file = repo_canon.join("new.txt");
        let outside_file = outside_canon.join("outside.txt");
        let outside_fifo = outside_canon.join("trap.fifo");
        let escape_fifo = repo_canon.join("escape.fifo");

        std::fs::write(&allowed_file, "hello-s6b\n").unwrap();
        std::fs::write(&outside_file, "OUTSIDE_SENTINEL_NEVER_READ\n").unwrap();
        let fifo_cstr = CString::new(outside_fifo.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
        symlink(&outside_fifo, &escape_fifo).unwrap();

        let repo_str = repo_canon.to_string_lossy().into_owned();
        let outside_str = outside_canon.to_string_lossy().into_owned();
        let ctx = HmLocalCoreContext::for_none(vec![repo_str.clone()], state_dir);

        // Positive: `hm exec` via workspace_roots with machine_router selection echo.
        let exec_resp = execute_with_context(
            &args(&["exec", "--cwd", &repo_str, "--", "/bin/echo", "s6b-exec-ok"]),
            false,
            &ctx,
        );
        assert_eq!(exec_resp.exit_code, exit_code::OK, "{}", exec_resp.payload);
        assert_eq!(exec_resp.payload["ok"], json!(true));
        assert_eq!(exec_resp.payload["runtime"], json!("none"));
        assert_eq!(exec_resp.payload["data"]["plane"], json!("machine"));
        assert_eq!(
            exec_resp.payload["data"]["selected_backend"],
            json!("native")
        );
        assert_eq!(
            exec_resp.payload["data"]["selection_mode"],
            json!("policy_authority")
        );
        assert_eq!(
            exec_resp.payload["data"]["selection_why"],
            json!("local_or_enrolled_device_uses_native_policy_plane")
        );
        assert!(exec_resp.stdout.contains("s6b-exec-ok"));

        // Positive: `hm file read/write/edit` via workspace_roots with machine_router echo.
        let read_resp = execute_with_context(
            &args(&["file", "read", allowed_file.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert_eq!(read_resp.exit_code, exit_code::OK, "{}", read_resp.payload);
        assert_eq!(read_resp.payload["data"]["plane"], json!("machine"));
        assert_eq!(
            read_resp.payload["data"]["selected_backend"],
            json!("native")
        );
        assert!(read_resp.stdout.contains("hello-s6b"));

        let write_ctx = ctx.clone().with_stdin("v1\n");
        let write_resp = execute_with_context(
            &args(&["file", "write", new_file.to_str().unwrap()]),
            false,
            &write_ctx,
        );
        assert_eq!(
            write_resp.exit_code,
            exit_code::OK,
            "{}",
            write_resp.payload
        );
        assert_eq!(
            write_resp.payload["data"]["selected_backend"],
            json!("native")
        );

        let edit_resp = execute_with_context(
            &args(&[
                "file",
                "edit",
                new_file.to_str().unwrap(),
                "--old",
                "v1",
                "--new",
                "v2",
                "--confirm-dirty",
            ]),
            false,
            &ctx,
        );
        assert_eq!(edit_resp.exit_code, exit_code::OK, "{}", edit_resp.payload);
        assert_eq!(
            edit_resp.payload["data"]["selected_backend"],
            json!("native")
        );
        assert_eq!(std::fs::read_to_string(&new_file).unwrap(), "v2\n");

        // Negative: outside file + outside FIFO + escaping symlink FIFO -> refused with zero read.
        let secret_read = execute_with_context(
            &args(&["file", "read", outside_file.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert_eq!(
            secret_read.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED,
            "{}",
            secret_read.payload
        );
        assert_eq!(secret_read.payload["code"], json!("outside_managed_roots"));
        assert_eq!(
            secret_read.payload["delivery_state"],
            json!("not_delivered")
        );
        assert!(!secret_read.stdout.contains("OUTSIDE_SENTINEL_NEVER_READ"));

        let started_fifo = std::time::Instant::now();
        let fifo_read = execute_with_context(
            &args(&["file", "read", outside_fifo.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert!(
            started_fifo.elapsed() < std::time::Duration::from_secs(2),
            "outside FIFO read hung — file was opened!"
        );
        assert_eq!(fifo_read.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(fifo_read.payload["code"], json!("outside_managed_roots"));
        assert_eq!(fifo_read.payload["delivery_state"], json!("not_delivered"));

        let started_escape = std::time::Instant::now();
        let escape_read = execute_with_context(
            &args(&["file", "read", escape_fifo.to_str().unwrap()]),
            false,
            &ctx,
        );
        assert!(
            started_escape.elapsed() < std::time::Duration::from_secs(2),
            "symlink escape FIFO read hung — file was opened!"
        );
        assert_eq!(escape_read.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert!(
            matches!(
                escape_read.payload["code"].as_str(),
                Some("outside_managed_roots" | "symlink_escape")
            ),
            "{}",
            escape_read.payload
        );
        assert_eq!(
            escape_read.payload["delivery_state"],
            json!("not_delivered")
        );

        // Negative: self-reported --cwd outside workspace_roots is refused.
        let outside_exec = execute_with_context(
            &args(&["exec", "--cwd", &outside_str, "--", "/bin/echo", "nope"]),
            false,
            &ctx,
        );
        assert_eq!(outside_exec.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(outside_exec.payload["code"], json!("outside_managed_roots"));

        // Negative: HERDR_MCP_READONLY=1 blocks exec and file write.
        let _ro = EnvVarGuard::set("HERDR_MCP_READONLY", "1");
        let ro_exec = execute_with_context(
            &args(&["exec", "--cwd", &repo_str, "--", "/bin/echo", "ro"]),
            false,
            &ctx,
        );
        assert_eq!(ro_exec.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(ro_exec.payload["code"], json!("readonly_mode"));
        assert_eq!(ro_exec.payload["delivery_state"], json!("not_delivered"));

        let ro_write = execute_with_context(
            &args(&["file", "write", repo_canon.join("ro.txt").to_str().unwrap()]),
            false,
            &ctx.clone().with_stdin("ro\n"),
        );
        assert_eq!(ro_write.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(ro_write.payload["code"], json!("readonly_mode"));
        assert_eq!(ro_write.payload["delivery_state"], json!("not_delivered"));

        let _ = std::fs::remove_file(&escape_fifo);
        let _ = std::fs::remove_file(&outside_fifo);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn s6b_hm_pty_lifecycle_via_terminal_router() {
        use fake_core::EnvVarGuard;

        let _env_guard = crate::test_env::lock();

        let root = std::env::temp_dir().join(format!("hm-s6b-pty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config_dir = root.join("cfg");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let work_canon = std::fs::canonicalize(&work_dir).unwrap();
        let work_str = work_canon.to_string_lossy().into_owned();

        std::fs::write(
            config_dir.join("config.json"),
            json!({
                "runtime": { "backend": "none" },
                "workspace_roots": [work_str.clone()]
            })
            .to_string(),
        )
        .unwrap();

        let _guards = (
            EnvVarGuard::set("HERDR_MCP_CONFIG_DIR", config_dir.to_str().unwrap()),
            EnvVarGuard::set("HERDR_MCP_STATE_DIR", state_dir.to_str().unwrap()),
            EnvVarGuard::set(
                "HC_SOCKET",
                root.join("missing-core.sock").to_str().unwrap(),
            ),
            EnvVarGuard::set(
                "HERDR_SOCKET_PATH",
                root.join("missing-tui.sock").to_str().unwrap(),
            ),
            EnvVarGuard::remove("HERDR_MCP_READONLY"),
            EnvVarGuard::set("HERDR_MCP_WRITE_ROOTS", &work_str),
        );

        // 1. Unselected `hm run` under `none` falls back to built-in `pty`.
        let run_fallback = execute(
            &args(&[
                "run",
                "--cwd",
                &work_str,
                "--",
                "/bin/sh",
                "-c",
                "printf 'PTY_READY\\n'; cat",
            ]),
            false,
        );
        assert_eq!(
            run_fallback.exit_code,
            exit_code::OK,
            "fallback hm run failed: {}",
            run_fallback.payload
        );
        assert_eq!(run_fallback.payload["ok"], json!(true));
        assert_eq!(run_fallback.payload["runtime"], json!("pty"));
        assert_eq!(
            run_fallback.payload["data"]["selected_backend"],
            json!({"kind": "pty", "instance": "pty"})
        );
        assert_eq!(
            run_fallback.payload["data"]["selection_mode"],
            json!("fallback")
        );
        let pty_ref = run_fallback.payload["data"]["terminal_ref"]
            .as_str()
            .expect("pty terminal_ref")
            .to_owned();
        assert!(pty_ref.starts_with("pty_ref_v1|"), "{pty_ref}");
        let pty_target = run_fallback.payload["target"]
            .as_str()
            .expect("pty target")
            .to_owned();
        assert!(pty_target.starts_with("pty:"), "{pty_target}");

        // 2. Explicit `--endpoint pty`.
        let run_explicit = execute(
            &args(&[
                "run",
                "--endpoint",
                "pty",
                "--cwd",
                &work_str,
                "--",
                "/bin/sh",
                "-c",
                "echo explicit-pty",
            ]),
            false,
        );
        assert_eq!(
            run_explicit.exit_code,
            exit_code::OK,
            "{}",
            run_explicit.payload
        );
        assert_eq!(
            run_explicit.payload["data"]["selection_mode"],
            json!("explicit")
        );
        let explicit_ref = run_explicit.payload["data"]["terminal_ref"]
            .as_str()
            .unwrap()
            .to_owned();

        // 3. `hm ls pty`, `hm get`, `hm read`, `hm send`, `hm keys`, `hm label`.
        let ls_pty = execute(&args(&["ls", "pty"]), false);
        assert_eq!(ls_pty.exit_code, exit_code::OK, "{}", ls_pty.payload);
        let get_pty = execute(&args(&["get", &pty_ref]), false);
        assert_eq!(get_pty.exit_code, exit_code::OK, "{}", get_pty.payload);
        let read_pty = execute(&args(&["read", &pty_ref]), false);
        assert_eq!(read_pty.exit_code, exit_code::OK, "{}", read_pty.payload);

        let send_pty = execute(&args(&["send", &pty_ref, "hello-pty"]), false);
        assert_eq!(send_pty.exit_code, exit_code::OK, "{}", send_pty.payload);
        let keys_pty = execute(&args(&["keys", &pty_ref, "Enter", "--allow-submit"]), false);
        assert_eq!(keys_pty.exit_code, exit_code::OK, "{}", keys_pty.payload);
        let label_pty = execute(&args(&["label", &pty_ref, "s6b-tag"]), false);
        assert_eq!(label_pty.exit_code, exit_code::OK, "{}", label_pty.payload);
        assert_eq!(label_pty.payload["data"]["label"], json!("s6b-tag"));

        // 4. Negative gates: bare `pty:<id>` write refused, missing `--confirm` refused, readonly refused.
        let bare_send = execute(&args(&["send", &pty_target, "bare"]), false);
        assert_ne!(bare_send.exit_code, exit_code::OK, "{}", bare_send.payload);
        assert_eq!(bare_send.payload["code"], json!("invalid_params"));
        assert_eq!(bare_send.payload["delivery_state"], json!("not_delivered"));

        let unconfirmed_kill = execute(&args(&["kill", &pty_ref]), false);
        assert_eq!(
            unconfirmed_kill.exit_code,
            exit_code::PERMISSION_OR_UNSUPPORTED
        );
        assert_eq!(
            unconfirmed_kill.payload["code"],
            json!("confirmation_required")
        );

        {
            let _ro = EnvVarGuard::set("HERDR_MCP_READONLY", "1");
            let ro_send = execute(&args(&["send", &pty_ref, "blocked"]), false);
            assert_eq!(ro_send.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(ro_send.payload["code"], json!("readonly_mode"));
        }

        // 5. `hm kill --confirm` then `hm rm --confirm`.
        let kill_pty = execute(&args(&["kill", &pty_ref, "--confirm"]), false);
        assert_eq!(kill_pty.exit_code, exit_code::OK, "{}", kill_pty.payload);
        let rm_pty = execute(&args(&["rm", &pty_ref, "--confirm"]), false);
        assert_eq!(rm_pty.exit_code, exit_code::OK, "{}", rm_pty.payload);
        assert_eq!(rm_pty.payload["data"]["removed"], json!(true));
        let _ = execute(&args(&["kill", &explicit_ref, "--confirm"]), false);
        let rm_explicit = execute(&args(&["rm", &explicit_ref, "--confirm"]), false);
        assert_eq!(
            rm_explicit.exit_code,
            exit_code::OK,
            "{}",
            rm_explicit.payload
        );
        assert_eq!(rm_explicit.payload["data"]["removed"], json!(true));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hm_rm_label_interrupt_tty_text_output_is_non_empty() {
        let rm_resp = project_tool_response(
            "rm",
            Some("core:t7"),
            json!({
                "ok": true,
                "runtime": "core",
                "delivery_state": "delivered",
                "endpoint_identity": "ep1",
                "object_generation": "ep1:t7:1",
                "removed": true,
                "remove_acknowledged": true,
                "verification": { "state": "not_found" },
                "creation_receipt_op_id": "op_rm_1"
            }),
            OutputFormat::Text,
        );
        assert!(
            rm_resp.stdout.contains("removed: true"),
            "{}",
            rm_resp.stdout
        );
        assert!(
            rm_resp.stdout.contains("delivery_state: delivered"),
            "{}",
            rm_resp.stdout
        );

        let label_resp = project_tool_response(
            "label",
            Some("core:t7"),
            json!({
                "ok": true,
                "runtime": "core",
                "delivery_state": "delivered",
                "endpoint_identity": "ep1",
                "object_generation": "ep1:t7:1",
                "label": "worker-a",
                "creation_receipt_op_id": "op_lbl_1"
            }),
            OutputFormat::Text,
        );
        assert!(
            label_resp.stdout.contains("label: worker-a"),
            "{}",
            label_resp.stdout
        );
        assert!(
            label_resp.stdout.contains("delivery_state: delivered"),
            "{}",
            label_resp.stdout
        );

        let int_resp = project_tool_response(
            "interrupt",
            Some("core:t7"),
            json!({
                "ok": true,
                "runtime": "core",
                "delivery_state": "delivered",
                "endpoint_identity": "ep1",
                "object_generation": "ep1:t7:1",
                "keys_sent": 1,
                "creation_receipt_op_id": "op_int_1"
            }),
            OutputFormat::Text,
        );
        assert!(
            int_resp.stdout.contains("keys_sent: 1"),
            "{}",
            int_resp.stdout
        );
        assert!(
            int_resp.stdout.contains("delivery_state: delivered"),
            "{}",
            int_resp.stdout
        );
    }

    #[test]
    fn hm_doctor_returns_real_exit_code_and_renders_reasons_and_next() {
        let mut ctx_tcc = HmLocalCoreContext::for_none(vec![], std::env::temp_dir());
        ctx_tcc.backend_selection = Some(RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        });
        ctx_tcc.daily.permissions_override = Some(Err("probe_failed".to_owned()));
        let r_tcc = execute_with_context(&args(&["doctor"]), true, &ctx_tcc);
        assert_eq!(r_tcc.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(r_tcc.payload["ok"], json!(false));
        assert!(r_tcc.stdout.contains("Ready:   no"), "{}", r_tcc.stdout);
        assert!(r_tcc.stdout.contains("tcc_unverified"), "{}", r_tcc.stdout);
        assert!(
            r_tcc
                .stdout
                .contains("Next:    herdr-mcp permissions grant"),
            "{}",
            r_tcc.stdout
        );

        let mut ctx_drift = HmLocalCoreContext::for_none(vec![], std::env::temp_dir());
        ctx_drift.backend_selection = Some(RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        });
        ctx_drift.daily.doctor_admission_override =
            Some(crate::runtime_adapter::RuntimeProcessAdmissionObservation {
                admitted_backend: Some("herdr-core".to_owned()),
                admitted_socket: None,
                health_reported_drift: true,
                drift_message: Some("drifted".to_owned()),
            });
        let r_drift = execute_with_context(&args(&["doctor"]), true, &ctx_drift);
        assert_eq!(r_drift.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(r_drift.payload["ok"], json!(false));
        assert!(
            r_drift.stdout.contains("herdr-mcp service restart"),
            "{}",
            r_drift.stdout
        );
    }

    #[test]
    fn hm_core_template_argv_next_step_points_to_herdr_mcp_agent_dispatch() {
        let step = default_next_step("core_template_argv_unsupported", None);
        assert!(
            step.contains("herdr-mcp agent dispatch --spawn-kind core:<template>"),
            "{step}"
        );
        assert!(!step.contains("hm agent dispatch --spawn-kind"), "{step}");
    }

    #[test]
    fn hm_status_text_branches_by_herdr_core_tui_and_none() {
        let tui_resp = project_tool_response(
            "status",
            Some("tui"),
            json!({
                "ok": true,
                "runtime": "tui",
                "tui_status": "reachable",
                "tui_version": "0.9.5",
                "tcc_status": "granted",
                "tcc_verified": true,
                "link_health": "healthy",
                "ready": true
            }),
            OutputFormat::Text,
        );
        assert!(
            tui_resp.stdout.contains("Ready:   yes"),
            "{}",
            tui_resp.stdout
        );
        assert!(
            tui_resp.stdout.contains("tui (reachable"),
            "{}",
            tui_resp.stdout
        );
        assert!(
            !tui_resp.stdout.contains("core_version:"),
            "{}",
            tui_resp.stdout
        );
        assert!(!tui_resp.stdout.contains("live=0"), "{}", tui_resp.stdout);

        let none_resp = project_tool_response(
            "status",
            None,
            json!({
                "ok": true,
                "runtime": "none",
                "terminal": "not_configured",
                "tcc_status": "granted",
                "tcc_verified": true,
                "link_health": "healthy",
                "ready": false
            }),
            OutputFormat::Text,
        );
        assert!(
            none_resp.stdout.contains("none (terminal=not_configured)"),
            "{}",
            none_resp.stdout
        );
        assert!(
            !none_resp.stdout.contains("core_version:"),
            "{}",
            none_resp.stdout
        );
        assert!(none_resp.stdout.contains("Next:"), "{}", none_resp.stdout);
    }

    #[test]
    fn hm_exit_code_for_payload_covers_full_backend_error_catalog() {
        for (code, expected) in [
            ("ambiguous_endpoint", exit_code::USAGE),
            ("ambiguous_target", exit_code::USAGE),
            (
                "path_outside_allowed_roots",
                exit_code::PERMISSION_OR_UNSUPPORTED,
            ),
            ("symlink_not_allowed", exit_code::PERMISSION_OR_UNSUPPORTED),
            ("path_escape_refused", exit_code::PERMISSION_OR_UNSUPPORTED),
            ("insecure_permissions", exit_code::PERMISSION_OR_UNSUPPORTED),
            ("tmux_hooks_present", exit_code::PERMISSION_OR_UNSUPPORTED),
            (
                "tmux_hook_check_failed",
                exit_code::PERMISSION_OR_UNSUPPORTED,
            ),
            ("tmux_timeout", exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT),
            ("request_timeout", exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT),
            (
                "remote_tui_timeout",
                exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
            ),
            ("rex_timeout", exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT),
            ("pty_timeout", exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT),
            ("tui_unconfigured", exit_code::RUNTIME_UNAVAILABLE),
            ("endpoint_not_registered", exit_code::RUNTIME_UNAVAILABLE),
            ("herdr_cli_unavailable", exit_code::RUNTIME_UNAVAILABLE),
            ("hc_machine_unreachable", exit_code::RUNTIME_UNAVAILABLE),
            ("hc_machine_not_connected", exit_code::RUNTIME_UNAVAILABLE),
            ("remote_tui_unreachable", exit_code::RUNTIME_UNAVAILABLE),
            ("runtime_backend_drift", exit_code::RUNTIME_UNAVAILABLE),
        ] {
            let payload = json!({ "ok": false, "code": code, "delivery_state": "not_delivered" });
            assert_eq!(
                exit_code_for_payload(&payload),
                expected,
                "wrong exit code for {code}"
            );
        }
    }

    #[test]
    fn hm_help_structured_options_examples_and_strict_subcommand_parsing() {
        let bad_sub = execute(&args(&["help", "file", "nonexistent"]), false);
        assert_eq!(bad_sub.exit_code, exit_code::USAGE);
        assert_eq!(bad_sub.payload["code"], json!("unknown_command"));

        let flag_with_args = execute(&args(&["ls", "--limit", "5", "--help"]), true);
        assert_eq!(flag_with_args.exit_code, exit_code::OK);
        assert!(flag_with_args.stdout.contains("Usage: hm ls"));

        let run_help = execute(&args(&["help", "run"]), false);
        assert_eq!(run_help.exit_code, exit_code::OK);
        assert!(
            run_help.payload["data"]["options"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()),
            "{}",
            run_help.payload
        );
        assert!(
            run_help.payload["data"]["examples"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()),
            "{}",
            run_help.payload
        );

        let overview = execute(&args(&["--help"]), true);
        for token in ["tmux:", "rex:", "pty:", "*_ref_v1|"] {
            assert!(
                overview.stdout.contains(token),
                "missing {token} in overview:\n{}",
                overview.stdout
            );
        }
    }

    #[test]
    fn hm_search_on_missing_query_and_hm_wait_none_backend_admission() {
        let search_missing = execute(&args(&["--on", "dev_alpha", "search"]), false);
        assert_eq!(search_missing.exit_code, exit_code::USAGE);
        assert_eq!(search_missing.payload["code"], json!("invalid_argument"));

        let ctx_none = HmLocalCoreContext::for_none(vec![], std::env::temp_dir());
        let wait_none =
            execute_with_context(&args(&["wait", "t1", "--for", "ok"]), false, &ctx_none);
        assert_eq!(wait_none.exit_code, exit_code::RUNTIME_UNAVAILABLE);
        assert_eq!(
            wait_none.payload["code"],
            json!("terminal_runtime_not_configured")
        );
    }

    #[test]
    fn hm_default_next_step_uses_hm_device_ls_and_covers_common_errors() {
        assert!(default_next_step("device_not_found", None).contains("hm device ls"));
        assert!(!default_next_step("device_not_found", None).contains("herdr-mcp device list"));
        for code in [
            "endpoint_not_registered",
            "terminal_not_found",
            "tmux_not_installed",
            "pty_unavailable",
            "outside_managed_roots",
            "symlink_escape",
            "secret_path_denied",
            "file_dirty_confirmation_required",
            "agent_working",
            "single_writer_lease_conflict",
            "tcc_denied",
            "tcc_unverified",
            "service_unavailable",
            "config_invalid",
            "idempotency_in_flight",
            "transport_interrupted",
        ] {
            let step = default_next_step(code, None);
            assert!(
                !step.contains("Inspect the error code and run 'hm --help'"),
                "{code} fell through to generic fallback: {step}"
            );
        }
    }

    #[test]
    fn hm_version_flag_verb_and_instance_flag_validation() {
        let _env_guard = crate::test_env::lock();
        let v_flag = execute(&args(&["--version"]), false);
        assert_eq!(v_flag.exit_code, exit_code::OK, "{}", v_flag.stderr);
        assert!(v_flag.stdout.contains("herdr-mcp"), "{}", v_flag.stdout);

        let v_short = execute(&args(&["-V"]), false);
        assert_eq!(v_short.exit_code, exit_code::OK, "{}", v_short.stderr);

        let v_json = execute(&args(&["--version", "--json"]), true);
        assert_eq!(v_json.exit_code, exit_code::OK);
        assert!(v_json.payload["data"]["version"].as_str().is_some());

        let v_verb = execute(&args(&["version"]), false);
        assert_eq!(v_verb.exit_code, exit_code::OK);
        assert_eq!(v_verb.payload["ok"], json!(true));

        let inst = execute(&args(&["--instance", "uat", "--version"]), false);
        assert_eq!(inst.exit_code, exit_code::OK, "{}", inst.stderr);
        let inst_short = execute(&args(&["-i", "uat", "-V"]), false);
        assert_eq!(inst_short.exit_code, exit_code::OK, "{}", inst_short.stderr);
        let inst_bad = execute(&args(&["--instance", "server", "version"]), false);
        assert_eq!(inst_bad.exit_code, exit_code::USAGE);
    }

    #[test]
    fn hm_agent_inbox_status_ack_reclaim_routing_and_rendering() {
        struct ReadonlyEnvGuard(Option<std::ffi::OsString>);
        impl Drop for ReadonlyEnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("HERDR_MCP_READONLY", v),
                        None => std::env::remove_var("HERDR_MCP_READONLY"),
                    }
                }
            }
        }
        let _env_guard = crate::test_env::lock();
        let ctx_none = HmLocalCoreContext::for_none(vec![], std::env::temp_dir());
        // Even in readonly mode, `inbox` and `status` are read-only and must not
        // be rejected as readonly_mode, whereas `ack` and `reclaim` must be refused.
        {
            let prev = std::env::var_os("HERDR_MCP_READONLY");
            unsafe { std::env::set_var("HERDR_MCP_READONLY", "1") };
            let _ro = ReadonlyEnvGuard(prev);
            let ack_ro = execute_with_context(&args(&["agent", "ack", "task_1"]), false, &ctx_none);
            assert_eq!(ack_ro.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(ack_ro.payload["code"], json!("readonly_mode"));

            let reclaim_ro =
                execute_with_context(&args(&["agent", "reclaim", "task_1"]), false, &ctx_none);
            assert_eq!(reclaim_ro.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(reclaim_ro.payload["code"], json!("readonly_mode"));
        }

        let inbox_resp = project_tool_response(
            "agent inbox",
            None,
            json!({
                "ok": true,
                "runtime": "tui",
                "tasks": [{ "task_id": "task_1", "status": "done", "target": "tui:w1:p1" }]
            }),
            OutputFormat::Text,
        );
        assert!(
            inbox_resp.stdout.contains("task_1"),
            "{}",
            inbox_resp.stdout
        );
    }

    #[test]
    fn hm_run_label_core_only_no_internal_milestones_and_text_flag() {
        let rex_label = execute(
            &args(&[
                "run",
                "--on",
                "dev_alpha",
                "--cwd",
                "/tmp",
                "--endpoint",
                "rex",
                "--label",
                "a=b",
                "--",
                "echo",
                "hi",
            ]),
            false,
        );
        assert_eq!(rex_label.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(rex_label.payload["code"], json!("unsupported"));

        let no_h15 = execute(&args(&["--on", "dev_alpha", "events"]), false);
        assert!(!no_h15.stdout.contains("H1-5"), "{}", no_h15.stdout);
        assert!(!no_h15.stderr.contains("H1-5"), "{}", no_h15.stderr);

        let text_piped = execute(&args(&["--text", "help", "ls"]), false);
        assert_eq!(text_piped.exit_code, exit_code::OK, "{}", text_piped.stderr);
        assert!(text_piped.stdout.contains("Usage: hm ls"));

        let host_next = execute(&args(&["host"]), false);
        assert_eq!(host_next.exit_code, exit_code::USAGE);
        assert!(
            host_next.payload["next_step"]
                .as_str()
                .unwrap_or("")
                .contains("herdr-mcp --help")
        );

        let perm_grant = execute(&args(&["permissions", "grant"]), false);
        assert_eq!(perm_grant.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(perm_grant.payload["code"], json!("unsupported"));
        assert!(
            perm_grant.payload["next_step"]
                .as_str()
                .unwrap_or("")
                .contains("herdr-mcp permissions grant")
        );
    }

    #[cfg(unix)]
    #[test]
    fn hm_cross_device_write_uses_tailnet_direct_and_fails_closed_on_post_send_drop() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const REMOTE_DEV: &str = "dev_01J9Z000000000000000000002";

        let root = fake_core::temp_socket_dir("hm-xdev-write-tn");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let _local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-untouched".to_owned(),
                methods: vec!["terminal.send".to_owned()],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let identity = crate::contract::identity().unwrap();
        let peer_epoch = identity.epoch;
        let peer_hash = identity.hash.clone();
        let drop_write = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_srv = std::sync::Arc::clone(&drop_write);
        let peer_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer_listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            for stream in peer_listener.incoming().flatten() {
                let drop_srv = std::sync::Arc::clone(&drop_srv);
                let peer_hash = peer_hash.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                    let mut body_buf = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_buf);
                    }
                    let req: Value = serde_json::from_slice(&body_buf).unwrap();
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let mut stream = stream;
                    let body = match req.get("method").and_then(Value::as_str) {
                        Some("server/discover") => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "_meta": {
                                    "herdr_capabilities": [
                                        crate::mcp::RUNTIME_IDENTITY_FENCE_CAPABILITY,
                                        crate::durable_request_ledger::HERDR_CALL_CLIENT_REQUEST_KIND,
                                    ],
                                    "herdr_device_id": REMOTE_DEV,
                                    "herdr_contract_epoch": peer_epoch,
                                    "herdr_contract_hash": peer_hash,
                                    "herdr_instance": "default",
                                    "herdr_runtime_generation": "rust-peer-1"
                                }
                            }
                        })
                        .to_string(),
                        Some("tools/call") => {
                            if drop_srv.load(std::sync::atomic::Ordering::SeqCst) {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                return;
                            }
                            let args = req["params"]["arguments"].as_object().unwrap();
                            let crid = args["client_request_id"].as_str().unwrap_or("");
                            assert!(
                                crid.starts_with("hm-write-"),
                                "expected top-level client_request_id, got {args:?}"
                            );
                            assert!(
                                args["params"].get("client_request_id").is_none(),
                                "client_request_id must NOT be inside params"
                            );
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{
                                        "type": "text",
                                        "text": json!({
                                            "ok": true,
                                            "runtime": "herdr-core",
                                            "target": "core:t9",
                                            "delivery_state": "delivered"
                                        }).to_string()
                                    }]
                                }
                            })
                            .to_string()
                        }
                        _ => "{}".to_owned(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let fake_edge =
            FakeHttpRouteServer::start(move |method, path, _body| match (method, path) {
                ("GET", "/devices") => (
                    200,
                    json!({
                        "ok": true,
                        "devices": [{
                            "device_id": REMOTE_DEV,
                            "name": "peer-laptop",
                            "authorization": "active",
                            "scheduling": "enabled",
                            "connection": "online",
                            "health": "ok"
                        }]
                    }),
                ),
                ("POST", "/devices/direct-tokens/issue") => (
                    200,
                    json!({
                        "ok": true,
                        "token": "dt1.hm_write_direct_token_0123456789",
                        "target_device_id": REMOTE_DEV,
                        "iat_ms": 1_800_000_000_000_u64,
                        "exp_ms": 4_000_000_000_000_u64,
                        "target_tailnet_endpoint": { "ip": "100.64.0.42", "port": 44242 }
                    }),
                ),
                ("POST", "/mcp") => panic!("Edge /mcp must NOT be called for Tailnet direct write"),
                _ => (404, json!({"ok": false, "code": "not_found"})),
            });

        struct RunningTailnet;
        impl crate::mcp_stdio_shim::TailnetStatusProvider for RunningTailnet {
            fn local_status(
                &self,
            ) -> Result<
                crate::tailnet_localapi::TailnetStatus,
                crate::tailnet_localapi::LocalApiError,
            > {
                Ok(crate::tailnet_localapi::TailnetStatus {
                    backend_state: "Running".to_owned(),
                    tailscale_ipv4s: vec!["100.64.0.10".parse().unwrap()],
                    self_node_stable_id: "node-local-1".to_owned(),
                    self_user_id: "user-1".to_owned(),
                })
            }
        }

        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            "sec_hm_write_tailnet".to_owned(),
            u64::from(identity.epoch),
            identity.hash.clone(),
        );
        let rewrites =
            std::collections::HashMap::from([("100.64.0.42:44242".to_owned(), peer_addr)]);
        let router = CrossDeviceTailnetRouter::new_for_test(Box::new(RunningTailnet), rewrites);
        let ctx = HmLocalCoreContext::for_core_socket(sock_path).with_cross_device(cfg, router);

        for argv in [
            &[
                "--on",
                "peer-laptop",
                "run",
                "--cwd",
                "/tmp",
                "--",
                "/bin/echo",
                "hi",
            ][..],
            &["--on", "peer-laptop", "send", "core:t9", "echo ok"][..],
            &[
                "--on",
                "peer-laptop",
                "keys",
                "core:t9",
                "Enter",
                "--allow-submit",
            ][..],
        ] {
            let resp = execute_with_context(&args(argv), false, &ctx);
            assert_eq!(resp.exit_code, exit_code::OK, "{argv:?}: {}", resp.payload);
            assert_eq!(
                resp.payload["data"]["route"]["transport"],
                json!("tailnet_direct")
            );
        }
        assert_eq!(fake_edge.mcp_call_count(), 0);

        drop_write.store(true, std::sync::atomic::Ordering::SeqCst);
        let drop_resp = execute_with_context(
            &args(&["--on", "peer-laptop", "send", "core:t9", "drop-me"]),
            false,
            &ctx,
        );
        assert_eq!(
            drop_resp.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT
        );
        assert_eq!(drop_resp.payload["delivery_state"], json!("unknown"));
        assert_eq!(drop_resp.payload["fallback_allowed"], json!(false));
        assert!(
            drop_resp.payload["data"]["client_request_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("hm-write-")),
            "unknown write failure must surface client_request_id for status queries: {}",
            drop_resp.payload
        );
        assert_eq!(fake_edge.mcp_call_count(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hm_daemon_pool_reuses_inventory_refreshes_stale_offline_and_falls_back_when_closed() {
        const LOCAL_DEV: &str = "dev_01J9Z000000000000000000001";
        const REMOTE_DEV: &str = "dev_01J9Z000000000000000000002";

        let root = fake_core::temp_socket_dir("hm-daemon-pool");
        let sock_path = root.join("local-core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let _local_server = fake_core::FakeCoreServer::start(
            &sock_path,
            fake_core::FakeCoreState {
                core_id: "local-core-untouched".to_owned(),
                methods: vec!["terminal.list".to_owned()],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let edge_devices_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let edge_dev_srv = std::sync::Arc::clone(&edge_devices_calls);
        let return_offline = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let off_srv = std::sync::Arc::clone(&return_offline);
        let fake_edge =
            FakeHttpRouteServer::start(move |method, path, body| match (method, path) {
                ("GET", "/devices") => {
                    let n = edge_dev_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let conn = if off_srv.load(std::sync::atomic::Ordering::SeqCst) && n == 2 {
                        "offline"
                    } else {
                        "online"
                    };
                    (
                        200,
                        json!({
                            "ok": true,
                            "devices": [{
                                "device_id": REMOTE_DEV,
                                "name": "peer-laptop",
                                "authorization": "active",
                                "scheduling": "enabled",
                                "connection": conn,
                                "health": "ok"
                            }]
                        }),
                    )
                }
                ("POST", "/mcp") => {
                    let req: Value = serde_json::from_str(body).unwrap();
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let inner = json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "terminals": []
                    });
                    (
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": inner.to_string()}]
                            }
                        }),
                    )
                }
                _ => (404, json!({"ok": false, "code": "not_found"})),
            });

        let identity = crate::contract::identity().unwrap();
        let cfg = CrossDeviceClientConfig::for_test(
            LOCAL_DEV.to_owned(),
            "default".to_owned(),
            fake_edge.origin.clone(),
            "sec_hm_daemon_pool".to_owned(),
            u64::from(identity.epoch),
            identity.hash,
        );
        let pool = std::sync::Arc::new(
            crate::cross_device_pool::CrossDevicePool::new(cfg.clone()).unwrap(),
        );

        // Start a minimal loopback daemon HTTP listener exposing `/internal/cross-device/devices` and `/rpc`.
        let daemon_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let daemon_port = daemon_listener.local_addr().unwrap().port();
        let pool_srv = std::sync::Arc::clone(&pool);
        let return_rpc_404 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rpc_404_srv = std::sync::Arc::clone(&return_rpc_404);
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            for stream in daemon_listener.incoming().flatten() {
                let pool_srv = std::sync::Arc::clone(&pool_srv);
                let rpc_404_srv = std::sync::Arc::clone(&rpc_404_srv);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut content_len = 0usize;
                    let mut auth_ok = false;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization")
                                && v.trim() == "Bearer hm-daemon-token"
                            {
                                auth_ok = true;
                            }
                        }
                    }
                    let mut body_buf = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_buf);
                    }
                    let (status, resp_body) = if !auth_ok {
                        (
                            401,
                            json!({"ok": false, "code": "unauthorized", "delivery_state": "not_delivered"})
                                .to_string(),
                        )
                    } else {
                        match (method.as_str(), path.as_str()) {
                            ("GET", "/internal/cross-device/capabilities") => (
                                200,
                                json!({
                                    "ok": true,
                                    "version": 1,
                                    "pool_ready": true,
                                    "max_rpc_body_bytes": 16 * 1024 * 1024
                                })
                                .to_string(),
                            ),
                            ("GET", p) if p.starts_with("/internal/cross-device/devices") => {
                                let refresh = p.contains("refresh=1");
                                let (inv, cached) = pool_srv.inventory(refresh).unwrap();
                                (
                                    200,
                                    json!({
                                        "ok": true,
                                        "source_device_id": LOCAL_DEV,
                                        "cached": cached,
                                        "inventory": inv
                                    })
                                    .to_string(),
                                )
                            }
                            ("POST", "/internal/cross-device/rpc") => {
                                if rpc_404_srv.load(std::sync::atomic::Ordering::SeqCst) {
                                    (404, "Not Found".to_owned())
                                } else {
                                    let req: Value = serde_json::from_slice(&body_buf).unwrap();
                                    let out = pool_srv
                                        .dispatch_rpc(
                                            req["target_device_id"].as_str().unwrap(),
                                            &req["request"],
                                            &req["request_id"],
                                        )
                                        .unwrap();
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "response": out.response,
                                            "route": {
                                                "transport": out.route.transport.as_str(),
                                                "fallback_from_tailnet": out.route.fallback_from_tailnet,
                                                "peer_instance": out.route.peer_instance,
                                                "peer_runtime_generation": out.route.peer_runtime_generation,
                                            }
                                        })
                                        .to_string(),
                                    )
                                }
                            }
                            _ => (404, json!({"ok": false}).to_string()),
                        }
                    };
                    let mut stream = stream;
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let ctx = HmLocalCoreContext::for_core_socket(sock_path.clone())
            .with_cross_device(
                cfg.clone(),
                CrossDeviceTailnetRouter::new_unavailable_for_test(),
            )
            .with_local_daemon_port(daemon_port, "hm-daemon-token");

        // Two consecutive `hm --on peer-laptop ls` hit Edge `/devices` only ONCE (cached on 2nd).
        let r1 = execute_with_context(&args(&["--on", "peer-laptop", "ls"]), false, &ctx);
        assert_eq!(r1.exit_code, exit_code::OK, "{}", r1.payload);
        let r2 = execute_with_context(&args(&["--on", "peer-laptop", "ls"]), false, &ctx);
        assert_eq!(r2.exit_code, exit_code::OK, "{}", r2.payload);
        assert_eq!(
            edge_devices_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        // Stale-negative cache refresh: force-seed cached offline -> `hm --on` refreshes with `?refresh=1` -> succeeds.
        pool.invalidate_inventory();
        return_offline.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = pool.inventory(false).unwrap(); // call #2 returns offline and caches it
        return_offline.store(false, std::sync::atomic::Ordering::SeqCst);
        let r3 = execute_with_context(&args(&["--on", "peer-laptop", "ls"]), false, &ctx);
        assert_eq!(r3.exit_code, exit_code::OK, "{}", r3.payload);
        assert_eq!(
            edge_devices_calls.load(std::sync::atomic::Ordering::SeqCst),
            3
        );

        // Unstructured 404 on POST /internal/cross-device/rpc for a write MUST fail closed as unknown (H13 + M9).
        let edge_mcp_before_404 = fake_edge.mcp_call_count();
        return_rpc_404.store(true, std::sync::atomic::Ordering::SeqCst);
        let r_404 = execute_with_context(
            &args(&["--on", "peer-laptop", "send", "core:t9", "hi"]),
            false,
            &ctx,
        );
        assert_eq!(
            r_404.exit_code,
            exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
            "{}",
            r_404.payload
        );
        assert_eq!(r_404.payload["delivery_state"], json!("unknown"));
        assert_eq!(r_404.payload["fallback_allowed"], json!(false));
        assert!(
            r_404.payload["data"]["client_request_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("hm-write-"))
        );
        assert_eq!(fake_edge.mcp_call_count(), edge_mcp_before_404);
        return_rpc_404.store(false, std::sync::atomic::Ordering::SeqCst);

        // Closed daemon port cleanly falls back to in-process direct/Edge.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let ctx_closed = HmLocalCoreContext::for_core_socket(sock_path)
            .with_cross_device(cfg, CrossDeviceTailnetRouter::new_unavailable_for_test())
            .with_local_daemon_port(closed_port, "hm-daemon-token");
        let r4 = execute_with_context(&args(&["--on", "peer-laptop", "ls"]), false, &ctx_closed);
        assert_eq!(r4.exit_code, exit_code::OK, "{}", r4.payload);

        let _ = std::fs::remove_dir_all(&root);
    }
}
